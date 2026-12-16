use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use nanocode_durability_core::{
    BlockRef, Decision, EffectResult, Fact, InputKind, Intent, IntentTarget, Marker, ModelOut,
    Outcome as FactOutcome, OwnedFact, StoreError, TurnStatus,
};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkRow, ChunkSink, ClientId, Content, Cursor, Entry, GateStore, Hash,
    InputClass, Key, Kind, LiveContext, Outcome, Session, Status, Turn, ValueKind, chunk_body,
    into_chunk_body,
};
use nanocode_sync::AtomMap;
use nanocode_tool_host::effects::Recovered;
use nanocode_workspace_fs::Digest as WorkspaceDigest;
use serde_json::value::RawValue;

use crate::compact::client;
use crate::effects::Tools;
use crate::extract::{Decided, Extract, Summarized, used};
use crate::facts::FactState;
use crate::input::unframed;
use crate::turns::TurnCursor;
use crate::waypoints::{Ungated, Waypoint, Waypoints};
use crate::writer::{GateSession, GatesError};

const MILLIS_BYTES: usize = std::mem::size_of::<u64>();

const INTERRUPTED: &str = "the turn was interrupted";

pub const UNKNOWN_OUTCOME: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub seq: u64,
    pub call: u64,
    pub block: u64,
    pub key: Key,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Recovered { status: Status, bytes: Vec<u8> },
    NotDispatched,
    Unknown,
}

impl GateSession {
    pub fn unresolved(&self) -> Result<Vec<Unresolved>, GatesError> {
        let writer = self.writer()?;
        let Turn::Reconciling { seq, unresolved } = writer.turn() else {
            return Ok(Vec::new());
        };
        Ok(unresolved
            .iter()
            .filter_map(|(call, block)| {
                writer.recovery_key(*call, *block).map(|key| Unresolved {
                    seq: *seq,
                    call: *call,
                    block: *block,
                    key,
                })
            })
            .collect())
    }

    pub fn recovered(&mut self, open: Unresolved, recovery: Recovery) -> Result<bool, GatesError> {
        let (status, bytes) = match recovery {
            Recovery::Recovered { status, bytes } => (status, bytes),
            Recovery::NotDispatched => return Ok(true),
            Recovery::Unknown => (Status::Unknown, UNKNOWN_OUTCOME.as_bytes().to_vec()),
        };
        self.result(open.call, open.block, status, &bytes)?;
        Ok(false)
    }
}

struct Bodies {
    rows: Vec<(ChunkKey, Vec<u8>)>,
}

impl ChunkSink for Bodies {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.rows.push((key, body.to_vec()));
        Ok(())
    }

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        self.rows.push((key, body));
        Ok(())
    }
}

pub(crate) struct Walk {
    base: u64,
    made: u64,
    reach: u64,
    state: FactState,
    started: Option<String>,
    ran: bool,
    ungated: BTreeMap<(u64, u64), Intent<Box<RawValue>>>,
    summarized: Option<Summarized>,
    pending_cost: Option<f64>,
    cursor: Cursor,
    ahead: Cursor,
}

impl Walk {
    pub(crate) fn new(base: u64) -> Self {
        Self {
            base,
            made: 0,
            reach: base,
            state: FactState::default(),
            started: None,
            ran: false,
            ungated: BTreeMap::new(),
            summarized: None,
            pending_cost: None,
            cursor: Cursor::default(),
            ahead: Cursor::default(),
        }
    }

    pub(crate) fn resumed(base: u64, waypoint: &Waypoint) -> Self {
        assert!(waypoint.seq >= base, "a waypoint lies past its walk's base");
        assert!(
            waypoint.reach >= waypoint.seq,
            "a waypoint reaches at least its own fact"
        );
        Self {
            made: waypoint.seq - base,
            reach: waypoint.reach,
            ungated: waypoint.ungated.iter().cloned().collect(),
            ..Self::new(base)
        }
    }

    pub(crate) const fn seq(&self) -> u64 {
        self.base + self.made
    }

    fn push(&mut self, out: &mut Vec<OwnedFact<Box<RawValue>>>, fact: OwnedFact<Box<RawValue>>) {
        self.made += 1;
        let named = match &fact {
            Fact::Marker(Marker::Status {
                status: TurnStatus::Finished { last, .. },
                ..
            }) => *last,
            _ => 0,
        };
        self.reach = self.reach.max(self.seq()).max(named);
        out.push(fact);
    }

    pub(crate) fn summarize(&mut self, out: &mut Vec<OwnedFact<Box<RawValue>>>) {
        if let Some(summary) = self.summarized.take() {
            let turn = self.state.turn.clone();
            self.push(out, Fact::Decision(Decision::Backend(summary.decision)));
            self.push(
                out,
                Fact::ModelOut(ModelOut {
                    turn,
                    response: summary.response,
                    content: None,
                    duration_ns: None,
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                    replayed: false,
                }),
            );
        }
    }

    fn settled(&self) -> bool {
        self.summarized.is_none() && self.started.is_none() && self.state.between_turns()
    }

    fn ungated(&self) -> Ungated {
        self.ungated
            .iter()
            .map(|(at, intent)| (*at, intent.clone()))
            .collect()
    }
}

fn gated_at(live: &LiveContext, index: usize, ahead: &mut Cursor) -> bool {
    let Some(output) = live.get(index, ahead) else {
        return false;
    };
    assert!(
        matches!(output.entry, Entry::Output { .. }),
        "only a model output is gated"
    );
    let gates = live.gates();
    let from = gates.partition_point(output.at.seq);
    let mut next = index + 1;
    for gate in gates.iter().skip(from) {
        while let Some(later) = live
            .get(next, ahead)
            .filter(|later| later.at.seq <= gate.seq)
        {
            if matches!(later.entry, Entry::Output { .. }) {
                return false;
            }
            next += 1;
        }
        if gate.kind == Kind::Effect && gate.turn == output.turn {
            return true;
        }
    }
    false
}

fn starts(
    input: &nanocode_durability_core::Input<Box<RawValue>>,
    started: Option<&str>,
    ran: bool,
) -> bool {
    match input.kind {
        InputKind::Prompt => true,
        InputKind::Harness => {
            !ran && started.is_some_and(|started| started != input.turn)
                && !crate::sim::mutated(crate::sim::Mutation::CloseByPrompt)
        }
        _ => false,
    }
}

fn closed(
    turn: String,
    outcome: Outcome,
    last: u64,
    cost_usd: Option<f64>,
) -> OwnedFact<Box<RawValue>> {
    let finished = |outcome| TurnStatus::Finished {
        last,
        outcome,
        result: RawValue::NULL.to_owned(),
        cost_usd,
    };
    let status = match outcome {
        Outcome::Completed => finished(FactOutcome::Completed),
        Outcome::Failed => finished(FactOutcome::Failed),
        Outcome::Cancelled => finished(FactOutcome::Cancelled),
        Outcome::Interrupted => TurnStatus::Interrupted {
            note: INTERRUPTED.to_owned(),
        },
    };
    Fact::Marker(Marker::Status { turn, status })
}

fn json(bytes: &[u8]) -> Result<Box<RawValue>, GatesError> {
    let text = std::str::from_utf8(bytes).map_err(|error| GatesError::Facts(error.to_string()))?;
    RawValue::from_string(text.to_owned()).map_err(|error| GatesError::Facts(error.to_string()))
}

