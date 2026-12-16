use crate::{LogCatchUp, LogSink, MemoryLogSink, ProjectedStats, SqlLogSink};
use nanocode_durability_core::{Sql, StoreError, StoreFuture};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkRow, ChunkSink, Content, Entry, GateStore, Hash, Head, InputClass,
    LiveSink, NotifyingGates, Outcome, Session, Status, ValueKind, chunk_body, decode,
};
use nanocode_log_query::{
    DefaultClassifier, EventRow, LogQueryError, MemoryLogIndex, ProjectedBatch, ScopeClassifier,
    ScopeRow, TurnDelta,
};
use nanocode_partitions::Partition;
use nanocode_sync::Atom;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const DEFAULT_GATE_BATCH_SIZE: u64 = 2_048;
const DEFAULT_MAX_SEARCH_TEXT_BYTES: usize = 8_192;
const DEFAULT_READER_PREFIX: &str = "gate:";
const CARRY_CAP: usize = 256;

#[derive(Clone, Debug, Default)]
struct CarryState {
    seq: u64,
    tool_names: Vec<String>,
    calls: HashMap<(u64, u64), (String, String)>,
    current_turn: Option<String>,
    current_at_ms: i64,
}

/// In-memory source of sessions with newly appended gates (e.g. `NotifyingGates`).
pub trait DirtySessions: Send + Sync {
    fn take_dirty(&self) -> Vec<String>;
}

impl<S: Send + Sync> DirtySessions for NotifyingGates<S> {
    fn take_dirty(&self) -> Vec<String> {
        Self::take_dirty(self)
    }
}

/// Canonical async search projector that tails compressed binary `GateStore` (`gatelog_log` /
/// `mws_gate`) directly into the lean search tables without touching the hot turn loop.
///
/// Key properties:
/// - Gap-free across compactions via `GateStore::gates_after` (ignores `head.root`).
/// - Zero duplicate `payload` and zero duplicate prompt/response event rows (`turns` owns
///   prompt+response; `events` indexes tool calls, tool results, and compaction summaries).
/// - Prefix-only chunk resolution for giant tool outputs: stops reading `mws_log_chunk` once
///   `max_text_bytes` (default 8 KiB) is reached, avoiding multi-MiB allocations on bursts.
/// - Single-transaction atomic batch + per-session cursor commit via `LogSink::commit`.
/// - `O(dirty_sessions)` steady-state tailing via `DirtySessions` + 1-query crash recovery via
///   `GateStore::session_tips`.
pub struct GateLogProjector<S, K = SqlLogSink, C = DefaultClassifier> {
    store: Arc<S>,
    sink: Arc<K>,
    classifier: Arc<C>,
    dirty: Option<Arc<dyn DirtySessions>>,
    carry: Atom<BTreeMap<String, CarryState>>,
    reader_prefix: String,
    batch_size: u64,
    max_text_bytes: usize,
}

impl<S: GateStore> GateLogProjector<S, SqlLogSink, DefaultClassifier> {
    #[must_use]
    pub fn sql(store: Arc<S>, sql: Arc<dyn Sql>) -> Self {
        Self::with_sink(
            store,
            Arc::new(SqlLogSink::new(sql)),
            Arc::new(DefaultClassifier),
        )
    }
}

impl<S: GateStore> GateLogProjector<S, MemoryLogSink, DefaultClassifier> {
    #[must_use]
    pub fn memory(store: Arc<S>, index: MemoryLogIndex) -> Self {
        Self::with_sink(
            store,
            Arc::new(MemoryLogSink::new(index)),
            Arc::new(DefaultClassifier),
        )
    }
}

