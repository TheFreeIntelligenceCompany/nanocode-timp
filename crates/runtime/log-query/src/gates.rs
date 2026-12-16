use nanocode_durability_core::{SqlDialect, StoreError, StoreFuture};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkRow, ChunkSink, Content, Entry, GateStore, Hash, Head, INLINE_MAX,
    InputClass, LiveSink, Outcome, Session, Status, Tip, ValueKind, chunk_body, decode,
};
use nanocode_gates::{Extract, GateFacts};
use nanocode_log_query::{
    DefaultClassifier, LogQueryError, LogSource, LogTable, MAX_PAYLOAD_BYTES, MAX_TEXT_BYTES,
    QueryBounds, QueryResult, Reach, ReadOnlySql, RowSink, Scan, ScopeClassifier, ScopeMeta,
    SessionSetup, Visibility, append_bounded, bounded, contains_ignore_ascii_case, field_of,
    select, sim, text_of,
};
use nanocode_sync::Atom;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

pub type SharedGateStore = Arc<dyn GateStore + Send + Sync>;

const STOPPED: &str = "the query took every row it needs";
const MAX_CHECKPOINTS: usize = 64;
const WINDOW_GATES: u64 = 64;
const MAX_INPUT_CACHE: usize = 256;

const KIND_INPUT: usize = 0;
const KIND_MODEL: usize = 1;
const KIND_TOOL_CALL: usize = 2;
const KIND_TOOL_RESULT: usize = 3;
const KIND_SUMMARY: usize = 4;
const KIND_STATUS: usize = 5;

struct IntBuf {
    buf: [u8; 24],
    start: usize,
}

impl IntBuf {
    const fn from_i64(value: i64) -> Self {
        let mut buf = [0u8; 24];
        let negative = value < 0;
        let mut v: u64 = if negative {
            value.wrapping_neg() as u64
        } else {
            value as u64
        };
        let mut pos = buf.len();
        if v == 0 {
            pos -= 1;
            buf[pos] = b'0';
        } else {
            while v > 0 {
                pos -= 1;
                buf[pos] = b'0' + (v % 10) as u8;
                v /= 10;
            }
        }
        if negative {
            pos -= 1;
            buf[pos] = b'-';
        }
        Self { buf, start: pos }
    }

    const fn from_i32(value: i32) -> Self {
        Self::from_i64(value as i64)
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[self.start..]).unwrap_or("0")
    }
}

pub trait GateSessions: Send + Sync {
    fn sessions(&self) -> StoreFuture<'_, Result<Vec<String>, LogQueryError>>;
}

impl GateSessions for Vec<String> {
    fn sessions(&self) -> StoreFuture<'_, Result<Vec<String>, LogQueryError>> {
        Box::pin(async move { Ok(self.clone()) })
    }
}

pub struct RecordedSessions(pub SharedGateStore);

impl GateSessions for RecordedSessions {
    fn sessions(&self) -> StoreFuture<'_, Result<Vec<String>, LogQueryError>> {
        Box::pin(async move {
            let records = self.0.records().await?;
            Ok(records.into_iter().map(|(id, _)| id).collect())
        })
    }
}

pub trait GateExtracts: Send + Sync {
    fn extract(&self, session: &str) -> Option<Arc<dyn Extract>>;
}

impl GateExtracts for GateFacts {
    fn extract(&self, session: &str) -> Option<Arc<dyn Extract>> {
        self.bound(session)
    }
}