impl GateSession {
    #[inline(never)]
    pub(crate) fn plain_chunks<'a>(
        &'a self,
        hashes: &'a [Hash],
    ) -> crate::GateFuture<'a, Result<Vec<ChunkRow>, GatesError>> {
        Box::pin(self.plain_chunks_inner(hashes))
    }

    async fn plain_chunks_inner(&self, hashes: &[Hash]) -> Result<Vec<ChunkRow>, GatesError> {
        let writer = self.writer()?;
        let live = writer.live();
        let pending = writer.pending_chunks();
        let mut out = Vec::with_capacity(hashes.len());
        let mut keys = Vec::new();
        for hash in hashes {
            if let Some(row) = pending.iter().find(|row| row.hash == *hash) {
                out.push(row.clone());
            } else if let Some((row, compressed)) = self.recent_chunk(hash) {
                let body = if compressed.is_none() {
                    row.body.clone()
                } else {
                    chunk_body(row, *compressed)
                        .map_err(|error| GatesError::Facts(error.to_string()))?
                };
                out.push(ChunkRow {
                    hash: row.hash,
                    body,
                });
            } else if let Some(key) = live.chunk(hash) {
                keys.push(key);
            } else {
                return Err(GatesError::Facts(
                    "a chunk is outside the live context".to_owned(),
                ));
            }
        }
        if !keys.is_empty() {
            let mut bodies = Bodies { rows: Vec::new() };
            self.chunks(&keys, &mut bodies).await?;
            let live = self.live()?;
            for (key, body) in bodies.rows {
                let row = ChunkRow {
                    hash: key.hash,
                    body,
                };
                let body = chunk_body(&row, live.compressed(key.seq))
                    .map_err(|error| GatesError::Facts(error.to_string()))?;
                out.push(ChunkRow {
                    hash: key.hash,
                    body,
                });
            }
        }
        Ok(out)
    }

    fn inline_bytes<'a>(&'a self, content: &'a Content) -> Result<Option<&'a [u8]>, GatesError> {
        let live = self.live()?;
        match live.resolve(content) {
            std::borrow::Cow::Borrowed(Content::Inline(bytes)) => Ok(Some(bytes.as_slice())),
            std::borrow::Cow::Borrowed(Content::Chunks { chunks, .. }) if chunks.len() == 1 => {
                Ok(self.decoded_chunks.get(&chunks[0].hash).map(Vec::as_slice))
            }
            _ => Ok(None),
        }
    }

    #[inline(never)]
    pub fn bytes<'a>(
        &'a self,
        content: &'a Content,
    ) -> crate::GateFuture<'a, Result<Vec<u8>, GatesError>> {
        Box::pin(self.bytes_inner(content))
    }

    async fn bytes_inner(&self, content: &Content) -> Result<Vec<u8>, GatesError> {
        let live = self.live()?;
        match &*live.resolve(content) {
            Content::Inline(bytes) => Ok(bytes.clone()),
            Content::Chunks { chunks, .. } => {
                if chunks.len() == 1
                    && let Some(body) = self.decoded_chunks.get(&chunks[0].hash)
                {
                    return Ok(body.clone());
                }
                if !self.decoded_chunks.is_empty()
                    && chunks
                        .iter()
                        .all(|chunk| self.decoded_chunks.contains_key(&chunk.hash))
                {
                    let total = chunks
                        .iter()
                        .map(|chunk| self.decoded_chunks[&chunk.hash].len())
                        .sum();
                    let mut bytes = Vec::with_capacity(total);
                    for chunk in chunks {
                        bytes.extend_from_slice(&self.decoded_chunks[&chunk.hash]);
                    }
                    return Ok(bytes);
                }
                let hashes: Vec<Hash> = chunks.iter().map(|chunk| chunk.hash).collect();
                let rows = self.plain_chunks(&hashes).await?;
                let mut bytes = Vec::new();
                for chunk in chunks {
                    let row = rows
                        .iter()
                        .find(|row| row.hash == chunk.hash)
                        .ok_or_else(|| GatesError::Facts("a chunk row is missing".to_owned()))?;
                    bytes.extend_from_slice(&row.body);
                }
                Ok(bytes)
            }
            Content::Same { .. } => Err(GatesError::Facts(
                "a repeated content names no inline content".to_owned(),
            )),
            Content::Workspace {
                hash, len, path, ..
            } => {
                let workspace = self.workspace.as_ref().ok_or_else(|| {
                    GatesError::Facts("a workspace view needs the workspace to rebuild".to_owned())
                })?;
                let digest = crate::sim::viewed(&**workspace, path, WorkspaceDigest(*hash));
                let blob = workspace
                    .store()
                    .blob(&digest)
                    .await
                    .map_err(|failure| GatesError::Facts(failure.to_string()))?;
                let bytes = blob.bytes().to_vec();
                if !crate::sim::mutated(crate::sim::Mutation::ViewUnverified)
                    && (bytes.len() as u64 != *len || WorkspaceDigest::of(&bytes) != digest)
                {
                    return Err(GatesError::Facts(
                        "a workspace view does not match its hash and length".to_owned(),
                    ));
                }
                Ok(bytes)
            }
        }
    }

    fn tool_use(&self, call: u64, block: u64, extract: &dyn Extract) -> Option<(String, String)> {
        let live = self.live().ok()?;
        let turn = live.gates().last()?.turn;
        live.recent()
            .iter()
            .rev()
            .filter(|live| live.turn == turn)
            .find_map(|live| match &live.entry {
                Entry::Output {
                    call: known,
                    blocks,
                } if *known == call => {
                    let used = used(extract, blocks, usize::try_from(block).ok()?)?;
                    Some((used.id, used.tool))
                }
                _ => None,
            })
    }

    async fn reconcile(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        self.reconcile_settled(extract).await?;
        let unresolved = self.unresolved()?;
        let replayable = if unresolved.is_empty() {
            std::collections::HashSet::new()
        } else {
            self.replayable().await?
        };
        for open in unresolved {
            let unknown = extract
                .failed(UNKNOWN_OUTCOME)
                .and_then(|json| extract.result(&json))
                .map(|(_, bytes)| Recovery::Recovered {
                    status: Status::Unknown,
                    bytes,
                })
                .map_err(GatesError::Facts)?;
            let Some((id, tool)) = self.tool_use(open.call, open.block, extract) else {
                self.recovered(open, unknown)?;
                continue;
            };
            let recovery = if crate::sim::mutated(crate::sim::Mutation::RecoverSkipped) {
                unknown
            } else if crate::cells::CELL_TOOLS.contains(&tool.as_str())
                && replayable.contains(&id)
                && !crate::sim::mutated(crate::sim::Mutation::CellsUnreplayed)
            {
                Recovery::NotDispatched
            } else if tools.effect(&tool).needs_row() {
                match tools.recover(&tool, &open.key).await {
                    Ok(Recovered::Output(output)) => extract
                        .recovered(&output)
                        .and_then(|json| extract.result(&json).ok())
                        .map_or(unknown, |(status, bytes)| Recovery::Recovered {
                            status,
                            bytes,
                        }),
                    Ok(Recovered::NotDispatched) => Recovery::NotDispatched,
                    Ok(Recovered::Unknown) | Err(_) => unknown,
                }
            } else {
                Recovery::NotDispatched
            };
            let recovery = match recovery {
                Recovery::Recovered {
                    status: Status::Unknown,
                    ..
                } if crate::sim::mutated(crate::sim::Mutation::RedispatchOnResume) => {
                    Recovery::NotDispatched
                }
                recovery => recovery,
            };
            if self.recovered(open, recovery)? {
                keys.insert(id, open.key);
            }
        }
        Ok(())
    }

    pub async fn read_facts(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<Option<Vec<OwnedFact<Box<RawValue>>>>, GatesError> {
        if !self.unresolved()?.is_empty() {
            return Ok(None);
        }
        self.rebuild(0, extract, tools, &AtomMap::new())
            .await
            .map(|(facts, _)| Some(facts))
    }

    /// Hands each turn fact the first entries live entries name to each, one at a time, so a
    /// fold over them holds one decoded input rather than all of them.
    pub(crate) async fn turn_facts(
        &self,
        entries: usize,
        extract: &dyn Extract,
        each: &mut (dyn FnMut(OwnedFact<Box<RawValue>>) + Send),
    ) -> Result<(), GatesError> {
        let mut cursor = TurnCursor::default();
        self.turn_facts_between(&mut cursor, 0, entries, extract, each)
            .await
    }

    /// Hands each turn fact live entries from..to name to each, walking on from cursor, which ends
    /// where the walk stopped: so a walk that resumes at to from that cursor names what one walk
    /// from 0 would.
    pub(crate) async fn turn_facts_between(
        &self,
        cursor: &mut TurnCursor,
        from: usize,
        to: usize,
        extract: &dyn Extract,
        each: &mut (dyn FnMut(OwnedFact<Box<RawValue>>) + Send),
    ) -> Result<(), GatesError> {
        let writer = self.writer()?;
        let held = writer.live().len();
        if to > held || from > to {
            return Err(GatesError::Facts(format!(
                "a turn walk over live entries {from}..{to} passes the {held} the live context holds"
            )));
        }
        if from == 0 {
            for live in writer.live().iter().take(to) {
                self.turn_fact(cursor, &live.entry, extract, each).await?;
            }
            return Ok(());
        }
        let mut at = Cursor::default();
        for index in from..to {
            let live = writer.live().get(index, &mut at).ok_or_else(|| {
                GatesError::Facts(format!("the live context holds no entry {index}"))
            })?;
            self.turn_fact(cursor, &live.entry, extract, each).await?;
        }
        Ok(())
    }

    #[inline(never)]
    fn turn_fact<'a>(
        &'a self,
        cursor: &'a mut TurnCursor,
        entry: &'a Entry,
        extract: &'a dyn Extract,
        each: &'a mut (dyn FnMut(OwnedFact<Box<RawValue>>) + Send),
    ) -> crate::GateFuture<'a, Result<(), GatesError>> {
        Box::pin(self.turn_fact_inner(cursor, entry, extract, each))
    }

    async fn turn_fact_inner(
        &self,
        cursor: &mut TurnCursor,
        entry: &Entry,
        extract: &dyn Extract,
        each: &mut (dyn FnMut(OwnedFact<Box<RawValue>>) + Send),
    ) -> Result<(), GatesError> {
        if cursor.summarized
            && !matches!(
                entry,
                Entry::Seen(_) | Entry::Value { .. } | Entry::Close(_)
            )
            && !client(entry)
        {
            return Ok(());
        }
        match entry {
            Entry::Input { class, content, .. } => {
                let bytes = match self.inline_bytes(content)? {
                    Some(bytes) => Cow::Borrowed(bytes),
                    None => Cow::Owned(self.bytes(content).await?),
                };
                let (input, _) = unframed(*class, &bytes).map_err(GatesError::Facts)?;
                cursor.turn.clone_from(&input.turn);
                if input.kind == InputKind::Prompt {
                    cursor.started = Some(input.turn.clone());
                }
                each(Fact::Input(input));
            }
            Entry::Summary(content) => {
                let bytes = match self.inline_bytes(content)? {
                    Some(bytes) => Cow::Borrowed(bytes),
                    None => Cow::Owned(self.bytes(content).await?),
                };
                extract.summary(&bytes).map_err(GatesError::Facts)?;
                cursor.summarized = true;
            }
            Entry::Close(outcome) => {
                let closing = cursor
                    .started
                    .take()
                    .unwrap_or_else(|| std::mem::take(&mut cursor.turn));
                each(closed(closing, *outcome, 0, None));
                cursor.turn.clear();
            }
            Entry::Seen(_) => cursor.summarized = false,
            Entry::Output { .. }
            | Entry::Result { .. }
            | Entry::Template(_)
            | Entry::Value { .. }
            | Entry::Tools(_) => {}
        }
        Ok(())
    }

    pub(crate) async fn rebuild(
        &mut self,
        base: u64,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, Waypoints), GatesError> {
        self.reconcile(extract, tools, keys).await?;
        let writer = self.writer()?;
        let count = writer.live().len() + writer.pending().len();
        let (facts, state, waypoints) = self.rebuild_entries(base, count, extract, tools).await?;
        self.facts = state;
        Ok((facts, waypoints))
    }

    pub(crate) async fn rebuild_prefix(
        &mut self,
        base: u64,
        entries: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<Vec<OwnedFact<Box<RawValue>>>, GatesError> {
        let (facts, _, _) = self.rebuild_entries(base, entries, extract, tools).await?;
        Ok(facts)
    }

    pub(crate) async fn walked_from(
        &mut self,
        base: u64,
        from: usize,
        state: FactState,
        count: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, FactState), GatesError> {
        let mut walk = Walk {
            state,
            ..Walk::new(base)
        };
        let track_outputs = self.workspace.is_some();
        let last_close = self.writer()?.live().last_close().map(|(index, _)| index);
        let mut facts = Vec::new();
        for index in from..count {
            let keep_reads = track_outputs && last_close.is_none_or(|close| index > close);
            self.walked(
                &mut walk, index, keep_reads, extract, tools, None, &mut facts,
            )
            .await?;
        }
        walk.summarize(&mut facts);
        Ok((facts, walk.state))
    }

    async fn rebuild_entries(
        &mut self,
        base: u64,
        count: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, FactState, Waypoints), GatesError> {
        let writer = self.writer()?;
        let held = writer.live().len();
        let pending_close = (held..count)
            .rev()
            .find(|&index| matches!(writer.pending()[index - held], Entry::Close(_)));
        let last_close = pending_close.or_else(|| match writer.live().last_close() {
            Some((index, _)) if index < count => Some(index),
            Some(_) => writer
                .live()
                .iter()
                .take(count)
                .enumerate()
                .filter(|(_, live)| matches!(live.entry, Entry::Close(_)))
                .map(|(index, _)| index)
                .last(),
            None => None,
        });
        let missing_keys = {
            let writer = self.writer()?;
            let live = writer.live();
            let pending_chunks = writer.pending_chunks();
            let mut missing = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut scan = Cursor::default();
            for index in 0..count {
                let held_entry;
                let entry = match live.get(index, &mut scan) {
                    Some(found) => {
                        held_entry = found;
                        &held_entry.entry
                    }
                    None => &writer.pending()[index - held],
                };
                let content = match entry {
                    Entry::Input { content, .. }
                    | Entry::Result { content, .. }
                    | Entry::Summary(content) => content,
                    _ => continue,
                };
                if let Content::Chunks { chunks, .. } = &*live.resolve(content) {
                    for chunk in chunks {
                        if self.decoded_chunks.contains_key(&chunk.hash)
                            || pending_chunks.iter().any(|row| row.hash == chunk.hash)
                            || self.recent_chunk(&chunk.hash).is_some()
                            || !seen.insert(chunk.hash)
                        {
                            continue;
                        }
                        if let Some(key) = live.chunk(&chunk.hash) {
                            missing.push(key);
                        }
                    }
                }
            }
            missing
        };
        if !missing_keys.is_empty() {
            let mut bodies = Bodies { rows: Vec::new() };
            self.chunks(&missing_keys, &mut bodies).await?;
            let decoded = decompress_chunks(bodies.rows, self.live()?)?;
            self.decoded_chunks.extend(decoded);
        }
        let mut predecoded_outputs: Vec<Option<Result<Box<RawValue>, String>>> = Vec::new();
        #[cfg(not(target_family = "wasm"))]
        if count >= 32 {
            enum PredecodeWork<'a> {
                Output(usize, Cow<'a, [Block]>),
                Result(usize, Status, &'a [u8]),
            }
            let writer = self.writer()?;
            let live = writer.live();
            let mut work: Vec<PredecodeWork<'_>> = Vec::new();
            let mut scan = Cursor::default();
            for index in 0..count {
                match live.get(index, &mut scan) {
                    Some(Cow::Borrowed(found)) => match &found.entry {
                        Entry::Output { blocks, .. } => {
                            work.push(PredecodeWork::Output(
                                index,
                                Cow::Borrowed(blocks.as_slice()),
                            ));
                        }
                        Entry::Result {
                            status, content, ..
                        } if !matches!(content, Content::Workspace { .. }) => {
                            if let Cow::Borrowed(Content::Chunks { chunks, .. }) =
                                live.resolve(content)
                                && chunks.len() == 1
                                && let Some(body) = self.decoded_chunks.get(&chunks[0].hash)
                            {
                                work.push(PredecodeWork::Result(index, *status, body.as_slice()));
                            }
                        }
                        _ => {}
                    },
                    Some(Cow::Owned(found)) => match found.entry {
                        Entry::Output { blocks, .. } => {
                            work.push(PredecodeWork::Output(index, Cow::Owned(blocks)));
                        }
                        Entry::Result {
                            status, content, ..
                        } if !matches!(content, Content::Workspace { .. }) => {
                            if let Content::Chunks { chunks, .. } = &*live.resolve(&content)
                                && chunks.len() == 1
                                && let Some(body) = self.decoded_chunks.get(&chunks[0].hash)
                            {
                                work.push(PredecodeWork::Result(index, status, body.as_slice()));
                            }
                        }
                        _ => {}
                    },
                    None => match &writer.pending()[index - held] {
                        Entry::Output { blocks, .. } => {
                            work.push(PredecodeWork::Output(
                                index,
                                Cow::Borrowed(blocks.as_slice()),
                            ));
                        }
                        Entry::Result {
                            status, content, ..
                        } if !matches!(content, Content::Workspace { .. }) => {
                            if let Cow::Borrowed(Content::Chunks { chunks, .. }) =
                                live.resolve(content)
                                && chunks.len() == 1
                                && let Some(body) = self.decoded_chunks.get(&chunks[0].hash)
                            {
                                work.push(PredecodeWork::Result(index, *status, body.as_slice()));
                            }
                        }
                        _ => {}
                    },
                }
            }
            if work.len() >= 16 {
                let workers = std::thread::available_parallelism()
                    .map(std::num::NonZeroUsize::get)
                    .unwrap_or(1)
                    .min(8)
                    .min(work.len());
                if workers > 1 {
                    let mut buckets: Vec<Vec<PredecodeWork<'_>>> = (0..workers)
                        .map(|_| Vec::with_capacity(work.len().div_ceil(workers)))
                        .collect();
                    for (pos, item) in work.into_iter().enumerate() {
                        buckets[pos % workers].push(item);
                    }
                    let mut parts: Vec<Vec<(usize, Result<Box<RawValue>, String>)>> =
                        Vec::with_capacity(workers);
                    std::thread::scope(|scope| {
                        let mut handles = Vec::with_capacity(workers);
                        for bucket in buckets {
                            if bucket.is_empty() {
                                continue;
                            }
                            handles.push(scope.spawn(move || {
                                let mut local = Vec::with_capacity(bucket.len());
                                for item in bucket {
                                    match item {
                                        PredecodeWork::Output(index, blocks) => {
                                            local.push((index, extract.response(&blocks)));
                                        }
                                        PredecodeWork::Result(index, status, bytes) => {
                                            local.push((index, extract.output(status, bytes)));
                                        }
                                    }
                                }
                                local
                            }));
                        }
                        for handle in handles {
                            parts.push(handle.join().expect("result output worker panicked"));
                        }
                    });
                    predecoded_outputs.resize_with(count, || None);
                    for part in parts {
                        for (index, output) in part {
                            predecoded_outputs[index] = Some(output);
                        }
                    }
                }
            }
        }
        let track_outputs = self.workspace.is_some();
        let mut walk = Walk::new(base);
        let mut waypoints = Waypoints::default();
        let mut facts: Vec<OwnedFact<Box<RawValue>>> = Vec::with_capacity(count);
        for index in 0..count {
            let keep_reads = track_outputs && last_close.is_none_or(|close| index > close);
            let made = facts.len();
            let predecoded = predecoded_outputs.get_mut(index).and_then(Option::take);
            let closed = self
                .walked(
                    &mut walk, index, keep_reads, extract, tools, predecoded, &mut facts,
                )
                .await?;
            for (seq, fact) in (base + made as u64 + 1..).zip(&facts[made..]) {
                waypoints.made(seq, fact);
            }
            if closed && index < held && walk.settled() {
                waypoints.passed(walk.seq(), walk.reach, index + 1, || walk.ungated());
            }
        }
        let made = facts.len();
        walk.summarize(&mut facts);
        for (seq, fact) in (base + made as u64 + 1..).zip(&facts[made..]) {
            waypoints.made(seq, fact);
        }
        assert_eq!(
            facts.len() as u64,
            walk.made,
            "a rebuild counts every fact it makes"
        );
        Ok((facts, walk.state, waypoints))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walked<'a>(
        &'a mut self,
        walk: &'a mut Walk,
        index: usize,
        keep_reads: bool,
        extract: &'a dyn Extract,
        tools: &'a dyn Tools,
        predecoded_output: Option<Result<Box<RawValue>, String>>,
        out: &'a mut Vec<OwnedFact<Box<RawValue>>>,
    ) -> crate::GateFuture<'a, Result<bool, GatesError>> {
        Box::pin(self.walked_inner(
            walk,
            index,
            keep_reads,
            extract,
            tools,
            predecoded_output,
            out,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn walked_inner(
        &mut self,
        walk: &mut Walk,
        index: usize,
        keep_reads: bool,
        extract: &dyn Extract,
        tools: &dyn Tools,
        predecoded_output: Option<Result<Box<RawValue>, String>>,
        out: &mut Vec<OwnedFact<Box<RawValue>>>,
    ) -> Result<bool, GatesError> {
        let writer = self.writer()?;
        let held = writer.live().len();
        let held_entry;
        let (live, entry) = match writer.live().get(index, &mut walk.cursor) {
            Some(found) => {
                held_entry = found;
                (true, &held_entry.entry)
            }
            None => (false, &writer.pending()[index - held]),
        };
        let keep_context_notice =
            matches!(
                entry,
                Entry::Value {
                    what: ValueKind::ContextNotice,
                    ..
                }
            ) && !crate::sim::mutated(crate::sim::Mutation::CompactionContextNoticeDropped);
        if walk.summarized.is_some()
            && !keep_context_notice
            && !matches!(
                entry,
                Entry::Seen(_)
                    | Entry::Value {
                        what: ValueKind::Time
                            | ValueKind::Id
                            | ValueKind::Route
                            | ValueKind::TurnCost,
                        ..
                    }
                    | Entry::Close(_)
            )
            && !client(entry)
        {
            return Ok(false);
        }
        match entry {
            Entry::Input { class, content, .. } => {
                let bytes = match self.inline_bytes(content)? {
                    Some(bytes) => Cow::Borrowed(bytes),
                    None => Cow::Owned(self.bytes(content).await?),
                };
                let (input, keyed) = unframed(*class, &bytes).map_err(GatesError::Facts)?;
                walk.state.turn.clone_from(&input.turn);
                if !keyed {
                    walk.state.unkeyed += 1;
                }
                if starts(&input, walk.started.as_deref(), walk.ran) {
                    walk.started = Some(input.turn.clone());
                    walk.ran = input.kind != InputKind::Prompt;
                } else if walk.started.as_deref() == Some(input.turn.as_str()) {
                    walk.ran |= input.kind == InputKind::Harness;
                }
                if input.kind == InputKind::Harness {
                    if let Some(id) = extract.settled_call(&input.value)
                        && let Some(at) = walk.state.uses.get(&id).copied()
                    {
                        walk.ungated.remove(&at);
                        walk.state.resulted.insert(at);
                    }
                    if extract.clears_round(&input.value) {
                        walk.ungated.clear();
                        walk.state.clear_latest_round();
                    }
                }
                walk.push(out, Fact::Input(input));
            }
            Entry::Output { call, blocks } => {
                walk.ran = true;
                let call = *call;
                // Any earlier round's ungated tool calls have already settled once a new model
                // output arrives; never inject their stale Intent into a later round.
                walk.ungated.retain(|(old_call, _), _| *old_call == call);
                let response = match predecoded_output {
                    Some(response) => response,
                    None => extract.response(blocks),
                }
                .map_err(GatesError::Facts)?;
                walk.push(
                    out,
                    Fact::ModelOut(ModelOut {
                        turn: walk.state.turn.clone(),
                        response,
                        content: None,
                        duration_ns: None,
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                        replayed: false,
                    }),
                );
                let model_out = if crate::sim::mutated(crate::sim::Mutation::RebuildUnbased) {
                    walk.made
                } else {
                    walk.seq()
                };
                walk.state.output(call, blocks, extract, tools, keep_reads);
                let effect = live && gated_at(writer.live(), index, &mut walk.ahead);
                for block in 0..blocks.len() {
                    let Some(used) = used(extract, blocks, block) else {
                        continue;
                    };
                    let intent = Intent {
                        turn: Some(walk.state.turn.clone()),
                        call_id: used.id,
                        tool: used.tool,
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out,
                            block: used.block,
                        }),
                        cell: false,
                    };
                    if effect && tools.effect(&intent.tool).needs_row() {
                        walk.push(out, Fact::Intent(intent));
                    } else {
                        walk.ungated.insert((call, block as u64), intent);
                    }
                }
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let (call, block, status) = (*call, *block, *status);
                if call + 1 < walk.state.calls || walk.state.resulted.contains(&(call, block)) {
                    walk.ungated.remove(&(call, block));
                    walk.state.resulted.insert((call, block));
                    return Ok(false);
                }
                let Some(call_id) = walk.state.id_of(call, block).map(str::to_owned) else {
                    return Err(GatesError::Facts(format!(
                        "a result names call {call} block {block} without a tool use"
                    )));
                };
                let output = match predecoded_output {
                    Some(output) => output,
                    None => {
                        let bytes = match self.inline_bytes(content)? {
                            Some(bytes) => Cow::Borrowed(bytes),
                            None => Cow::Owned(self.bytes(content).await?),
                        };
                        match content {
                            Content::Workspace { .. } => extract.contained(status, &bytes),
                            _ => extract.output(status, &bytes),
                        }
                    }
                }
                .map_err(GatesError::Facts)?;
                if let Some(intent) = walk.ungated.remove(&(call, block)) {
                    walk.push(out, Fact::Intent(intent));
                }
                walk.state.resulted.insert((call, block));
                walk.push(
                    out,
                    Fact::EffectResult(EffectResult {
                        call_id,
                        output,
                        duration_ns: None,
                        status: None,
                        tool: None,
                        structured_result: None,
                    }),
                );
            }
            Entry::Template(digest) => {
                let digest = *digest;
                let body = self.template_body(&digest).await?;
                let decision = json(&body)?;
                if extract.decided(&decision) == Decided::Template {
                    walk.state.template = Some(digest);
                    walk.state.route = None;
                }
                if let Some(id) = extract.settled_call(&decision)
                    && let Some(at) = walk.state.uses.get(&id).copied()
                {
                    walk.ungated.remove(&at);
                    walk.state.resulted.insert(at);
                }
                if extract.clears_round(&decision) {
                    walk.ungated.clear();
                    walk.state.clear_latest_round();
                }
                walk.push(out, Fact::Decision(Decision::Backend(decision)));
            }
            Entry::Value { what, bytes } => {
                let (what, bytes) = (*what, bytes.clone());
                match what {
                    ValueKind::Time => {
                        let millis: [u8; MILLIS_BYTES] =
                            bytes.as_slice().try_into().map_err(|_| {
                                GatesError::Facts("a time value is not eight bytes".to_owned())
                            })?;
                        walk.push(
                            out,
                            Fact::Decision(Decision::Time {
                                unix_millis: u64::from_le_bytes(millis),
                            }),
                        );
                    }
                    ValueKind::Id => {
                        walk.push(
                            out,
                            Fact::Decision(Decision::Id {
                                id: String::from_utf8(bytes)
                                    .map_err(|error| GatesError::Facts(error.to_string()))?,
                            }),
                        );
                    }
                    ValueKind::Route => {
                        walk.state.route = Some(bytes.clone());
                        walk.push(
                            out,
                            Fact::Decision(Decision::Route {
                                model: String::from_utf8(bytes)
                                    .map_err(|error| GatesError::Facts(error.to_string()))?,
                            }),
                        );
                    }
                    ValueKind::ContextNotice => {
                        let notice: crate::facts::StoredContextNotice =
                            serde_json::from_slice(&bytes)
                                .map_err(|error| GatesError::Facts(error.to_string()))?;
                        let turn = if notice.turn.is_empty() {
                            walk.state.turn.clone()
                        } else {
                            notice.turn
                        };
                        walk.push(
                            out,
                            Fact::Marker(Marker::ContextNotice {
                                turn,
                                role: notice.role,
                                text: notice.text,
                                after_model_call_index: notice.after_model_call_index,
                            }),
                        );
                    }
                    ValueKind::TurnCost => {
                        let bytes: [u8; 8] = bytes.as_slice().try_into().map_err(|_| {
                            GatesError::Facts(format!(
                                "stored turn cost has {} bytes, expected 8",
                                bytes.len()
                            ))
                        })?;
                        walk.pending_cost =
                            (!crate::sim::mutated(crate::sim::Mutation::TurnCostUnread))
                                .then(|| f64::from_le_bytes(bytes));
                    }
                }
            }
            Entry::Summary(content) => {
                let bytes = match self.inline_bytes(content)? {
                    Some(bytes) => Cow::Borrowed(bytes),
                    None => Cow::Owned(self.bytes(content).await?),
                };
                walk.summarized = Some(extract.summary(&bytes).map_err(GatesError::Facts)?);
            }
            Entry::Close(outcome) => {
                let turn = walk
                    .started
                    .take()
                    .unwrap_or_else(|| walk.state.turn.clone());
                let last = walk.seq();
                let cost = walk.pending_cost.take();
                walk.push(out, closed(turn, *outcome, last, cost));
                walk.state.closed();
                return Ok(true);
            }
            Entry::Seen(_) => walk.summarize(out),
            Entry::Tools(_) => {}
        }
        Ok(false)
    }
}

const PENDING: &str = "pending";

fn status_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed => "completed",
        Outcome::Failed | Outcome::Interrupted => "failed",
        Outcome::Cancelled => "cancelled",
    }
}