impl<S, K, C> GateLogProjector<S, K, C>
where
    S: GateStore,
    K: LogSink,
    C: ScopeClassifier,
{
    #[must_use]
    pub fn with_sink(store: Arc<S>, sink: Arc<K>, classifier: Arc<C>) -> Self {
        Self {
            store,
            sink,
            classifier,
            dirty: None,
            carry: Atom::new(BTreeMap::new()),
            reader_prefix: DEFAULT_READER_PREFIX.to_owned(),
            batch_size: DEFAULT_GATE_BATCH_SIZE,
            max_text_bytes: DEFAULT_MAX_SEARCH_TEXT_BYTES,
        }
    }

    #[must_use]
    pub fn with_classifier<C2: ScopeClassifier>(
        self,
        classifier: Arc<C2>,
    ) -> GateLogProjector<S, K, C2> {
        GateLogProjector {
            store: self.store,
            sink: self.sink,
            classifier,
            dirty: self.dirty,
            carry: self.carry,
            reader_prefix: self.reader_prefix,
            batch_size: self.batch_size,
            max_text_bytes: self.max_text_bytes,
        }
    }

    #[must_use]
    pub fn with_dirty(mut self, dirty: Arc<dyn DirtySessions>) -> Self {
        self.dirty = Some(dirty);
        self
    }

    #[must_use]
    pub fn with_batch_size(mut self, batch_size: u64) -> Self {
        self.batch_size = batch_size.max(1);
        self
    }

    #[must_use]
    pub fn with_max_text_bytes(mut self, max_text_bytes: usize) -> Self {
        self.max_text_bytes = max_text_bytes.max(256);
        self
    }

    fn reader_key(&self, session_id: &str) -> String {
        format!("{}{session_id}", self.reader_prefix)
    }

    async fn load_carry(
        &self,
        session_id: &str,
        session: &Session,
        target_seq: u64,
    ) -> Result<CarryState, LogQueryError> {
        if let Some(cached) = self.carry.get().get(session_id)
            && cached.seq == target_seq
        {
            return Ok(cached.clone());
        }
        let mut carry = CarryState::default();
        let mut templates: HashMap<Hash, Vec<u8>> = HashMap::new();
        let session_key = session.key();
        let scan_batch = self.batch_size.max(64);
        let mut cursor = 0u64;
        while cursor < target_seq {
            let mut collector = GateCollector::default();
            match self
                .store
                .gates_after(session, cursor, scan_batch, &mut collector)
                .await
            {
                Ok(_) => {}
                Err(StoreError::NotCommitted(_)) => break,
                Err(error) => return Err(LogQueryError::Store(error)),
            }
            templates.extend(collector.templates);
            let mut by_seq: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
            for (seq, raw) in collector.gates {
                if seq > cursor && seq <= target_seq {
                    by_seq.entry(seq).or_insert(raw);
                }
            }
            if by_seq.is_empty() {
                return Err(LogQueryError::Store(StoreError::Backend(
                    "carry scan returned no gates before target_seq".to_owned(),
                )));
            }
            for (seq, raw) in by_seq {
                if seq != cursor + 1 {
                    return Err(LogQueryError::Store(StoreError::Backend(
                        "carry scan encountered missing gate seq".to_owned(),
                    )));
                }
                let gate = decode(session_key, &raw)
                    .map_err(|err| LogQueryError::Decode(err.to_string()))?;
                for entry in &gate.entries {
                    if let Entry::Value {
                        what: ValueKind::Time,
                        bytes,
                    } = entry
                        && bytes.len() == 8
                    {
                        let raw_ms =
                            u64::from_le_bytes(bytes.as_slice().try_into().unwrap_or([0; 8]));
                        carry.current_at_ms = i64::try_from(raw_ms).unwrap_or(i64::MAX);
                    }
                }
                for entry in &gate.entries {
                    match entry {
                        Entry::Template(digest) => {
                            if !templates.contains_key(digest)
                                && let Some(body) = self
                                    .store
                                    .template(digest)
                                    .await
                                    .map_err(LogQueryError::Store)?
                            {
                                templates.insert(*digest, body);
                            }
                            if let Some(body) = templates.get(digest)
                                && let Some(names) = parse_template_tool_names(body)
                            {
                                carry.tool_names = names;
                            }
                        }
                        Entry::Tools(names) => {
                            carry.tool_names = names.clone();
                        }
                        Entry::Input {
                            class: InputClass::Prompt | InputClass::Steer,
                            content,
                            ..
                        } => {
                            let bytes = match content {
                                Content::Inline(bytes) => {
                                    bytes[..bytes.len().min(self.max_text_bytes)].to_vec()
                                }
                                Content::Chunks { chunks: refs, .. } => {
                                    let mut out = Vec::new();
                                    let mut missing = Vec::new();
                                    let mut raw_chunks = collector.chunks.clone();
                                    let mut budgeted = 0usize;
                                    for (ord, r) in refs.iter().enumerate() {
                                        if budgeted < self.max_text_bytes
                                            && !raw_chunks.contains_key(&r.hash)
                                        {
                                            missing.push(ChunkKey {
                                                seq,
                                                ord: ord as u32,
                                                hash: r.hash,
                                            });
                                        }
                                        budgeted = budgeted.saturating_add(r.len as usize);
                                    }
                                    if !missing.is_empty() {
                                        let mut sink = PrefixChunkSink {
                                            out: &mut raw_chunks,
                                        };
                                        self.store
                                            .chunks(session, &missing, &mut sink)
                                            .await
                                            .map_err(LogQueryError::Store)?;
                                    }
                                    for r in refs {
                                        if out.len() >= self.max_text_bytes {
                                            break;
                                        }
                                        if let Some(raw_chunk) = raw_chunks.get(&r.hash) {
                                            let row = ChunkRow {
                                                hash: r.hash,
                                                body: raw_chunk.clone(),
                                            };
                                            if let Ok(plain) = chunk_body(&row, gate.compressed) {
                                                let take = plain
                                                    .len()
                                                    .min(self.max_text_bytes - out.len());
                                                out.extend_from_slice(&plain[..take]);
                                            }
                                        }
                                    }
                                    out
                                }
                                _ => Vec::new(),
                            };
                            let (turn_id, _, _) =
                                parse_input_frame(&bytes, seq, self.max_text_bytes);
                            if carry.current_turn.as_deref() != Some(turn_id.as_str()) {
                                carry.calls.clear();
                            }
                            carry.current_turn = Some(turn_id);
                        }
                        Entry::Output {
                            call: out_call,
                            blocks,
                        } => {
                            for (idx, block) in blocks.iter().enumerate() {
                                if let Block::ToolUse { id, tool, .. } = block {
                                    let tool_name = carry
                                        .tool_names
                                        .get(*tool as usize)
                                        .cloned()
                                        .unwrap_or_else(|| format!("tool_{tool}"));
                                    carry
                                        .calls
                                        .insert((*out_call, idx as u64), (id.clone(), tool_name));
                                }
                            }
                        }
                        Entry::Close(_) => {
                            carry.current_turn = None;
                            carry.calls.clear();
                        }
                        _ => {}
                    }
                }
                cursor = seq;
            }
        }
        if cursor < target_seq {
            return Err(LogQueryError::Store(StoreError::Backend(
                "carry scan ended before target_seq".to_owned(),
            )));
        }
        carry.seq = target_seq;
        Ok(carry)
    }

    /// Project up to `batch_size` newly committed gates for `session_id`.
    pub async fn project_session_once(
        &self,
        session_id: &str,
    ) -> Result<ProjectedStats, LogQueryError> {
        let reader_key = self.reader_key(session_id);
        let after = self.sink.cursor(Partition(0), &reader_key).await?;
        let session = Session::new(session_id);
        let mut collected = GateCollector::default();
        let head = match self
            .store
            .gates_after(&session, after, self.batch_size, &mut collected)
            .await
        {
            Ok(head) => head,
            Err(StoreError::NotCommitted(_)) => return Ok(ProjectedStats::default()),
            Err(error) => return Err(LogQueryError::Store(error)),
        };
        if collected.gates.is_empty() {
            return Ok(ProjectedStats::default());
        }
        let ordered_gates: Vec<(u64, Vec<u8>)> =
            if crate::gate_sim::mutated(crate::gate_sim::GateMutation::GateSeqUnordered) {
                collected.gates
            } else {
                let mut by_seq: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
                for (seq, raw) in collected.gates {
                    if seq > after {
                        by_seq.entry(seq).or_insert(raw);
                    }
                }
                let Some((&first_seq, _)) = by_seq.first_key_value() else {
                    return Ok(ProjectedStats::default());
                };
                if first_seq != after + 1 {
                    return Ok(ProjectedStats::default());
                }
                let start = first_seq;
                let mut contiguous = Vec::with_capacity(by_seq.len());
                let mut expected = start;
                for (seq, raw) in by_seq {
                    if seq != expected {
                        break;
                    }
                    contiguous.push((seq, raw));
                    expected = expected.saturating_add(1);
                }
                contiguous
            };
        if ordered_gates.is_empty() {
            return Ok(ProjectedStats::default());
        }
        let last_seq = ordered_gates.last().map_or(head.last, |(seq, _)| *seq);
        let carry = if after > 0
            && !crate::gate_sim::mutated(crate::gate_sim::GateMutation::GateCrossBatchStateLost)
        {
            self.load_carry(session_id, &session, after).await?
        } else {
            CarryState::default()
        };
        let carried_turn = carry.current_turn.clone();
        let mut state = SessionFoldState {
            scope: session_id,
            meta: self.classifier.classify(session_id),
            max_text: self.max_text_bytes,
            templates: collected.templates,
            inline_chunks: collected.chunks,
            tool_names: carry.tool_names,
            calls: carry.calls,
            current_turn: carry.current_turn,
            carried_turn,
            current_at_ms: carry.current_at_ms,
        };
        let mut decoded_gates = Vec::with_capacity(ordered_gates.len());
        let mut missing_chunks: Vec<ChunkKey> = Vec::new();
        let mut chunk_codec: HashMap<Hash, Option<u64>> = HashMap::new();
        let session_key = session.key();
        for (seq, raw) in &ordered_gates {
            let gate =
                decode(session_key, raw).map_err(|err| LogQueryError::Decode(err.to_string()))?;
            let compressed = gate.compressed;
            let mut gate_ord: u32 = 0;
            for entry in &gate.entries {
                let content = match entry {
                    Entry::Input { content, .. }
                    | Entry::Result { content, .. }
                    | Entry::Summary(content) => Some(content),
                    _ => None,
                };
                if let Some(Content::Chunks { chunks: refs, .. }) = content {
                    let unbounded =
                        crate::gate_sim::mutated(crate::gate_sim::GateMutation::GateChunkUnbounded);
                    let mut budgeted = 0usize;
                    for r in refs {
                        if unbounded || budgeted < self.max_text_bytes {
                            chunk_codec.entry(r.hash).or_insert(compressed);
                            if !state.inline_chunks.contains_key(&r.hash) {
                                missing_chunks.push(ChunkKey {
                                    seq: *seq,
                                    ord: gate_ord,
                                    hash: r.hash,
                                });
                            }
                        }
                        budgeted = budgeted.saturating_add(r.len as usize);
                        gate_ord = gate_ord.saturating_add(1);
                    }
                }
            }
            decoded_gates.push((*seq, gate));
        }
        if !missing_chunks.is_empty() {
            let mut chunk_sink = PrefixChunkSink {
                out: &mut state.inline_chunks,
            };
            self.store
                .chunks(&session, &missing_chunks, &mut chunk_sink)
                .await
                .map_err(LogQueryError::Store)?;
        }
        let skip_decompress =
            crate::gate_sim::mutated(crate::gate_sim::GateMutation::GateChunkUnbounded);
        let mut plain_chunks = HashMap::with_capacity(chunk_codec.len());
        for (digest, compressed) in chunk_codec {
            if let Some(raw_chunk) = state.inline_chunks.remove(&digest) {
                let plain = if skip_decompress {
                    raw_chunk
                } else {
                    let row = ChunkRow {
                        hash: digest,
                        body: raw_chunk,
                    };
                    chunk_body(&row, compressed)
                        .map_err(|err| LogQueryError::Decode(err.to_string()))?
                };
                plain_chunks.insert(digest, plain);
            }
        }
        state.inline_chunks = plain_chunks;
        for (_, gate) in &decoded_gates {
            for entry in &gate.entries {
                if let Entry::Template(digest) = entry
                    && !state.templates.contains_key(digest)
                    && let Some(body) = self
                        .store
                        .template(digest)
                        .await
                        .map_err(LogQueryError::Store)?
                {
                    state.templates.insert(*digest, body);
                }
            }
        }
        let mut batch = ProjectedBatch::default();
        for (seq, gate) in &decoded_gates {
            state.fold_gate(*seq, &gate.entries, &mut batch);
        }
        let events = u64::try_from(batch.events.len()).unwrap_or(u64::MAX);
        let entries = u64::try_from(decoded_gates.len()).unwrap_or(u64::MAX);
        self.sink
            .commit(Partition(0), &reader_key, last_seq, &batch)
            .await?;
        let next_carry = CarryState {
            seq: last_seq,
            tool_names: state.tool_names,
            calls: state.calls,
            current_turn: state.current_turn,
            current_at_ms: state.current_at_ms,
        };
        self.carry.update(|map| {
            if map.len() >= CARRY_CAP && !map.contains_key(session_id) {
                map.pop_first();
            }
            map.insert(session_id.to_owned(), next_carry.clone());
        });
        Ok(ProjectedStats {
            entries,
            scopes: 1,
            events,
            last_pos: last_seq,
        })
    }

    /// Drain all un-projected gates for `session_id` up to its latest committed `seq`.
    pub async fn project_session(&self, session_id: &str) -> Result<ProjectedStats, LogQueryError> {
        let mut total = ProjectedStats::default();
        loop {
            let step = self.project_session_once(session_id).await?;
            if step.entries == 0 {
                return Ok(total);
            }
            total.entries = total.entries.saturating_add(step.entries);
            total.scopes = 1;
            total.events = total.events.saturating_add(step.events);
            total.last_pos = total.last_pos.max(step.last_pos);
        }
    }

    /// Drain only sessions marked dirty in the attached `DirtySessions` tracker (`O(dirty_sessions)`).
    pub async fn drain_dirty(&self) -> Result<ProjectedStats, LogQueryError> {
        let Some(dirty) = &self.dirty else {
            return self.reconcile_all().await;
        };
        let sessions = dirty.take_dirty();
        let mut total = ProjectedStats::default();
        for id in sessions {
            let step = self.project_session(&id).await?;
            total.entries = total.entries.saturating_add(step.entries);
            total.scopes = total.scopes.saturating_add(step.scopes);
            total.events = total.events.saturating_add(step.events);
            total.last_pos = total.last_pos.max(step.last_pos);
        }
        Ok(total)
    }

    /// 1-query cold startup / crash-recovery catch-up across all sessions in the store.
    pub async fn reconcile_all(&self) -> Result<ProjectedStats, LogQueryError> {
        let Some(tips) = self
            .store
            .session_tips()
            .await
            .map_err(LogQueryError::Store)?
        else {
            return Ok(ProjectedStats::default());
        };
        let mut total = ProjectedStats::default();
        for (session_id, tip_seq) in tips {
            if tip_seq == 0 {
                continue;
            }
            let cursor = self
                .sink
                .cursor(Partition(0), &self.reader_key(&session_id))
                .await?;
            if tip_seq <= cursor {
                continue;
            }
            let step = self.project_session(&session_id).await?;
            total.entries = total.entries.saturating_add(step.entries);
            total.scopes = total.scopes.saturating_add(step.scopes);
            total.events = total.events.saturating_add(step.events);
            total.last_pos = total.last_pos.max(step.last_pos);
        }
        Ok(total)
    }
}