impl GateExtracts for Arc<dyn Extract> {
    fn extract(&self, _session: &str) -> Option<Arc<dyn Extract>> {
        Some(Arc::clone(self))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GateRefresh {
    pub sessions: u64,
    pub folded: u64,
    pub gates: u64,
    pub read_bytes: u64,
    pub events: u64,
}

#[derive(Clone, Debug)]
struct TemplateTool {
    name: String,
    schema: bool,
    closed: bool,
    required: Vec<String>,
    properties: Vec<String>,
}

type Observed = BTreeSet<(u64, Option<Vec<String>>)>;

const CODE_MODE_TOOLS: [&str; 2] = ["exec", "wait"];

const OFFSETS: [usize; 2] = [0, CODE_MODE_TOOLS.len()];

fn argument_keys(input: &[u8]) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_slice(input).ok()?;
    let mut keys: Vec<String> = value.as_object()?.keys().cloned().collect();
    keys.sort_unstable();
    Some(keys)
}

fn admits(tool: &TemplateTool, keys: Option<&Vec<String>>) -> bool {
    if !tool.schema {
        return true;
    }
    let Some(keys) = keys else {
        return false;
    };
    tool.required.iter().all(|key| keys.contains(key))
        && (!tool.closed || keys.iter().all(|key| tool.properties.contains(key)))
}

fn mapped(template: &[TemplateTool], offset: usize, index: u64) -> Option<&TemplateTool> {
    usize::try_from(index)
        .ok()?
        .checked_sub(offset)
        .and_then(|at| template.get(at))
}

fn aligned(template: &[TemplateTool], observed: &Observed) -> Option<usize> {
    let offered = |name: &str| template.iter().any(|tool| tool.name == name);
    let consistent: Vec<usize> = OFFSETS
        .into_iter()
        .filter(|offset| *offset == 0 || !CODE_MODE_TOOLS.iter().any(|name| offered(name)))
        .filter(|offset| {
            observed.iter().all(|(index, keys)| {
                mapped(template, *offset, *index).is_some_and(|tool| admits(tool, keys.as_ref()))
            })
        })
        .collect();
    match consistent.as_slice() {
        [offset] => Some(*offset),
        [first, ..] if sim::mutated(sim::Mutation::AmbiguousNamed) => Some(*first),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct SeqCheckpoint {
    seq: u64,
    at_ms: i64,
    tools: Option<Arc<Vec<String>>>,
}

#[derive(Clone)]
struct SessionCache {
    tip: Tip,
    last_seq: u64,
    root: u64,
    first_at: i64,
    updated_at: i64,
    model: String,
    turn_count: i64,
    event_count: i64,
    kind_counts: [i64; 6],
    tools: Option<Vec<String>>,
    template: Option<Hash>,
    template_tools: Option<Vec<TemplateTool>>,
    template_from: u64,
    observed: Observed,
    template_offset: Option<usize>,
    at_ms: i64,
    open_header_turn: Option<u64>,
    checkpoints: Vec<SeqCheckpoint>,
}

impl Default for SessionCache {
    fn default() -> Self {
        Self {
            tip: Tip {
                head: Head::default(),
                check: None,
            },
            last_seq: 0,
            root: 0,
            first_at: 0,
            updated_at: 0,
            model: String::new(),
            turn_count: 0,
            event_count: 0,
            kind_counts: [0; 6],
            tools: None,
            template: None,
            template_tools: None,
            template_from: 0,
            observed: BTreeSet::new(),
            template_offset: None,
            at_ms: 0,
            open_header_turn: None,
            checkpoints: Vec::new(),
        }
    }
}

impl SessionCache {
    fn record_checkpoint(&mut self, seq: u64, at_ms: i64) {
        let last = self.checkpoints.last();
        if seq.saturating_sub(last.map_or(0, |ckpt| ckpt.seq)) < WINDOW_GATES {
            return;
        }
        let tools = match last {
            Some(ckpt) if ckpt.tools.as_deref() == self.tools.as_ref() => ckpt.tools.clone(),
            _ => self.tools.clone().map(Arc::new),
        };
        self.checkpoints.push(SeqCheckpoint { seq, at_ms, tools });
        if self.checkpoints.len() > MAX_CHECKPOINTS {
            let older = self.checkpoints.len() / 2;
            let mut at = 0;
            self.checkpoints.retain(|_| {
                let kept = at >= older || at % 2 == 0;
                at += 1;
                kept
            });
        }
        debug_assert!(self.checkpoints.len() <= MAX_CHECKPOINTS);
        debug_assert!(self.checkpoints.is_sorted_by_key(|ckpt| ckpt.seq));
    }

    fn checkpoint_before(&self, seq: u64) -> Option<&SeqCheckpoint> {
        let pos = self.checkpoints.partition_point(|ckpt| ckpt.seq <= seq);
        pos.checked_sub(1).and_then(|idx| self.checkpoints.get(idx))
    }

    const fn kind_count(&self, kind: &str) -> i64 {
        match kind.as_bytes() {
            b"fact_input" => self.kind_counts[KIND_INPUT],
            b"fact_model" => self.kind_counts[KIND_MODEL],
            b"tool_call" => self.kind_counts[KIND_TOOL_CALL],
            b"tool_result" => self.kind_counts[KIND_TOOL_RESULT],
            b"summary" => self.kind_counts[KIND_SUMMARY],
            b"status" => self.kind_counts[KIND_STATUS],
            _ => 0,
        }
    }
}

#[derive(Clone)]
pub struct GateLogIndex<C = DefaultClassifier> {
    store: SharedGateStore,
    sessions: Arc<dyn GateSessions>,
    classifier: Arc<C>,
    extracts: Option<Arc<dyn GateExtracts>>,
    cache: Arc<Atom<BTreeMap<String, Arc<SessionCache>>>>,
}

impl GateLogIndex<DefaultClassifier> {
    #[must_use]
    pub fn new(store: SharedGateStore, sessions: Arc<dyn GateSessions>) -> Self {
        Self {
            store,
            sessions,
            classifier: Arc::new(DefaultClassifier),
            extracts: None,
            cache: Arc::new(Atom::default()),
        }
    }
}

impl<C: ScopeClassifier + 'static> GateLogIndex<C> {
    #[must_use]
    pub fn with_classifier<C2: ScopeClassifier + 'static>(
        self,
        classifier: Arc<C2>,
    ) -> GateLogIndex<C2> {
        GateLogIndex {
            store: self.store,
            sessions: self.sessions,
            classifier,
            extracts: self.extracts,
            cache: Arc::new(Atom::default()),
        }
    }

    #[must_use]
    pub fn with_extracts(mut self, extracts: Arc<dyn GateExtracts>) -> Self {
        self.extracts = Some(extracts);
        self
    }

    pub async fn refresh(&self) -> Result<GateRefresh, LogQueryError> {
        let ids = self.sessions.sessions().await?;
        let mut stats = GateRefresh {
            sessions: ids.len() as u64,
            ..GateRefresh::default()
        };
        let listed: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        let known = self.cache.get();
        let removed: Vec<String> = known
            .keys()
            .filter(|id| !listed.contains(id.as_str()))
            .cloned()
            .collect();
        if !removed.is_empty() {
            self.cache.update(|map| {
                for id in &removed {
                    map.remove(id);
                }
            });
        }
        for id in &ids {
            if let Some((_, delta)) = self.refresh_session(id).await?
                && delta.folded
            {
                stats.folded += 1;
                stats.gates += delta.gates;
                stats.read_bytes += delta.read_bytes;
                stats.events += delta.events;
            }
        }
        Ok(stats)
    }

    async fn refresh_session(
        &self,
        id: &str,
    ) -> Result<Option<(Arc<SessionCache>, SessionDeltaStats)>, LogQueryError> {
        let session = Session::new(id);
        let tip = self.store.tip(&session).await?;
        let Some(now) = tip else {
            if self.cache.get().contains_key(id) {
                self.cache.update(|map| {
                    map.remove(id);
                });
            }
            return Ok(None);
        };
        let prev = self.cache.get().get(id).cloned();
        if let Some(cached) = &prev
            && cached.tip.head == now.head
            && cached.tip.check == now.check
        {
            return Ok(Some((Arc::clone(cached), SessionDeltaStats::default())));
        }
        let extract = self
            .extracts
            .as_ref()
            .and_then(|extracts| extracts.extract(id));
        let can_delta = prev.as_ref().is_some_and(|cached| {
            cached.last_seq > 0
                && now.head.root == cached.root
                && now.head.last >= cached.last_seq
                && (now.head.last > cached.last_seq || now.check == cached.tip.check)
        });
        let (mut next, stats) = if can_delta
            && let Some(cached) = prev.as_ref()
        {
            let mut next = (**cached).clone();
            let after = cached.last_seq;
            let mut sink = SummarySink::new(session.key(), &mut next, extract.as_deref());
            match self.store.live_after(&session, after, &mut sink).await {
                Ok(head)
                    if head.root == cached.root
                        || sim::mutated(sim::Mutation::CompactionRace) =>
                {
                    let delta_stats = sink.finish(head, now);
                    (next, delta_stats)
                }
                Ok(_) => {
                    let mut fresh = SessionCache::default();
                    let mut full = SummarySink::new(session.key(), &mut fresh, extract.as_deref());
                    match self.store.live(&session, &mut full).await {
                        Ok(head) => {
                            let delta_stats = full.finish(head, now);
                            (fresh, delta_stats)
                        }
                        Err(StoreError::NotCommitted(_)) => return Ok(None),
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(StoreError::NotCommitted(_)) => return Ok(None),
                Err(_) => {
                    let mut fresh = SessionCache::default();
                    let mut full = SummarySink::new(session.key(), &mut fresh, extract.as_deref());
                    match self.store.live(&session, &mut full).await {
                        Ok(head) => {
                            let delta_stats = full.finish(head, now);
                            (fresh, delta_stats)
                        }
                        Err(StoreError::NotCommitted(_)) => return Ok(None),
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        } else {
            let mut fresh = SessionCache::default();
            let mut full = SummarySink::new(session.key(), &mut fresh, extract.as_deref());
            match self.store.live(&session, &mut full).await {
                Ok(head) => {
                    let delta_stats = full.finish(head, now);
                    (fresh, delta_stats)
                }
                Err(StoreError::NotCommitted(_)) => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        };
        if next.tools.is_none()
            && extract.is_none()
            && next.template_tools.is_none()
            && let Some(digest) = next.template
            && let Some(body) = self.store.template(&digest).await?
        {
            next.template_tools = parse_template_tools(&body);
        }
        next.template_offset = next
            .template_tools
            .as_deref()
            .and_then(|template| aligned(template, &next.observed));
        let arc = Arc::new(next);
        self.cache.update(|map| {
            map.insert(id.to_owned(), Arc::clone(&arc));
        });
        Ok(Some((arc, stats)))
    }
}

#[derive(Clone, Copy, Default)]
struct SessionDeltaStats {
    folded: bool,
    gates: u64,
    read_bytes: u64,
    events: u64,
}

struct SummarySink<'a> {
    key: u64,
    cache: &'a mut SessionCache,
    extract: Option<&'a dyn Extract>,
    gates: u64,
    read_bytes: u64,
    events: u64,
    failed: Option<LogQueryError>,
}

impl<'a> SummarySink<'a> {
    const fn new(
        key: u64,
        cache: &'a mut SessionCache,
        extract: Option<&'a dyn Extract>,
    ) -> Self {
        Self {
            key,
            cache,
            extract,
            gates: 0,
            read_bytes: 0,
            events: 0,
            failed: None,
        }
    }

    fn finish(self, head: Head, tip: Tip) -> SessionDeltaStats {
        self.cache.tip = if tip.head == head {
            tip
        } else {
            let check = (head.last == tip.head.last && head.root == tip.head.root)
                .then_some(tip.check)
                .flatten();
            Tip { head, check }
        };
        self.cache.last_seq = head.last;
        self.cache.root = head.root;
        SessionDeltaStats {
            folded: true,
            gates: self.gates,
            read_bytes: self.read_bytes,
            events: self.events,
        }
    }

    const fn touch_at(&mut self, at: i64) {
        if at > 0 && (self.cache.first_at == 0 || at < self.cache.first_at) {
            self.cache.first_at = at;
        }
        if at > self.cache.updated_at {
            self.cache.updated_at = at;
        }
    }

    const fn count_event(&mut self, kind: usize) {
        self.cache.event_count += 1;
        self.cache.kind_counts[kind] += 1;
        self.events += 1;
        let at = self.cache.at_ms;
        self.touch_at(at);
    }

    fn apply_gate(&mut self, seq: u64, record: &[u8]) -> Result<(), String> {
        let decoded = decode(self.key, record).map_err(|error| error.to_string())?;
        let mut time: Option<i64> = None;
        for entry in &decoded.entries {
            if let Entry::Value {
                what: ValueKind::Time,
                bytes,
            } = entry
                && let Ok(raw) = <[u8; 8]>::try_from(bytes.as_slice())
            {
                let at = i64::try_from(u64::from_le_bytes(raw)).unwrap_or(i64::MAX);
                time = Some(time.map_or(at, |known| known.max(at)));
            }
        }
        if let Some(at) = time {
            self.cache.at_ms = at;
            if self.cache.first_at == 0 {
                self.touch_at(at);
            }
        }
        let header_turn = decoded.header.turn;
        for entry in &decoded.entries {
            match entry {
                Entry::Input { .. } => {
                    if self.cache.open_header_turn != Some(header_turn) {
                        self.cache.turn_count += 1;
                        self.cache.open_header_turn = Some(header_turn);
                        let at = self.cache.at_ms;
                        self.touch_at(at);
                    }
                    self.count_event(KIND_INPUT);
                }
                Entry::Output { blocks, .. } => {
                    if self.cache.open_header_turn != Some(header_turn) {
                        self.cache.turn_count += 1;
                        self.cache.open_header_turn = Some(header_turn);
                        let at = self.cache.at_ms;
                        self.touch_at(at);
                    }
                    self.count_event(KIND_MODEL);
                    for at in 0..blocks.len() {
                        if is_tool_call(blocks, at, self.extract) {
                            self.count_event(KIND_TOOL_CALL);
                        }
                        if let Some(Block::ToolUse { tool, input, .. }) = blocks.get(at)
                            && self.cache.tools.is_none()
                            && self.extract.is_none()
                        {
                            self.cache.observed.insert((*tool, argument_keys(input)));
                        }
                    }
                }
                Entry::Result { .. } => {
                    self.count_event(KIND_TOOL_RESULT);
                }
                Entry::Summary(_) => {
                    self.count_event(KIND_SUMMARY);
                }
                Entry::Close(_) => {
                    if self.cache.open_header_turn.is_none() {
                        self.cache.turn_count += 1;
                        let at = self.cache.at_ms;
                        self.touch_at(at);
                    }
                    self.count_event(KIND_STATUS);
                    self.cache.open_header_turn = None;
                }
                Entry::Value {
                    what: ValueKind::Route,
                    bytes,
                } => {
                    let at = self.cache.at_ms;
                    self.touch_at(at);
                    self.cache.model = String::from_utf8_lossy(bytes).into_owned();
                }
                Entry::Tools(names) => {
                    self.cache.tools = Some(names.clone());
                }
                Entry::Template(digest) => {
                    if self.cache.template != Some(*digest) {
                        self.cache.template = Some(*digest);
                        self.cache.template_tools = None;
                        self.cache.template_from = seq;
                        self.cache.observed.clear();
                        self.cache.template_offset = None;
                    }
                }
                Entry::Value { .. } | Entry::Seen(_) => {}
            }
        }
        if self.cache.open_header_turn.is_none() {
            let at = self.cache.at_ms;
            self.cache.record_checkpoint(seq, at);
        }
        Ok(())
    }
}

impl LiveSink for SummarySink<'_> {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates += 1;
        self.read_bytes += record.len() as u64;
        if let Err(error) = self.apply_gate(seq, record) {
            self.failed = Some(LogQueryError::Decode(error.clone()));
            return Err(StoreError::Backend(error));
        }
        Ok(())
    }
}

impl<C: ScopeClassifier + 'static> LogSource for GateLogIndex<C> {
    fn scan<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: Scan,
        sink: &'a mut dyn RowSink,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            let visibility = Visibility::of(setup);
            for id in self.sessions.sessions().await? {
                if scan.scope.as_deref().is_some_and(|wanted| wanted != id) {
                    continue;
                }
                let meta = self.classifier.classify(&id);
                let excluded = meta.excluded && !sim::mutated(sim::Mutation::SkipExclusion);
                if !visibility.allows(&meta.tenant, &meta.kind, excluded) {
                    continue;
                }
                let Some((cached, _)) = self.refresh_session(&id).await? else {
                    continue;
                };
                match scan.table {
                    LogTable::Scopes => {
                        let excluded_str = if excluded { "true" } else { "false" };
                        let updated = IntBuf::from_i64(cached.updated_at);
                        let cells = [
                            Some(id.as_str()),
                            Some(meta.tenant.as_str()),
                            Some(meta.kind.as_str()),
                            Some(excluded_str),
                            Some(updated.as_str()),
                        ];
                        if !sink.row(&cells) {
                            break;
                        }
                    }
                    LogTable::Sessions => {
                        let excluded_str = if excluded { "true" } else { "false" };
                        let turns = IntBuf::from_i64(cached.turn_count);
                        let events = IntBuf::from_i64(cached.event_count);
                        let first = IntBuf::from_i64(cached.first_at);
                        let updated = IntBuf::from_i64(cached.updated_at);
                        let cells = [
                            Some(id.as_str()),
                            Some(meta.tenant.as_str()),
                            Some(meta.kind.as_str()),
                            Some(excluded_str),
                            None,
                            Some(""),
                            Some(""),
                            Some(cached.model.as_str()),
                            Some(turns.as_str()),
                            Some(events.as_str()),
                            Some(first.as_str()),
                            Some(updated.as_str()),
                        ];
                        if !sink.row(&cells) {
                            break;
                        }
                    }
                    LogTable::Turns | LogTable::Events => {
                        let extract = self
                            .extracts
                            .as_ref()
                            .and_then(|extracts| extracts.extract(&id));
                        let session = Session::new(id.as_str());
                        let mut current = cached;
                        let mut retried = false;
                        loop {
                            let mut tracked = TrackSink { sink, emitted: 0 };
                            let read = Read {
                                store: self.store.as_ref(),
                                session: &session,
                                meta: &meta,
                                excluded,
                                extract: extract.as_deref(),
                                cached: &current,
                                scan: &scan,
                            };
                            match read.rows(&mut tracked).await {
                                Ok(true) => return Ok(()),
                                Ok(false) => break,
                                Err(LogQueryError::Decode(msg))
                                    if !retried && tracked.emitted == 0 =>
                                {
                                    let Some((refreshed, _)) = self.refresh_session(&id).await?
                                    else {
                                        break;
                                    };
                                    if refreshed.root != current.root {
                                        current = refreshed;
                                        retried = true;
                                        continue;
                                    }
                                    return Err(LogQueryError::Decode(msg));
                                }
                                Err(error) => return Err(error),
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }

    fn count_hint<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: &'a Scan,
    ) -> StoreFuture<'a, Result<Option<usize>, LogQueryError>> {
        Box::pin(async move {
            if !matches!(scan.table, LogTable::Turns | LogTable::Events) {
                return Ok(None);
            }
            let visibility = Visibility::of(setup);
            let mut total: usize = 0;
            for id in self.sessions.sessions().await? {
                if scan.scope.as_deref().is_some_and(|wanted| wanted != id) {
                    continue;
                }
                let meta = self.classifier.classify(&id);
                let excluded = meta.excluded && !sim::mutated(sim::Mutation::SkipExclusion);
                if !visibility.allows(&meta.tenant, &meta.kind, excluded) {
                    continue;
                }
                let Some((cached, _)) = self.refresh_session(&id).await? else {
                    continue;
                };
                let count = match scan.table {
                    LogTable::Turns => cached.turn_count,
                    LogTable::Events => match scan.kind.as_deref() {
                        Some(kind) => cached.kind_count(kind),
                        None => cached.event_count,
                    },
                    LogTable::Scopes | LogTable::Sessions => 0,
                };
                total = total.saturating_add(usize::try_from(count).unwrap_or(0));
            }
            Ok(Some(total))
        })
    }
}

impl<C: ScopeClassifier + 'static> ReadOnlySql for GateLogIndex<C> {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::Sqlite
    }

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>> {
        Box::pin(select(self, setup, bounds, sql, params))
    }
}

struct Read<'r> {
    store: &'r dyn GateStore,
    session: &'r Session,
    meta: &'r ScopeMeta,
    excluded: bool,
    extract: Option<&'r dyn Extract>,
    cached: &'r SessionCache,
    scan: &'r Scan,
}

struct TrackSink<'a> {
    sink: &'a mut dyn RowSink,
    emitted: usize,
}

impl RowSink for TrackSink<'_> {
    fn reach(&self) -> Reach {
        self.sink.reach()
    }

    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        self.emitted += 1;
        self.sink.row(cells)
    }
}