const fn outcome_name(status: Status) -> &'static str {
    match status {
        Status::Ok => "completed",
        Status::Error => "failed",
        Status::Unknown | Status::NotRun => "unknown",
    }
}

fn text_of(value: &serde_json::Value, bytes: &[u8]) -> String {
    nanocode_durability_core::prompt_text(value)
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

pub(crate) async fn steer_read(
    store: &dyn GateStore,
    session: &Session,
    steer: ClientId,
) -> Result<Option<bool>, GatesError> {
    let mut resume = nanocode_gatelog::Resume::new(session.key());
    let head = match store.live(session, &mut resume).await {
        Ok(head) => head,
        Err(StoreError::NotCommitted(_)) => return Ok(None),
        Err(error) => return Err(GatesError::Store(error)),
    };
    let live = resume
        .finish(head)
        .map_err(|error| GatesError::Facts(error.to_string()))?;
    let mut read = SteerRead::new(steer);
    for entry in live.iter() {
        if let Some(answer) = read.feed(&entry.entry) {
            return Ok(answer);
        }
    }
    Ok(read.finish(live.seen(&steer)))
}

pub(crate) struct SteerRead {
    steer: ClientId,
    held: bool,
    open: bool,
}

impl SteerRead {
    pub(crate) const fn new(steer: ClientId) -> Self {
        Self {
            steer,
            held: false,
            open: false,
        }
    }

    pub(crate) fn feed(&mut self, entry: &Entry) -> Option<Option<bool>> {
        match entry {
            Entry::Input {
                class: InputClass::Steer,
                id,
                ..
            } if *id == self.steer => self.held = true,
            Entry::Input {
                class: InputClass::Prompt | InputClass::Harness,
                ..
            } => self.open = true,
            Entry::Output { .. } if self.held => return Some(Some(true)),
            Entry::Close(outcome) if self.held => {
                return Some(Some(*outcome == Outcome::Completed));
            }
            Entry::Close(_) => self.open = false,
            _ => {}
        }
        None
    }

    pub(crate) fn finish(self, seen: bool) -> Option<bool> {
        let open = self.open && !crate::sim::mutated(crate::sim::Mutation::SteerOpenUnread);
        if self.held || (open && !seen) {
            return None;
        }
        Some(seen)
    }
}

fn decompress_chunks(
    rows: Vec<(ChunkKey, Vec<u8>)>,
    live: &LiveContext,
) -> Result<HashMap<Hash, Vec<u8>>, GatesError> {
    #[cfg(not(target_family = "wasm"))]
    if rows.len() >= 16 {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(8)
            .min(rows.len());
        if workers > 1 {
            let total = rows.len();
            let chunk_size = total.div_ceil(workers);
            let mut buckets: Vec<Vec<(Hash, Vec<u8>, Option<u64>)>> = (0..workers)
                .map(|_| Vec::with_capacity(chunk_size))
                .collect();
            for (index, (key, body)) in rows.into_iter().enumerate() {
                buckets[index % workers].push((key.hash, body, live.compressed(key.seq)));
            }
            let mut results: Vec<Result<Vec<(Hash, Vec<u8>)>, GatesError>> =
                Vec::with_capacity(workers);
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for bucket in buckets {
                    if bucket.is_empty() {
                        continue;
                    }
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::with_capacity(bucket.len());
                        for (hash, body, compressed) in bucket {
                            let row = ChunkRow { hash, body };
                            let decoded = into_chunk_body(row, compressed)
                                .map_err(|error| GatesError::Facts(error.to_string()))?;
                            local.push((hash, decoded));
                        }
                        Ok::<_, GatesError>(local)
                    }));
                }
                for handle in handles {
                    results.push(handle.join().expect("chunk decoder worker panicked"));
                }
            });
            let mut plain = HashMap::with_capacity(total);
            for part in results {
                for (hash, body) in part? {
                    plain.insert(hash, body);
                }
            }
            return Ok(plain);
        }
    }
    let mut plain: HashMap<Hash, Vec<u8>> = HashMap::with_capacity(rows.len());
    for (key, body) in rows {
        let row = ChunkRow {
            hash: key.hash,
            body,
        };
        let body = into_chunk_body(row, live.compressed(key.seq))
            .map_err(|error| GatesError::Facts(error.to_string()))?;
        plain.insert(key.hash, body);
    }
    Ok(plain)
}