impl<S, K, C> LogCatchUp for GateLogProjector<S, K, C>
where
    S: GateStore + Send + Sync + 'static,
    K: LogSink + Send + Sync + 'static,
    C: ScopeClassifier + Send + Sync + 'static,
{
    fn catch_up<'a>(
        &'a self,
        scope: Option<&'a str>,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            match scope {
                Some(scope) => self.project_session(scope).await.map(|_| ()),
                None => self.drain_dirty().await.map(|_| ()),
            }
        })
    }
}

#[derive(Default)]
struct GateCollector {
    gates: Vec<(u64, Vec<u8>)>,
    templates: HashMap<Hash, Vec<u8>>,
    chunks: HashMap<Hash, Vec<u8>>,
}

impl LiveSink for GateCollector {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates.push((seq, record.to_vec()));
        Ok(())
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.templates.insert(digest, body.to_vec());
        Ok(())
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.insert(key.hash, body.to_vec());
        Ok(())
    }
}

struct PrefixChunkSink<'a> {
    out: &'a mut HashMap<Hash, Vec<u8>>,
}

impl ChunkSink for PrefixChunkSink<'_> {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.out.insert(key.hash, body.to_vec());
        Ok(())
    }
}

struct SessionFoldState<'a> {
    scope: &'a str,
    meta: nanocode_log_query::ScopeMeta,
    max_text: usize,
    templates: HashMap<Hash, Vec<u8>>,
    inline_chunks: HashMap<Hash, Vec<u8>>,
    tool_names: Vec<String>,
    calls: HashMap<(u64, u64), (String, String)>,
    current_turn: Option<String>,
    carried_turn: Option<String>,
    current_at_ms: i64,
}