impl Read<'_> {
    async fn rows(&self, sink: &mut dyn RowSink) -> Result<bool, LogQueryError> {
        let reach = sink.reach();
        if let Reach::Newest(rows) = reach
            && self.scan.seq_max.is_none()
        {
            return self.newest(sink, rows).await;
        }
        let leading = reach == Reach::Leading;
        let checkpoint = if self.scan.table == LogTable::Events
            && let Some(after) = self.scan.seq_after
            && after > 0
        {
            self.cached.checkpoint_before(after)
        } else {
            None
        };
        if let Some(ckpt) = checkpoint {
            let mut pass = Pass::new(self, sink, Some(ckpt));
            let read = self.forward(&mut pass, ckpt.seq, u64::MAX, leading).await;
            if let Some(error) = pass.failed.take() {
                return Err(error);
            }
            match read {
                Ok(_) => {
                    pass.close_turn();
                    if pass.pending.is_empty() {
                        return Ok(pass.stopped);
                    }
                    if let Ok(resolved) = self
                        .resolve(&pass.pending, &pass.chunks, &pass.owners)
                        .await
                    {
                        pass.flush(&resolved)?;
                        return Ok(pass.stopped);
                    }
                }
                Err(_) if pass.stopped => return Ok(true),
                Err(StoreError::NotCommitted(_)) => return Ok(false),
                Err(_) => {}
            }
        }
        self.through(sink, u64::MAX, leading).await
    }

    async fn through(
        &self,
        sink: &mut dyn RowSink,
        until: u64,
        leading: bool,
    ) -> Result<bool, LogQueryError> {
        let mut pass = Pass::new(self, sink, None);
        let read = self.forward(&mut pass, 0, until, leading).await;
        if let Some(error) = pass.failed.take() {
            return Err(error);
        }
        match read {
            Ok(_) => {}
            Err(_) if pass.stopped => return Ok(true),
            Err(StoreError::NotCommitted(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        pass.close_turn();
        let resolved = self
            .resolve(&pass.pending, &pass.chunks, &pass.owners)
            .await?;
        pass.flush(&resolved)?;
        Ok(pass.stopped)
    }

    async fn forward(
        &self,
        pass: &mut Pass<'_>,
        after: u64,
        until: u64,
        leading: bool,
    ) -> Result<Head, StoreError> {
        if !leading && until == u64::MAX {
            return self.store.live_after(self.session, after, pass).await;
        }
        if !leading {
            return self
                .store
                .live_range(self.session, after, until, pass)
                .await;
        }
        let mut from = after.max(self.cached.root.saturating_sub(1));
        let mut span = WINDOW_GATES;
        loop {
            let end = from.saturating_add(span).min(until);
            let head = self.store.live_range(self.session, from, end, pass).await?;
            if end >= head.last.min(until) {
                return Ok(head);
            }
            debug_assert!(end > from);
            from = end.max(head.first().saturating_sub(1));
            span = span.saturating_mul(2);
        }
    }

    async fn newest(&self, sink: &mut dyn RowSink, rows: usize) -> Result<bool, LogQueryError> {
        let base = sink.matched();
        let floor = match self.scan.table {
            LogTable::Events => self.scan.seq_after.unwrap_or(0),
            _ => 0,
        };
        let mut until = u64::MAX;
        let mut top = self.cached.last_seq;
        let mut span = WINDOW_GATES;
        loop {
            let start = self.cached.checkpoint_before(top.saturating_sub(span));
            let after = start.map_or(0, |ckpt| ckpt.seq);
            debug_assert!(after < until);
            let from = if sim::mutated(sim::Mutation::WindowGap) {
                after + 1
            } else {
                after
            };
            let mut window = Window(Vec::new());
            let mut pass = Pass::new(self, &mut window, start);
            let read = self
                .store
                .live_range(self.session, from, until, &mut pass)
                .await;
            if let Some(error) = pass.failed.take() {
                return Err(error);
            }
            let head = match read {
                Ok(head) => head,
                Err(StoreError::NotCommitted(_)) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            pass.close_turn();
            let Ok(resolved) = self
                .resolve(&pass.pending, &pass.chunks, &pass.owners)
                .await
            else {
                return self.through(sink, until, false).await;
            };
            pass.flush(&resolved)?;
            for row in &window.0 {
                let cells: Vec<Option<&str>> = row.iter().map(Option::as_deref).collect();
                if !sink.row(&cells) {
                    return Ok(true);
                }
            }
            if after < head.first() || after <= floor {
                return Ok(false);
            }
            if sink.matched().saturating_sub(base) > rows {
                return Ok(false);
            }
            until = after;
            top = after;
            span = span.saturating_mul(2);
        }
    }

    async fn resolve(
        &self,
        pending: &[Pend],
        chunks: &HashMap<Hash, ChunkKey>,
        owners: &HashMap<u64, Option<u64>>,
    ) -> Result<Vec<Vec<u8>>, LogQueryError> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let mut wanted: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        let mut keys: Vec<ChunkKey> = Vec::new();
        for pend in pending {
            match &pend.source {
                Source::Same { seq, entry } => {
                    wanted.entry(*seq).or_default().insert(*entry);
                }
                Source::Chunks(hashes) => {
                    for hash in hashes {
                        let key = chunks.get(hash).copied().ok_or_else(|| {
                            LogQueryError::Decode("a chunk is outside the live context".to_owned())
                        })?;
                        if !keys.contains(&key) {
                            keys.push(key);
                        }
                    }
                }
            }
        }
        let mut fetched = Fetch {
            key: self.session.key(),
            last: wanted.keys().next_back().copied().unwrap_or(0),
            wanted,
            got: HashMap::new(),
            failed: None,
        };
        if let Some(first) = fetched.wanted.keys().next().copied() {
            let last = fetched.last;
            let read = self
                .store
                .live_range(self.session, first.saturating_sub(1), last, &mut fetched)
                .await;
            if let Some(error) = fetched.failed.take() {
                return Err(error);
            }
            if let Err(error) = read
                && fetched.got.len() < fetched.wanted.values().map(BTreeSet::len).sum::<usize>()
            {
                return Err(error.into());
            }
        }
        let mut bodies = Bodies(Vec::new());
        if !keys.is_empty() {
            self.store.chunks(self.session, &keys, &mut bodies).await?;
        }
        let mut plain: HashMap<Hash, Vec<u8>> = HashMap::with_capacity(bodies.0.len());
        for (key, body) in bodies.0 {
            let row = ChunkRow {
                hash: key.hash,
                body,
            };
            let compressed = owners.get(&key.seq).copied().flatten();
            plain.insert(key.hash, chunk_body(&row, compressed).map_err(decoded)?);
        }
        pending
            .iter()
            .map(|pend| match &pend.source {
                Source::Same { seq, entry } => {
                    fetched.got.get(&(*seq, *entry)).cloned().ok_or_else(|| {
                        LogQueryError::Decode(
                            "a repeated content names no inline content".to_owned(),
                        )
                    })
                }
                Source::Chunks(hashes) => {
                    let mut bytes = Vec::new();
                    for hash in hashes {
                        let body = plain.get(hash).ok_or_else(|| {
                            LogQueryError::Decode("a chunk row is missing".to_owned())
                        })?;
                        bytes.extend_from_slice(body);
                    }
                    Ok(bytes)
                }
            })
            .collect()
    }
}

fn decoded(error: impl std::fmt::Display) -> LogQueryError {
    LogQueryError::Decode(error.to_string())
}

struct Bodies(Vec<(ChunkKey, Vec<u8>)>);

struct Window(Vec<Vec<Option<String>>>);

impl RowSink for Window {
    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        self.0
            .push(cells.iter().map(|cell| cell.map(str::to_owned)).collect());
        true
    }
}

impl ChunkSink for Bodies {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push((key, body.to_vec()));
        Ok(())
    }
}