fn spliced_item(value: serde_json::Value) -> Option<nanocode_durability_core::FactTranscriptItem> {
    use nanocode_durability_core::{FactToolOutcome, FactTranscriptItem};
    let mut map = match value {
        serde_json::Value::Object(map) => map,
        _ => return None,
    };
    let take_str =
        |map: &mut serde_json::Map<String, serde_json::Value>, key: &str| match map.remove(key) {
            Some(serde_json::Value::String(s)) => s,
            _ => String::new(),
        };
    match map.get("kind").and_then(serde_json::Value::as_str)? {
        "user" => Some(FactTranscriptItem::User(take_str(&mut map, "text"))),
        "reasoning" => Some(FactTranscriptItem::Reasoning(take_str(&mut map, "text"))),
        "assistant" => Some(FactTranscriptItem::Assistant(take_str(&mut map, "text"))),
        "tool" => Some(FactTranscriptItem::Tool {
            call_id: take_str(&mut map, "call_id"),
            name: take_str(&mut map, "name"),
            arguments: take_str(&mut map, "arguments"),
            parent_call_id: match map.remove("parent_call_id") {
                Some(serde_json::Value::String(s)) => Some(s),
                _ => None,
            },
        }),
        "tool_result" => {
            let outcome = match map.get("outcome").and_then(serde_json::Value::as_str) {
                Some("failed") => FactToolOutcome::Failed,
                Some("unknown") => FactToolOutcome::Unknown,
                _ => FactToolOutcome::Completed,
            };
            Some(FactTranscriptItem::ToolResult {
                call_id: take_str(&mut map, "call_id"),
                output: take_str(&mut map, "output"),
                outcome,
            })
        }
        _ => None,
    }
}