impl SessionFoldState<'_> {
    fn fold_gate(&mut self, seq: u64, entries: &[Entry], batch: &mut ProjectedBatch) {
        let mut gate_at = self.current_at_ms;
        for entry in entries {
            if let Entry::Value {
                what: ValueKind::Time,
                bytes,
            } = entry
                && bytes.len() == 8
            {
                let raw = u64::from_le_bytes(bytes.as_slice().try_into().unwrap_or([0; 8]));
                gate_at = i64::try_from(raw).unwrap_or(i64::MAX);
            }
        }
        self.current_at_ms = gate_at;
        let seq_i = i64::try_from(seq).unwrap_or(i64::MAX);
        batch
            .scopes
            .entry(self.scope.to_owned())
            .and_modify(|row| row.updated_at_ms = row.updated_at_ms.max(gate_at))
            .or_insert_with(|| ScopeRow {
                scope: self.scope.to_owned(),
                tenant: self.meta.tenant.clone(),
                kind: self.meta.kind.clone(),
                excluded: self.meta.excluded,
                updated_at_ms: gate_at,
            });
        let session = batch
            .sessions
            .entry(self.scope.to_owned())
            .or_insert_with(|| nanocode_log_query::SessionDelta {
                scope: self.scope.to_owned(),
                tenant: self.meta.tenant.clone(),
                kind: self.meta.kind.clone(),
                excluded: self.meta.excluded,
                first_at_ms: gate_at,
                updated_at_ms: gate_at,
                ..Default::default()
            });
        if session.first_at_ms == 0 || (gate_at > 0 && gate_at < session.first_at_ms) {
            session.first_at_ms = gate_at;
        }
        session.updated_at_ms = session.updated_at_ms.max(gate_at);

        let mut ordinal: i32 = 0;
        for entry in entries {
            match entry {
                Entry::Template(digest) => {
                    if let Some(body) = self.templates.get(digest)
                        && let Some(names) = parse_template_tool_names(body)
                    {
                        self.tool_names = names;
                    }
                }
                Entry::Tools(names) => {
                    self.tool_names = names.clone();
                }
                Entry::Input {
                    class: InputClass::Prompt | InputClass::Steer,
                    content,
                    ..
                } => {
                    let bytes = self.resolve_prefix(content);
                    let (turn_id, actor, prompt) = parse_input_frame(&bytes, seq, self.max_text);
                    if self.current_turn.as_deref() != Some(turn_id.as_str()) {
                        self.calls.clear();
                    }
                    let already_counted = self.carried_turn.as_deref() == Some(turn_id.as_str());
                    self.current_turn = Some(turn_id.clone());
                    let key = (self.scope.to_owned(), turn_id.clone());
                    let mut is_new = false;
                    let turn = batch.turns.entry(key).or_insert_with(|| {
                        is_new = true;
                        TurnDelta {
                            scope: self.scope.to_owned(),
                            turn_id,
                            tenant: self.meta.tenant.clone(),
                            scope_kind: self.meta.kind.clone(),
                            excluded: self.meta.excluded,
                            seq: seq_i,
                            status: "admitted".to_owned(),
                            started_at_ms: gate_at,
                            ended_at_ms: gate_at,
                            ..Default::default()
                        }
                    });
                    if is_new
                        && !already_counted
                        && let Some(sess) = batch.sessions.get_mut(self.scope)
                    {
                        sess.turn_count += 1;
                    }
                    if !prompt.is_empty() && turn.prompt.is_empty() {
                        turn.prompt = prompt;
                    }
                    if !actor.is_empty() && turn.actor.is_empty() {
                        turn.actor = actor;
                    }
                }
                Entry::Output {
                    call: out_call,
                    blocks,
                } => {
                    let turn_id = self
                        .current_turn
                        .clone()
                        .unwrap_or_else(|| format!("seq-{seq}"));
                    for (idx, block) in blocks.iter().enumerate() {
                        match block {
                            Block::Text(text) => {
                                if !text.is_empty() {
                                    let turn = self.ensure_turn(batch, &turn_id, seq_i, gate_at);
                                    append_bounded(&mut turn.response, text, self.max_text);
                                }
                            }
                            Block::ToolUse { id, tool, input } => {
                                let tool_name = self
                                    .tool_names
                                    .get(*tool as usize)
                                    .cloned()
                                    .unwrap_or_else(|| format!("tool_{tool}"));
                                self.calls.insert(
                                    (*out_call, idx as u64),
                                    (id.clone(), tool_name.clone()),
                                );
                                let text = bounded_utf8(input, self.max_text);
                                self.push_event(
                                    batch,
                                    EventRow {
                                        scope: self.scope.to_owned(),
                                        seq: seq_i,
                                        ordinal,
                                        tenant: self.meta.tenant.clone(),
                                        scope_kind: self.meta.kind.clone(),
                                        excluded: self.meta.excluded,
                                        turn_id: turn_id.clone(),
                                        kind: "tool_call".to_owned(),
                                        tool: tool_name,
                                        call_id: id.clone(),
                                        text,
                                        payload: String::new(),
                                        at_ms: gate_at,
                                        ..Default::default()
                                    },
                                );
                                ordinal += 1;
                            }
                            _ => {}
                        }
                    }
                }
                Entry::Result {
                    call,
                    block,
                    status,
                    content,
                } => {
                    let turn_id = self
                        .current_turn
                        .clone()
                        .unwrap_or_else(|| format!("seq-{seq}"));
                    let (call_id, tool_name) = self
                        .calls
                        .get(&(*call, *block))
                        .cloned()
                        .unwrap_or_default();
                    let raw_bytes = self.resolve_prefix(content);
                    let text = if crate::gate_sim::mutated(
                        crate::gate_sim::GateMutation::GateChunkUnbounded,
                    ) {
                        String::from_utf8_lossy(&raw_bytes).into_owned()
                    } else {
                        bounded_utf8(&raw_bytes, self.max_text)
                    };
                    let status_str = match status {
                        Status::Ok => "ok",
                        Status::Error => "error",
                        Status::Unknown => "unknown",
                        Status::NotRun => "not_run",
                    };
                    self.push_event(
                        batch,
                        EventRow {
                            scope: self.scope.to_owned(),
                            seq: seq_i,
                            ordinal,
                            tenant: self.meta.tenant.clone(),
                            scope_kind: self.meta.kind.clone(),
                            excluded: self.meta.excluded,
                            turn_id,
                            kind: "tool_result".to_owned(),
                            tool: tool_name,
                            call_id,
                            status: status_str.to_owned(),
                            text,
                            payload: String::new(),
                            at_ms: gate_at,
                        },
                    );
                    ordinal += 1;
                }
                Entry::Close(outcome) => {
                    // Only close an active turn; compaction gates carry forward the previous
                    // turn's Close entry when no turn is open and must not fabricate phantom turns.
                    if let Some(turn_id) = self.current_turn.take() {
                        let turn = self.ensure_turn(batch, &turn_id, seq_i, gate_at);
                        turn.status = "finished".to_owned();
                        turn.outcome = match outcome {
                            Outcome::Completed => "completed",
                            Outcome::Failed => "failed",
                            Outcome::Interrupted => "interrupted",
                            Outcome::Cancelled => "cancelled",
                        }
                        .to_owned();
                        turn.ended_at_ms = turn.ended_at_ms.max(gate_at);
                    }
                    self.carried_turn = None;
                    self.calls.clear();
                }
                Entry::Summary(content) => {
                    let raw_bytes = self.resolve_prefix(content);
                    let text = bounded_utf8(&raw_bytes, self.max_text);
                    if !text.is_empty() {
                        self.push_event(
                            batch,
                            EventRow {
                                scope: self.scope.to_owned(),
                                seq: seq_i,
                                ordinal,
                                tenant: self.meta.tenant.clone(),
                                scope_kind: self.meta.kind.clone(),
                                excluded: self.meta.excluded,
                                kind: "summary".to_owned(),
                                text,
                                payload: String::new(),
                                at_ms: gate_at,
                                ..Default::default()
                            },
                        );
                        ordinal += 1;
                    }
                }
                _ => {}
            }
        }
    }

    fn ensure_turn<'b>(
        &self,
        batch: &'b mut ProjectedBatch,
        turn_id: &str,
        seq_i: i64,
        at_ms: i64,
    ) -> &'b mut TurnDelta {
        let key = (self.scope.to_owned(), turn_id.to_owned());
        let mut is_new = false;
        let turn = batch.turns.entry(key).or_insert_with(|| {
            is_new = true;
            TurnDelta {
                scope: self.scope.to_owned(),
                turn_id: turn_id.to_owned(),
                tenant: self.meta.tenant.clone(),
                scope_kind: self.meta.kind.clone(),
                excluded: self.meta.excluded,
                seq: seq_i,
                started_at_ms: at_ms,
                ended_at_ms: at_ms,
                ..Default::default()
            }
        });
        if is_new
            && self.carried_turn.as_deref() != Some(turn_id)
            && let Some(sess) = batch.sessions.get_mut(self.scope)
        {
            sess.turn_count += 1;
        }
        turn
    }

    fn push_event(&self, batch: &mut ProjectedBatch, row: EventRow) {
        batch.push_event(row);
    }

    fn resolve_prefix(&self, content: &Content) -> Vec<u8> {
        match content {
            Content::Inline(bytes) => {
                let take = bytes.len().min(self.max_text);
                bytes[..take].to_vec()
            }
            Content::Chunks { chunks: refs, .. } => {
                let unbounded =
                    crate::gate_sim::mutated(crate::gate_sim::GateMutation::GateChunkUnbounded);
                let mut out = Vec::with_capacity(self.max_text.min(4096));
                for r in refs {
                    if !unbounded && out.len() >= self.max_text {
                        break;
                    }
                    if let Some(body) = self.inline_chunks.get(&r.hash) {
                        let take = if unbounded {
                            body.len()
                        } else {
                            body.len().min(self.max_text - out.len())
                        };
                        out.extend_from_slice(&body[..take]);
                    }
                }
                out
            }
            Content::Same { .. } | Content::Workspace { .. } => Vec::new(),
        }
    }
}