struct Fetch {
    key: u64,
    last: u64,
    wanted: BTreeMap<u64, BTreeSet<u64>>,
    got: HashMap<(u64, u64), Vec<u8>>,
    failed: Option<LogQueryError>,
}

impl LiveSink for Fetch {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        if let Some(entries) = self.wanted.get(&seq) {
            let decoded = match decode(self.key, record) {
                Ok(decoded) => decoded,
                Err(error) => {
                    self.failed = Some(decoded(&error));
                    return Err(StoreError::Backend(error.to_string()));
                }
            };
            for at in entries {
                let content = usize::try_from(*at)
                    .ok()
                    .and_then(|at| decoded.entries.get(at))
                    .and_then(Entry::content);
                if let Some(Content::Inline(bytes)) = content {
                    self.got.insert((seq, *at), bytes.clone());
                }
            }
        }
        if seq >= self.last {
            return Err(StoreError::Backend(STOPPED.to_owned()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Input(InputClass),
    Output,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Source {
    Same { seq: u64, entry: u64 },
    Chunks(Vec<Hash>),
}

struct Pend {
    which: Which,
    source: Source,
}

#[derive(Clone, PartialEq, Eq)]
enum TurnRef {
    Known(Arc<str>),
    Input(usize),
}

fn known(turn: impl Into<Arc<str>>) -> TurnRef {
    TurnRef::Known(turn.into())
}

enum Body {
    Empty,
    Ready { text: String, payload: String },
    Held(usize),
}

enum Field {
    Ready(String),
    Held { id: usize, prior: String },
}

struct TurnAcc {
    id: TurnRef,
    seq: i64,
    status: String,
    outcome: String,
    actor: Field,
    prompt: Field,
    response: String,
    started: i64,
    ended: i64,
}

struct Ev {
    seq: i64,
    ordinal: i32,
    at: i64,
    turn: TurnRef,
    kind: &'static str,
    tool: String,
    call_id: String,
    status: &'static str,
    body: Body,
}

enum Held {
    Event(Ev),
    Turn(TurnAcc),
}

enum Derived {
    Input {
        turn: String,
        actor: String,
        text: String,
        payload: String,
    },
    Output {
        text: String,
        payload: String,
    },
}

struct Pass<'p> {
    key: u64,
    scope: &'p str,
    meta: &'p ScopeMeta,
    extract: Option<&'p dyn Extract>,
    template: Option<(&'p [TemplateTool], usize, u64)>,
    cached_tools: Option<&'p [String]>,
    scan: &'p Scan,
    sink: &'p mut dyn RowSink,
    stopped: bool,
    failed: Option<LogQueryError>,
    seq: i64,
    ordinal: i32,
    at_ms: i64,
    tools: Option<Vec<String>>,
    headers: HashMap<u64, TurnRef>,
    current: TurnRef,
    outputs: HashMap<u64, Vec<Option<String>>>,
    chunks: HashMap<Hash, ChunkKey>,
    owners: HashMap<u64, Option<u64>>,
    inputs: HashMap<(u64, u64), Arc<str>>,
    open: Option<TurnAcc>,
    pending: Vec<Pend>,
    pended: HashMap<(Which, Source), usize>,
    held: Vec<Held>,
}

const fn class_name(class: InputClass) -> &'static str {
    match class {
        InputClass::Prompt => "prompt",
        InputClass::Steer => "steer",
        InputClass::Edit => "edit",
        InputClass::Harness => "harness",
        InputClass::AgentMessage => "agent_message",
    }
}

const fn status_name(status: Status) -> &'static str {
    match status {
        Status::Ok => "ok",
        Status::Error => "error",
        Status::Unknown => "unknown",
        Status::NotRun => "not_run",
    }
}

const fn outcome_name(outcome: Outcome) -> (&'static str, &'static str) {
    match outcome {
        Outcome::Completed => ("finished", "completed"),
        Outcome::Failed => ("finished", "failed"),
        Outcome::Cancelled => ("finished", "cancelled"),
        Outcome::Interrupted => ("interrupted", ""),
    }
}

fn json_or_string(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if serde_json::from_str::<serde::de::IgnoredAny>(&text).is_ok() {
        text.into_owned()
    } else {
        serde_json::Value::String(text.into_owned()).to_string()
    }
}

fn parse_template_tools(body: &[u8]) -> Option<Vec<TemplateTool>> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let request = value
        .get("rendering")
        .or_else(|| value.get("template"))
        .and_then(|inner| inner.get("request"))
        .or_else(|| value.get("request"))?;
    let list = request.get("tools")?.as_array()?;
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let name = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                item.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(serde_json::Value::as_str)
            });
        let Some(name) = name else {
            continue;
        };
        let schema = item
            .get("input_schema")
            .or_else(|| item.get("parameters"))
            .or_else(|| item.get("function").and_then(|f| f.get("parameters")));
        let required = schema
            .and_then(|s| s.get("required"))
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let properties = schema
            .and_then(|s| s.get("properties"))
            .and_then(serde_json::Value::as_object)
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        out.push(TemplateTool {
            name: name.to_owned(),
            schema: schema.is_some(),
            closed: schema
                .and_then(|s| s.get("additionalProperties"))
                .and_then(serde_json::Value::as_bool)
                == Some(false),
            required,
            properties,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

fn codex_tool_name(bytes: &[u8]) -> Option<String> {
    if !bytes.starts_with(b"{") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let kind = value.get("type")?.as_str()?;
    if !kind.ends_with("_call") && !kind.ends_with("tool_use") {
        return None;
    }
    let name = value.get("name")?.as_str()?;
    if name.is_empty() {
        return None;
    }
    match value
        .get("namespace")
        .and_then(serde_json::Value::as_str)
        .filter(|ns| !ns.is_empty())
    {
        Some(ns) => Some(format!("{ns}__{name}")),
        None => Some(name.to_owned()),
    }
}

fn native_use(bytes: &[u8]) -> Option<(String, String, String)> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let kind = value.get("type")?.as_str()?;
    if !kind.ends_with("tool_use") && !kind.ends_with("_call") {
        return None;
    }
    let id = value
        .get("id")
        .or_else(|| value.get("call_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let name = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(kind)
        .to_owned();
    let input = value
        .get("input")
        .or_else(|| value.get("arguments"))
        .map(ToString::to_string)
        .unwrap_or_default();
    Some((id, name, input))
}

fn is_tool_call(blocks: &[Block], at: usize, extract: Option<&dyn Extract>) -> bool {
    match blocks.get(at) {
        Some(Block::ToolUse { .. }) => true,
        Some(Block::Native(bytes)) => {
            extract.is_some_and(|e| e.native(blocks, at).is_some()) || native_use(bytes).is_some()
        }
        _ => false,
    }
}

fn used(
    blocks: &[Block],
    at: usize,
    tools: Option<&[String]>,
    extract: Option<&dyn Extract>,
    template: Option<(&[TemplateTool], usize)>,
) -> Option<(String, String, String)> {
    match blocks.get(at)? {
        Block::ToolUse { id, tool, input } => {
            let name = usize::try_from(*tool)
                .ok()
                .and_then(|index| tools.and_then(|names| names.get(index)).cloned())
                .or_else(|| {
                    extract
                        .and_then(|extract| extract.intended(blocks, at))
                        .map(|intended| intended.tool)
                })
                .or_else(|| codex_tool_name(input))
                .or_else(|| {
                    let (template, offset) = template?;
                    mapped(template, offset, *tool).map(|found| found.name.clone())
                })
                .unwrap_or_else(|| format!("#{tool}"));
            Some((id.clone(), name, String::from_utf8_lossy(input).into_owned()))
        }
        Block::Native(bytes) => {
            let parsed = native_use(bytes);
            extract
                .and_then(|extract| extract.native(blocks, at))
                .map(|native| {
                    let input = parsed.as_ref().map_or_else(
                        || String::from_utf8_lossy(bytes).into_owned(),
                        |(_, _, input)| input.clone(),
                    );
                    (native.id, native.tool, input)
                })
                .or(parsed)
        }
        _ => None,
    }
}

fn raw_can_match_needle(bytes: &[u8], needle_lower: &str) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return true;
    };
    if s.as_bytes().contains(&b'\\') {
        return true;
    }
    contains_ignore_ascii_case(s, needle_lower)
}

impl<'p> Pass<'p> {
    fn new(
        read: &'p Read<'p>,
        sink: &'p mut dyn RowSink,
        start: Option<&'p SeqCheckpoint>,
    ) -> Self {
        let _ = read.excluded;
        Self {
            key: read.session.key(),
            scope: read.session.id(),
            meta: read.meta,
            extract: read.extract,
            template: read
                .cached
                .template_tools
                .as_deref()
                .zip(read.cached.template_offset)
                .map(|(template, offset)| (template, offset, read.cached.template_from)),
            cached_tools: start
                .and_then(|ckpt| ckpt.tools.as_deref())
                .or(read.cached.tools.as_ref())
                .map(Vec::as_slice),
            scan: read.scan,
            sink,
            stopped: false,
            failed: None,
            seq: 0,
            ordinal: 0,
            at_ms: start.map_or(0, |ckpt| ckpt.at_ms),
            tools: None,
            headers: HashMap::new(),
            current: known(""),
            outputs: HashMap::new(),
            chunks: HashMap::new(),
            owners: HashMap::new(),
            inputs: HashMap::new(),
            open: None,
            pending: Vec::new(),
            pended: HashMap::new(),
            held: Vec::new(),
        }
    }

    const fn texts(&self) -> bool {
        self.scan.text
    }

    const fn payloads(&self) -> bool {
        self.scan.payload
    }

    fn wants_event_kind(&self, kind: &str) -> bool {
        self.scan.table == LogTable::Events
            && self.scan.kind.as_deref().is_none_or(|wanted| wanted == kind)
    }

    fn emit(&mut self, cells: &[Option<&str>]) {
        if !self.stopped && !self.sink.row(cells) {
            self.stopped = true;
        }
    }

    fn hold(&mut self, which: Which, source: Source) -> usize {
        if let Some(id) = self.pended.get(&(which, source.clone())) {
            return *id;
        }
        self.pending.push(Pend {
            which,
            source: source.clone(),
        });
        let id = self.pending.len() - 1;
        self.pended.insert((which, source), id);
        id
    }

    fn turn(&mut self, turn: &TurnRef) -> &mut TurnAcc {
        let seq = self.seq;
        let at = self.at_ms;
        if self.open.as_ref().is_some_and(|open| open.id != *turn) {
            self.close_turn();
        }
        if self.open.is_none() {
            self.open = Some(TurnAcc {
                id: turn.clone(),
                seq,
                status: String::new(),
                outcome: String::new(),
                actor: Field::Ready(String::new()),
                prompt: Field::Ready(String::new()),
                response: String::new(),
                started: at,
                ended: 0,
            });
        }
        let open = self.open.as_mut().unwrap_or_else(|| unreachable!());
        if seq > 0 && (open.seq == 0 || seq < open.seq) {
            open.seq = seq;
        }
        if at > 0 && (open.started == 0 || at < open.started) {
            open.started = at;
        }
        open
    }

    fn close_turn(&mut self) {
        let Some(acc) = self.open.take() else {
            return;
        };
        if self.scan.table != LogTable::Turns {
            return;
        }
        let held = matches!(acc.id, TurnRef::Input(_))
            || matches!(acc.actor, Field::Held { .. })
            || matches!(acc.prompt, Field::Held { .. });
        if held {
            self.held.push(Held::Turn(acc));
            return;
        }
        self.turn_row(&acc, &[]);
    }

    fn turn_row(&mut self, acc: &TurnAcc, derived: &[Derived]) {
        let scope = self.scope;
        let tenant = self.meta.tenant.as_str();
        let id = match &acc.id {
            TurnRef::Known(id) => &**id,
            TurnRef::Input(at) => match derived.get(*at) {
                Some(Derived::Input { turn, .. }) => turn.as_str(),
                _ => "",
            },
        };
        let field = |field: &'_ Field, actor: bool| -> String {
            match field {
                Field::Ready(text) => text.clone(),
                Field::Held { id, prior } => match derived.get(*id) {
                    Some(Derived::Input {
                        actor: found, text, ..
                    }) => {
                        let found = if actor { found } else { text };
                        if found.is_empty() {
                            prior.clone()
                        } else {
                            found.clone()
                        }
                    }
                    _ => prior.clone(),
                },
            }
        };
        let actor = field(&acc.actor, true);
        let texts = self.texts();
        let prompt = texts.then(|| field(&acc.prompt, false));
        let seq = IntBuf::from_i64(acc.seq);
        let started = IntBuf::from_i64(acc.started);
        let ended = IntBuf::from_i64(acc.ended);
        let cells = [
            Some(scope),
            Some(id),
            Some(tenant),
            Some(seq.as_str()),
            Some(acc.status.as_str()),
            Some(acc.outcome.as_str()),
            Some(actor.as_str()),
            prompt.as_deref(),
            texts.then_some(acc.response.as_str()),
            Some(started.as_str()),
            Some(ended.as_str()),
        ];
        self.emit(&cells);
    }

    fn event(
        &mut self,
        turn: TurnRef,
        kind: &'static str,
        tool: String,
        call_id: String,
        status: &'static str,
        body: Body,
    ) {
        let ordinal = self.ordinal;
        self.ordinal = self.ordinal.saturating_add(1);
        if !self.wants_event_kind(kind) {
            return;
        }
        if let Some(after) = self.scan.seq_after
            && self.seq_u64() <= after
        {
            return;
        }
        if let Some(wanted_tool) = self.scan.tool.as_deref()
            && tool != wanted_tool
        {
            return;
        }
        if matches!(turn, TurnRef::Input(_)) || matches!(body, Body::Held(_)) {
            self.held.push(Held::Event(Ev {
                seq: self.seq,
                ordinal,
                at: self.at_ms,
                turn,
                kind,
                tool,
                call_id,
                status,
                body,
            }));
            return;
        }
        let TurnRef::Known(turn_id) = &turn else {
            return;
        };
        let (text, payload) = match &body {
            Body::Empty => ("", ""),
            Body::Ready { text, payload } => (text.as_str(), payload.as_str()),
            Body::Held(_) => ("", ""),
        };
        let seq = IntBuf::from_i64(self.seq);
        let ord = IntBuf::from_i32(ordinal);
        let at = IntBuf::from_i64(self.at_ms);
        let cells = [
            Some(self.scope),
            Some(seq.as_str()),
            Some(ord.as_str()),
            Some(self.meta.tenant.as_str()),
            Some(&**turn_id),
            Some(kind),
            Some(tool.as_str()),
            Some(call_id.as_str()),
            Some(status),
            Some(text),
            Some(payload),
            Some(at.as_str()),
        ];
        self.emit(&cells);
    }

    fn event_row(&mut self, ev: &Ev, derived: &[Derived]) {
        let turn = match &ev.turn {
            TurnRef::Known(id) => &**id,
            TurnRef::Input(at) => match derived.get(*at) {
                Some(Derived::Input { turn, .. }) => turn.as_str(),
                _ => "",
            },
        };
        let (text, payload) = match &ev.body {
            Body::Empty => ("", ""),
            Body::Ready { text, payload } => (text.as_str(), payload.as_str()),
            Body::Held(at) => match derived.get(*at) {
                Some(Derived::Input { text, payload, .. } | Derived::Output { text, payload }) => {
                    (text.as_str(), payload.as_str())
                }
                None => ("", ""),
            },
        };
        let seq = IntBuf::from_i64(ev.seq);
        let ordinal = IntBuf::from_i32(ev.ordinal);
        let at = IntBuf::from_i64(ev.at);
        let cells = [
            Some(self.scope),
            Some(seq.as_str()),
            Some(ordinal.as_str()),
            Some(self.meta.tenant.as_str()),
            Some(turn),
            Some(ev.kind),
            Some(ev.tool.as_str()),
            Some(ev.call_id.as_str()),
            Some(ev.status),
            Some(text),
            Some(payload),
            Some(at.as_str()),
        ];
        self.emit(&cells);
    }

    fn flush(&mut self, resolved: &[Vec<u8>]) -> Result<(), LogQueryError> {
        let texts = self.texts();
        let payloads = self.payloads();
        let mut derived = Vec::with_capacity(resolved.len());
        for (pend, bytes) in self.pending.iter().zip(resolved) {
            derived.push(match pend.which {
                Which::Input(class) => {
                    let (input, _) =
                        nanocode_gates::unframed(class, bytes).map_err(LogQueryError::Decode)?;
                    Derived::Input {
                        turn: input.turn,
                        actor: field_of(input.metadata.get(), "actor"),
                        text: if texts {
                            text_of(input.value.get())
                        } else {
                            String::new()
                        },
                        payload: if payloads {
                            bounded(input.value.get(), MAX_PAYLOAD_BYTES)
                        } else {
                            String::new()
                        },
                    }
                }
                Which::Output => {
                    let output = json_or_string(bytes);
                    Derived::Output {
                        text: if texts {
                            text_of(&output)
                        } else {
                            String::new()
                        },
                        payload: if payloads {
                            bounded(&output, MAX_PAYLOAD_BYTES)
                        } else {
                            String::new()
                        },
                    }
                }
            });
        }
        let held = std::mem::take(&mut self.held);
        if sim::mutated(sim::Mutation::DeferredDropped) {
            return Ok(());
        }
        for row in &held {
            if self.stopped {
                break;
            }
            match row {
                Held::Event(ev) => self.event_row(ev, &derived),
                Held::Turn(acc) => self.turn_row(acc, &derived),
            }
        }
        Ok(())
    }

    fn content(
        &mut self,
        which: Which,
        content: &Content,
        needed: bool,
    ) -> Result<Option<Vec<u8>>, usize> {
        match content {
            Content::Inline(bytes) => Ok(Some(bytes.clone())),
            Content::Workspace { path, .. } => Ok(Some(path.clone().into_bytes())),
            Content::Same { seq, entry } if needed => Err(self.hold(
                which,
                Source::Same {
                    seq: *seq,
                    entry: *entry,
                },
            )),
            Content::Chunks { chunks, .. } if needed => Err(self.hold(
                which,
                Source::Chunks(chunks.iter().map(|chunk| chunk.hash).collect()),
            )),
            Content::Same { .. } | Content::Chunks { .. } => Ok(None),
        }
    }

    fn input(
        &mut self,
        header: u64,
        at: u64,
        class: InputClass,
        content: &Content,
    ) -> Result<(), String> {
        let turns = self.scan.table == LogTable::Turns;
        let wants_ev = self.wants_event_kind("fact_input")
            && self
                .scan
                .seq_after
                .is_none_or(|after| self.seq_u64() > after);
        let texts = (wants_ev && self.texts()) || (turns && self.texts());
        let payloads = wants_ev && self.payloads();
        let needle_miss = wants_ev
            && !turns
            && self.scan.needle.as_deref().is_some_and(|needle| {
                matches!(content, Content::Inline(bytes) if !raw_can_match_needle(bytes, needle))
            });
        let same = match content {
            Content::Same { seq, entry } => self.inputs.get(&(*seq, *entry)).cloned(),
            _ => None,
        };
        let need_body = (!needle_miss && (texts || payloads)) || turns;
        let needed = same.is_none() || need_body;
        let resolved = self.content(Which::Input(class), content, needed);
        let (turn, actor, text, payload, held) = match resolved {
            Ok(Some(bytes)) if !need_body => {
                let turn: Arc<str> = nanocode_gates::framed_turn(&bytes)?.into();
                if bytes.len() >= INLINE_MAX
                    && matches!(content, Content::Inline(_))
                    && self.inputs.len() < MAX_INPUT_CACHE
                {
                    self.inputs.insert((self.seq_u64(), at), Arc::clone(&turn));
                }
                (
                    TurnRef::Known(turn),
                    String::new(),
                    String::new(),
                    String::new(),
                    None,
                )
            }
            Ok(Some(bytes)) => {
                let (input, _) = nanocode_gates::unframed(class, &bytes)?;
                let turn: Arc<str> = input.turn.into();
                if bytes.len() >= INLINE_MAX
                    && matches!(content, Content::Inline(_))
                    && self.inputs.len() < MAX_INPUT_CACHE
                {
                    self.inputs.insert((self.seq_u64(), at), Arc::clone(&turn));
                }
                let text = if texts {
                    text_of(input.value.get())
                } else {
                    String::new()
                };
                let payload = if payloads {
                    bounded(input.value.get(), MAX_PAYLOAD_BYTES)
                } else {
                    String::new()
                };
                let actor = if turns {
                    field_of(input.metadata.get(), "actor")
                } else {
                    String::new()
                };
                (TurnRef::Known(turn), actor, text, payload, None)
            }
            Ok(None) => (
                same.map_or_else(|| known(""), TurnRef::Known),
                String::new(),
                String::new(),
                String::new(),
                None,
            ),
            Err(id) => (
                same.map_or(TurnRef::Input(id), TurnRef::Known),
                String::new(),
                String::new(),
                String::new(),
                Some(id),
            ),
        };
        self.current = turn.clone();
        self.headers.insert(header, turn.clone());
        if turns {
            let prompt = class == InputClass::Prompt;
            let acc = self.turn(&turn);
            match held {
                Some(id) => {
                    if prompt {
                        let prior = match &acc.actor {
                            Field::Ready(text) | Field::Held { prior: text, .. } => text.clone(),
                        };
                        acc.actor = Field::Held { id, prior };
                        let prior = match &acc.prompt {
                            Field::Ready(text) | Field::Held { prior: text, .. } => text.clone(),
                        };
                        acc.prompt = Field::Held { id, prior };
                    }
                }
                None => {
                    if prompt && !text.is_empty() {
                        acc.prompt = Field::Ready(text.clone());
                    }
                    if prompt && !actor.is_empty() {
                        acc.actor = Field::Ready(actor);
                    }
                }
            }
            if acc.status.is_empty() {
                "admitted".clone_into(&mut acc.status);
            }
        }
        if needle_miss {
            self.ordinal = self.ordinal.saturating_add(1);
            return Ok(());
        }
        let body = match held {
            Some(id) if texts || payloads => Body::Held(id),
            _ if texts || payloads => Body::Ready { text, payload },
            _ => Body::Empty,
        };
        self.event(
            turn,
            "fact_input",
            String::new(),
            String::new(),
            class_name(class),
            body,
        );
        Ok(())
    }

    const fn seq_u64(&self) -> u64 {
        self.seq as u64
    }

    fn apply(&mut self, header_turn: u64, index: u64, entry: &Entry) -> Result<(), String> {
        let turn_id = match self.headers.get(&header_turn) {
            Some(turn) => turn.clone(),
            None if self.current == known("") => known(format!("#{header_turn}")),
            None => self.current.clone(),
        };
        let texts = self.texts();
        let payloads = self.payloads();
        let turns = self.scan.table == LogTable::Turns;
        let named = |turn: &TurnRef| !matches!(turn, TurnRef::Known(id) if id.is_empty());
        match entry {
            Entry::Input { class, content, .. } => {
                self.input(header_turn, index, *class, content)?
            }
            Entry::Output { call, blocks } => {
                let wants_model = self.wants_event_kind("fact_model")
                    && self
                        .scan
                        .seq_after
                        .is_none_or(|after| self.seq_u64() > after);
                let need_model_text = (wants_model && texts) || (turns && texts);
                let mut text = String::new();
                if need_model_text {
                    for block in blocks {
                        if let Block::Text(part) = block
                            && !part.is_empty()
                        {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            append_bounded(&mut text, part, MAX_TEXT_BYTES);
                        }
                    }
                }
                if turns && named(&turn_id) {
                    let acc = self.turn(&turn_id);
                    if texts && !text.is_empty() {
                        append_bounded(&mut acc.response, &text, MAX_TEXT_BYTES);
                    }
                }
                let model_needle_miss = wants_model
                    && self
                        .scan
                        .needle
                        .as_deref()
                        .is_some_and(|needle| !contains_ignore_ascii_case(&text, needle));
                if model_needle_miss {
                    self.ordinal = self.ordinal.saturating_add(1);
                } else {
                    let body = if wants_model && texts {
                        Body::Ready {
                            text,
                            payload: String::new(),
                        }
                    } else {
                        Body::Empty
                    };
                    self.event(
                        turn_id.clone(),
                        "fact_model",
                        String::new(),
                        String::new(),
                        "",
                        body,
                    );
                }
                let wants_tool_call = self.wants_event_kind("tool_call")
                    && self
                        .scan
                        .seq_after
                        .is_none_or(|after| self.seq_u64() > after);
                let wants_tool_result = self.wants_event_kind("tool_result");
                if wants_tool_call || wants_tool_result {
                    let mut ids = if wants_tool_result {
                        Vec::with_capacity(blocks.len())
                    } else {
                        Vec::new()
                    };
                    let seq = self.seq_u64();
                    let template = self
                        .template
                        .filter(|(_, _, from)| seq >= *from)
                        .map(|(template, offset, _)| (template, offset));
                    for at in 0..blocks.len() {
                        let tools = self
                            .tools
                            .as_deref()
                            .or(self.cached_tools)
                            .or_else(|| self.extract.and_then(|extract| extract.tools()));
                        let found = used(
                            blocks,
                            at,
                            tools,
                            self.extract,
                            template,
                        );
                        if wants_tool_result {
                            ids.push(found.as_ref().map(|(id, _, _)| id.clone()));
                        }
                        if let Some((call_id, tool, input)) = found {
                            if !wants_tool_call {
                                self.ordinal = self.ordinal.saturating_add(1);
                                continue;
                            }
                            if let Some(wanted_tool) = self.scan.tool.as_deref()
                                && tool != wanted_tool
                            {
                                self.ordinal = self.ordinal.saturating_add(1);
                                continue;
                            }
                            if let Some(needle) = self.scan.needle.as_deref()
                                && !raw_can_match_needle(input.as_bytes(), needle)
                            {
                                self.ordinal = self.ordinal.saturating_add(1);
                                continue;
                            }
                            let body = if texts || payloads {
                                Body::Ready {
                                    text: if texts {
                                        text_of(&input)
                                    } else {
                                        String::new()
                                    },
                                    payload: if payloads {
                                        bounded(&input, MAX_PAYLOAD_BYTES)
                                    } else {
                                        String::new()
                                    },
                                }
                            } else {
                                Body::Empty
                            };
                            self.event(turn_id.clone(), "tool_call", tool, call_id, "", body);
                        }
                    }
                    if wants_tool_result {
                        self.outputs.insert(*call, ids);
                    }
                } else {
                    for at in 0..blocks.len() {
                        if is_tool_call(blocks, at, self.extract) {
                            self.ordinal = self.ordinal.saturating_add(1);
                        }
                    }
                }
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let wants_res = self.wants_event_kind("tool_result")
                    && self
                        .scan
                        .seq_after
                        .is_none_or(|after| self.seq_u64() > after);
                if !wants_res {
                    self.ordinal = self.ordinal.saturating_add(1);
                    return Ok(());
                }
                if let Some(needle) = self.scan.needle.as_deref()
                    && matches!(content, Content::Inline(bytes) if !raw_can_match_needle(bytes, needle))
                {
                    self.ordinal = self.ordinal.saturating_add(1);
                    return Ok(());
                }
                let call_id = self
                    .outputs
                    .get(call)
                    .and_then(|ids| ids.get(usize::try_from(*block).ok()?).cloned().flatten())
                    .unwrap_or_default();
                let need_body = texts || payloads;
                let body = match self.content(Which::Output, content, need_body) {
                    Ok(Some(bytes)) if need_body => {
                        let output = json_or_string(&bytes);
                        Body::Ready {
                            text: if texts {
                                text_of(&output)
                            } else {
                                String::new()
                            },
                            payload: if payloads {
                                bounded(&output, MAX_PAYLOAD_BYTES)
                            } else {
                                String::new()
                            },
                        }
                    }
                    Ok(_) => Body::Empty,
                    Err(id) => Body::Held(id),
                };
                self.event(
                    turn_id,
                    "tool_result",
                    String::new(),
                    call_id,
                    status_name(*status),
                    body,
                );
            }
            Entry::Summary(content) => {
                let wants_sum = self.wants_event_kind("summary")
                    && self
                        .scan
                        .seq_after
                        .is_none_or(|after| self.seq_u64() > after);
                if !wants_sum {
                    self.ordinal = self.ordinal.saturating_add(1);
                    return Ok(());
                }
                if let Some(needle) = self.scan.needle.as_deref()
                    && matches!(content, Content::Inline(bytes) if !raw_can_match_needle(bytes, needle))
                {
                    self.ordinal = self.ordinal.saturating_add(1);
                    return Ok(());
                }
                let need_body = texts || payloads;
                let body = match self.content(Which::Output, content, need_body) {
                    Ok(Some(bytes)) if need_body => {
                        let summary = json_or_string(&bytes);
                        Body::Ready {
                            text: if texts {
                                text_of(&summary)
                            } else {
                                String::new()
                            },
                            payload: if payloads {
                                bounded(&summary, MAX_PAYLOAD_BYTES)
                            } else {
                                String::new()
                            },
                        }
                    }
                    Ok(_) => Body::Empty,
                    Err(id) => Body::Held(id),
                };
                self.event(turn_id, "summary", String::new(), String::new(), "", body);
            }
            Entry::Close(outcome) => {
                let (label, result) = outcome_name(*outcome);
                if turns && named(&turn_id) {
                    let at = self.at_ms;
                    let acc = self.turn(&turn_id);
                    label.clone_into(&mut acc.status);
                    if !result.is_empty() {
                        result.clone_into(&mut acc.outcome);
                        if at > 0 {
                            acc.ended = at;
                        }
                    }
                    self.close_turn();
                }
                if self.scan.needle.is_some() {
                    self.ordinal = self.ordinal.saturating_add(1);
                } else {
                    self.event(turn_id, "status", String::new(), String::new(), label, Body::Empty);
                }
                self.outputs.clear();
                self.headers.remove(&header_turn);
                self.current = known("");
            }
            Entry::Tools(names) => self.tools = Some(names.clone()),
            Entry::Value { .. } | Entry::Template(_) | Entry::Seen(_) => {}
        }
        Ok(())
    }

    fn gated(&mut self, seq: u64, record: &[u8]) -> Result<(), String> {
        if let Some(max) = self.scan.seq_max
            && seq > max
        {
            self.stopped = true;
            return Ok(());
        }
        let decoded = decode(self.key, record).map_err(|error| error.to_string())?;
        let mut time: Option<i64> = None;
        for entry in &decoded.entries {
            if let Entry::Value {
                what: ValueKind::Time,
                bytes,
            } = entry
                && let Ok(raw) = <[u8; 8]>::try_from(bytes.as_slice())
            {
                let at = i64::try_from(u64::from_le_bytes(raw)).unwrap_or(i64::MAX);
                time = Some(time.map_or(at, |known| known.max(at)));
            }
        }
        if let Some(at) = time {
            self.at_ms = at;
        }
        self.seq = i64::try_from(seq).unwrap_or(i64::MAX);
        self.ordinal = 0;
        let mut ord = 0_u32;
        for entry in &decoded.entries {
            if let Some(Content::Chunks { chunks, .. }) = entry.content() {
                for chunk in chunks {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.chunks.entry(chunk.hash)
                    {
                        slot.insert(ChunkKey {
                            seq,
                            ord,
                            hash: chunk.hash,
                        });
                        ord += 1;
                        self.owners.insert(seq, decoded.compressed);
                    }
                }
            }
        }
        for (index, entry) in decoded.entries.iter().enumerate() {
            self.apply(decoded.header.turn, index as u64, entry)?;
            if self.stopped {
                break;
            }
        }
        Ok(())
    }
}

impl LiveSink for Pass<'_> {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        if self.stopped {
            return Err(StoreError::Backend(STOPPED.to_owned()));
        }
        if let Err(error) = self.gated(seq, record) {
            self.failed = Some(LogQueryError::Decode(error.clone()));
            return Err(StoreError::Backend(error));
        }
        if self.stopped {
            return Err(StoreError::Backend(STOPPED.to_owned()));
        }
        Ok(())
    }
}