pub(crate) struct Preloaded {
    pub(crate) resumable: crate::writer::Resumable,
    pub(crate) decoded_chunks: HashMap<Hash, Vec<u8>>,
}

pub(crate) async fn history_typed(
    store: std::sync::Arc<dyn GateStore>,
    session: &Session,
    policy: crate::Policy,
    extract: &dyn Extract,
) -> Result<
    (
        Option<nanocode_durability_core::FactHistory>,
        Option<Preloaded>,
    ),
    GatesError,
> {
    use nanocode_durability_core::{
        FactHistory, FactToolOutcome, FactTranscriptItem, FactTurn, FactTurnStatus,
    };
    let Some(mut opened) =
        GateSession::open_if_present(std::sync::Arc::clone(&store), session.clone(), policy)
            .await?
    else {
        return Ok((None, None));
    };
    opened.tool_uses(extract).await?;
    let prefetched = std::mem::take(&mut opened.prefetched_chunks);
    let known: std::collections::HashSet<ChunkKey> =
        prefetched.iter().map(|(known, _)| *known).collect();
    let keys: Vec<_> = opened
        .live()?
        .chunk_keys()
        .filter(|key| !known.contains(key))
        .collect();
    let mut bodies = Bodies { rows: prefetched };
    if !keys.is_empty() {
        store.chunks(session, &keys, &mut bodies).await?;
    }
    let plain = decompress_chunks(bodies.rows, opened.live()?)?;
    let live = opened.live()?;
    fn resolve_bytes<'a>(
        live: &'a LiveContext,
        plain: &'a HashMap<Hash, Vec<u8>>,
        content: &'a Content,
    ) -> Result<Cow<'a, [u8]>, GatesError> {
        match live.resolve(content) {
            Cow::Borrowed(Content::Inline(bytes)) => Ok(Cow::Borrowed(bytes.as_slice())),
            Cow::Owned(Content::Inline(bytes)) => Ok(Cow::Owned(bytes)),
            resolved => match &*resolved {
                Content::Chunks { chunks, .. } => {
                    if chunks.len() == 1 {
                        let body = plain.get(&chunks[0].hash).ok_or_else(|| {
                            GatesError::Facts("a chunk row is missing".to_owned())
                        })?;
                        return Ok(Cow::Borrowed(body.as_slice()));
                    }
                    let mut out = Vec::new();
                    for chunk in chunks {
                        out.extend_from_slice(plain.get(&chunk.hash).ok_or_else(|| {
                            GatesError::Facts("a chunk row is missing".to_owned())
                        })?);
                    }
                    Ok(Cow::Owned(out))
                }
                Content::Workspace { path, .. } => Ok(Cow::Owned(path.clone().into_bytes())),
                Content::Inline(bytes) => Ok(Cow::Owned(bytes.clone())),
                Content::Same { .. } => Err(GatesError::Facts(
                    "a repeated content names no inline content".to_owned(),
                )),
            },
        }
    }
    let mut predecoded_results: Vec<Option<String>> = Vec::new();
    #[cfg(not(target_family = "wasm"))]
    if !plain.is_empty() && live.len() >= 32 {
        let mut work: Vec<(usize, &[u8])> = Vec::new();
        for (index, entry) in live.iter().enumerate() {
            if let Entry::Result { content, .. } = &entry.entry
                && let Cow::Borrowed(Content::Chunks { chunks, .. }) = live.resolve(content)
                && chunks.len() == 1
                && let Some(body) = plain.get(&chunks[0].hash)
            {
                work.push((index, body.as_slice()));
            }
        }
        if work.len() >= 16 {
            let workers = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(8)
                .min(work.len());
            if workers > 1 {
                let mut buckets: Vec<Vec<(usize, &[u8])>> = (0..workers)
                    .map(|_| Vec::with_capacity(work.len().div_ceil(workers)))
                    .collect();
                for (pos, item) in work.into_iter().enumerate() {
                    buckets[pos % workers].push(item);
                }
                let mut parts: Vec<Vec<(usize, String)>> = Vec::with_capacity(workers);
                std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(workers);
                    for bucket in buckets {
                        if bucket.is_empty() {
                            continue;
                        }
                        handles.push(scope.spawn(move || {
                            let mut local = Vec::with_capacity(bucket.len());
                            for (index, slice) in bucket {
                                let text = match std::str::from_utf8(slice) {
                                    Ok(s) => s.to_owned(),
                                    Err(_) => String::from_utf8_lossy(slice).into_owned(),
                                };
                                local.push((index, text));
                            }
                            local
                        }));
                    }
                    for handle in handles {
                        parts.push(handle.join().expect("history utf8 worker panicked"));
                    }
                });
                predecoded_results.resize_with(live.len(), || None);
                for part in parts {
                    for (index, text) in part {
                        predecoded_results[index] = Some(text);
                    }
                }
            }
        }
    }
    let mut transcript = Vec::with_capacity(live.len());
    let mut prompted: Option<usize> = None;
    let mut turns: Vec<FactTurn> = Vec::new();
    let mut call_ids: HashMap<(u64, u64), String> = HashMap::new();
    for (entry_index, entry) in live.iter().enumerate() {
        match &entry.entry {
            Entry::Input { class, content, .. } => {
                let raw = resolve_bytes(live, &plain, content)?;
                let (input, _) = unframed(*class, &raw).map_err(GatesError::Facts)?;
                let value: serde_json::Value = serde_json::from_str(input.value.get())
                    .map_err(|error| GatesError::Facts(error.to_string()))?;
                match input.kind {
                    InputKind::Prompt => {
                        let text = text_of(&value, input.value.get().as_bytes());
                        turns.push(FactTurn {
                            id: input.turn,
                            preview: nanocode_durability_core::preview_text(&text),
                            status: FactTurnStatus::Pending,
                            input: value,
                        });
                        prompted = Some(transcript.len());
                        transcript.push(FactTranscriptItem::User(text));
                    }
                    InputKind::Steer { .. }
                    | InputKind::Edit { .. }
                    | InputKind::AgentMessage(_) => {
                        let text = text_of(&value, input.value.get().as_bytes());
                        transcript.push(FactTranscriptItem::User(text));
                    }
                    InputKind::Harness => {
                        let raw =
                            serde_json::value::RawValue::from_string(input.value.get().to_owned())
                                .ok();
                        if let Some(decision) = &raw {
                            let spliced: Vec<_> = extract
                                .spliced(decision)
                                .into_iter()
                                .filter_map(spliced_item)
                                .collect();
                            let held = prompted
                                .filter(|at| at + 1 == transcript.len())
                                .is_some_and(|at| {
                                    matches!(&transcript[at], FactTranscriptItem::User(prompt_text)
                                        if spliced.iter().any(|item| matches!(item, FactTranscriptItem::User(t) if t == prompt_text)))
                                });
                            if held {
                                transcript.pop();
                            }
                            transcript.extend(spliced);
                        }
                    }
                }
            }
            Entry::Output { call, blocks } => {
                for (at, block) in blocks.iter().enumerate() {
                    match block {
                        Block::Text(text) => {
                            if !crate::sim::mutated(crate::sim::Mutation::HistoryRepliesDropped) {
                                transcript.push(FactTranscriptItem::Assistant(text.clone()));
                            }
                        }
                        Block::Thinking { text, .. } if !text.is_empty() => {
                            transcript.push(FactTranscriptItem::Reasoning(text.clone()));
                        }
                        Block::ToolUse { id, input, .. } => {
                            let name = extract
                                .intended(blocks, at)
                                .map(|intended| intended.tool)
                                .unwrap_or_default();
                            call_ids.insert((*call, at as u64), id.clone());
                            transcript.push(FactTranscriptItem::Tool {
                                call_id: id.clone(),
                                name,
                                arguments: String::from_utf8_lossy(input).into_owned(),
                                parent_call_id: None,
                            });
                        }
                        Block::Native(bytes) => {
                            if let Some(native) = extract.native(blocks, at) {
                                call_ids.insert((*call, at as u64), native.id.clone());
                                transcript.push(FactTranscriptItem::Tool {
                                    call_id: native.id,
                                    name: native.tool,
                                    arguments: String::from_utf8_lossy(bytes).into_owned(),
                                    parent_call_id: None,
                                });
                            }
                        }
                        Block::Thinking { .. } | Block::Redacted(_) | Block::Retrieve(_) => {}
                    }
                }
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let call_id = call_ids.get(&(*call, *block)).cloned().ok_or_else(|| {
                    GatesError::Facts(format!(
                        "a result names call {call} block {block} without a tool use"
                    ))
                })?;
                let output = match predecoded_results
                    .get_mut(entry_index)
                    .and_then(Option::take)
                {
                    Some(text) => text,
                    None => {
                        let raw = resolve_bytes(live, &plain, content)?;
                        match raw {
                            Cow::Borrowed(slice) => match std::str::from_utf8(slice) {
                                Ok(s) => s.to_owned(),
                                Err(_) => String::from_utf8_lossy(slice).into_owned(),
                            },
                            Cow::Owned(vec) => match String::from_utf8(vec) {
                                Ok(s) => s,
                                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                            },
                        }
                    }
                };
                let outcome = match *status {
                    Status::Ok => FactToolOutcome::Completed,
                    Status::Error => FactToolOutcome::Failed,
                    Status::Unknown | Status::NotRun => FactToolOutcome::Unknown,
                };
                transcript.push(FactTranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome,
                });
            }
            Entry::Close(outcome) => {
                if let Some(turn) = turns
                    .iter_mut()
                    .rev()
                    .find(|turn| turn.status == FactTurnStatus::Pending)
                {
                    turn.status = match *outcome {
                        Outcome::Completed => FactTurnStatus::Completed,
                        Outcome::Failed | Outcome::Interrupted => FactTurnStatus::Failed,
                        Outcome::Cancelled => FactTurnStatus::Cancelled,
                    };
                }
                call_ids.clear();
            }
            Entry::Template(_)
            | Entry::Value { .. }
            | Entry::Summary(_)
            | Entry::Seen(_)
            | Entry::Tools(_) => {}
        }
    }
    opened.decoded_chunks = plain;
    Ok((
        Some(FactHistory { transcript, turns }),
        opened.into_preloaded(),
    ))
}