fn read_var(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for (idx, &byte) in bytes.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[idx + 1..]));
        }
        shift += 7;
    }
    None
}

fn parse_input_frame(bytes: &[u8], seq: u64, max_text: usize) -> (String, String, String) {
    let fallback = || {
        (
            format!("seq-{seq}"),
            String::new(),
            bounded_utf8(bytes, max_text),
        )
    };
    let Some((turn_len, rest)) = read_var(bytes) else {
        return fallback();
    };
    let turn_len = usize::try_from(turn_len).unwrap_or(usize::MAX);
    if rest.len() < turn_len {
        return fallback();
    }
    let turn_id = String::from_utf8_lossy(&rest[..turn_len]).into_owned();
    let rest = &rest[turn_len..];
    let Some((a_len, rest)) = read_var(rest) else {
        return fallback();
    };
    let a_len = usize::try_from(a_len).unwrap_or(usize::MAX);
    if rest.len() < a_len {
        return fallback();
    }
    let rest = &rest[a_len..];
    let Some((b_len, rest)) = read_var(rest) else {
        return fallback();
    };
    let b_len = usize::try_from(b_len).unwrap_or(usize::MAX);
    if rest.len() < b_len {
        return fallback();
    }
    let rest = &rest[b_len..];
    let Some((meta_len, rest)) = read_var(rest) else {
        return fallback();
    };
    let meta_len = usize::try_from(meta_len).unwrap_or(usize::MAX);
    if rest.len() < meta_len {
        return fallback();
    }
    let meta_bytes = &rest[..meta_len];
    let val_bytes = &rest[meta_len..];
    let actor = serde_json::from_slice::<serde_json::Value>(meta_bytes)
        .ok()
        .and_then(|v| {
            v.get("actor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let prompt = serde_json::from_slice::<serde_json::Value>(val_bytes)
        .ok()
        .and_then(|v| {
            v.get("instruction")
                .or_else(|| v.get("text"))
                .or_else(|| v.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .map(|s| bounded_str(s, max_text))
        })
        .unwrap_or_else(|| bounded_utf8(val_bytes, max_text));
    let turn_id = if turn_id.is_empty() {
        format!("seq-{seq}")
    } else {
        turn_id
    };
    (turn_id, actor, prompt)
}

fn parse_template_tool_names(body: &[u8]) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let tools = value
        .get("rendering")
        .and_then(|r| r.get("request"))
        .and_then(|r| r.get("tools"))
        .or_else(|| value.get("tools"))
        .and_then(serde_json::Value::as_array)?;
    let mut names = Vec::with_capacity(tools.len());
    for t in tools {
        let name = t
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        names.push(name.to_owned());
    }
    Some(names)
}

fn bounded_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes && !s.as_bytes().contains(&0) {
        return s.to_owned();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let slice = &s[..end];
    if slice.as_bytes().contains(&0) {
        slice.replace('\0', "")
    } else {
        slice.to_owned()
    }
}

fn bounded_utf8(bytes: &[u8], max_bytes: usize) -> String {
    let slice = &bytes[..bytes.len().min(max_bytes)];
    let text = String::from_utf8_lossy(slice);
    if text.as_bytes().contains(&0) {
        text.replace('\0', "")
    } else {
        text.into_owned()
    }
}

fn append_bounded(target: &mut String, extra: &str, max_bytes: usize) {
    if target.len() >= max_bytes || extra.is_empty() {
        return;
    }
    let rem = max_bytes - target.len();
    let slice = bounded_str(extra, rem);
    target.push_str(&slice);
}