pub(crate) async fn history(
    store: &dyn GateStore,
    session: &Session,
    extract: &dyn Extract,
) -> Result<Option<serde_json::Value>, GatesError> {
    let (mut live, prefetched) = if store.reads_snapshots()
        && let Some((_, _, live, _, prefetched_chunks, _)) =
            GateSession::kept_live(store, session).await
    {
        (live, prefetched_chunks)
    } else {
        let mut resume = nanocode_gatelog::Resume::new(session.key());
        let head = match store.live(session, &mut resume).await {
            Ok(head) => head,
            Err(StoreError::NotCommitted(_)) => return Ok(None),
            Err(error) => return Err(GatesError::Store(error)),
        };
        let prefetched = resume.take_chunks();
        let live = resume
            .finish(head)
            .map_err(|error| GatesError::Facts(error.to_string()))?;
        (live, prefetched)
    };
    if let Some(names) = extract
        .tools()
        .filter(|_| !crate::sim::mutated(crate::sim::Mutation::ToolTableDropped))
    {
        live.retable(names, |id, tool, input| extract.unlisted(id, tool, input))?;
    }
    let known: std::collections::HashSet<ChunkKey> =
        prefetched.iter().map(|(known, _)| *known).collect();
    let keys: Vec<_> = live
        .chunk_keys()
        .filter(|key| !known.contains(key))
        .collect();
    let mut bodies = Bodies { rows: prefetched };
    if !keys.is_empty() {
        store.chunks(session, &keys, &mut bodies).await?;
    }
    let plain = decompress_chunks(bodies.rows, &live)?;
    let bytes =
        |content: &Content| -> Result<Vec<u8>, GatesError> {
            match &*live.resolve(content) {
                Content::Inline(bytes) => Ok(bytes.clone()),
                Content::Chunks { chunks, .. } => {
                    let mut bytes = Vec::new();
                    for chunk in chunks {
                        bytes.extend_from_slice(plain.get(&chunk.hash).ok_or_else(|| {
                            GatesError::Facts("a chunk row is missing".to_owned())
                        })?);
                    }
                    Ok(bytes)
                }
                Content::Workspace { path, .. } => Ok(path.clone().into_bytes()),
                Content::Same { .. } => Err(GatesError::Facts(
                    "a repeated content names no inline content".to_owned(),
                )),
            }
        };
    let mut transcript = Vec::new();
    let mut prompted: Option<usize> = None;
    let mut turns: Vec<serde_json::Value> = Vec::new();
    let mut outputs: HashMap<u64, Vec<Block>> = HashMap::new();
    for entry in live.iter() {
        match &entry.entry {
            Entry::Input { class, content, .. } => {
                let raw = bytes(content)?;
                let (input, _) = unframed(*class, &raw).map_err(GatesError::Facts)?;
                let value: serde_json::Value = serde_json::from_str(input.value.get())
                    .map_err(|error| GatesError::Facts(error.to_string()))?;
                match input.kind {
                    InputKind::Prompt => {
                        let text = text_of(&value, input.value.get().as_bytes());
                        turns.push(serde_json::json!({
                            "id": input.turn,
                            "preview": nanocode_durability_core::preview_text(&text),
                            "status": PENDING,
                            "input": value,
                        }));
                        prompted = Some(transcript.len());
                        transcript.push(serde_json::json!({"kind": "user", "text": text}));
                    }
                    InputKind::Steer { .. }
                    | InputKind::Edit { .. }
                    | InputKind::AgentMessage(_) => {
                        let text = text_of(&value, input.value.get().as_bytes());
                        transcript.push(serde_json::json!({"kind": "user", "text": text}));
                    }
                    InputKind::Harness => {
                        let raw =
                            serde_json::value::RawValue::from_string(input.value.get().to_owned())
                                .ok();
                        if let Some(decision) = &raw {
                            let spliced = extract.spliced(decision);
                            let held = prompted
                                .filter(|at| at + 1 == transcript.len())
                                .is_some_and(|at| {
                                    spliced.iter().any(|item| {
                                        item["kind"] == "user"
                                            && item["text"] == transcript[at]["text"]
                                    })
                                });
                            if held {
                                transcript.pop();
                            }
                            transcript.extend(spliced);
                        }
                    }
                }
            }
            Entry::Output { call, blocks } => {
                for (at, block) in blocks.iter().enumerate() {
                    match block {
                        Block::Text(text) => {
                            if !crate::sim::mutated(crate::sim::Mutation::HistoryRepliesDropped) {
                                transcript
                                    .push(serde_json::json!({"kind": "assistant", "text": text}));
                            }
                        }
                        Block::Thinking { text, .. } if !text.is_empty() => {
                            transcript.push(serde_json::json!({"kind": "reasoning", "text": text}));
                        }
                        Block::ToolUse { id, input, .. } => {
                            let name = extract
                                .intended(blocks, at)
                                .map(|intended| intended.tool)
                                .unwrap_or_default();
                            transcript.push(serde_json::json!({
                                "kind": "tool",
                                "call_id": id,
                                "name": name,
                                "arguments": String::from_utf8_lossy(input),
                            }));
                        }
                        Block::Native(bytes) => {
                            if let Some(native) = extract.native(blocks, at) {
                                transcript.push(serde_json::json!({
                                    "kind": "tool",
                                    "call_id": native.id,
                                    "name": native.tool,
                                    "arguments": String::from_utf8_lossy(bytes),
                                }));
                            }
                        }
                        Block::Thinking { .. } | Block::Redacted(_) | Block::Retrieve(_) => {}
                    }
                }
                outputs.insert(*call, blocks.clone());
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let call_id = outputs
                    .get(call)
                    .and_then(|blocks| {
                        let at = usize::try_from(*block).ok()?;
                        match blocks.get(at)? {
                            Block::ToolUse { id, .. } => Some(id.clone()),
                            Block::Native(_) => extract.native(blocks, at).map(|native| native.id),
                            _ => None,
                        }
                    })
                    .ok_or_else(|| {
                        GatesError::Facts(format!(
                            "a result names call {call} block {block} without a tool use"
                        ))
                    })?;
                transcript.push(serde_json::json!({
                    "kind": "tool_result",
                    "call_id": call_id,
                    "output": String::from_utf8_lossy(&bytes(content)?),
                    "outcome": outcome_name(*status),
                }));
            }
            Entry::Close(outcome) => {
                if let Some(turn) = turns
                    .iter_mut()
                    .rev()
                    .find(|turn| turn["status"] == PENDING)
                {
                    turn["status"] = status_name(*outcome).into();
                }
                outputs.clear();
            }
            Entry::Template(_)
            | Entry::Value { .. }
            | Entry::Summary(_)
            | Entry::Seen(_)
            | Entry::Tools(_) => {}
        }
    }
    Ok(Some(
        serde_json::json!({"turns": turns, "transcript": transcript}),
    ))
}
