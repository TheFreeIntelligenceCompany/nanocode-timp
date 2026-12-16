use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use nanocode_durability_core::{
    Append, Base, BriefFilter, BriefState, COMPLETION_REQUEST_PREFIX, Decision, Digest,
    EffectResult, Fact, FactLog, FactLogs, FactSink, FoldError, Input, InputKind, Intent,
    IntentTarget, KnownSummary, ListedState, ListedSummary, Marker, ModelOut,
    Outcome as FactOutcome, OwnedFact, OwnedState, OwnerId, OwnerToken, Replay, Snapshot,
    StateStore, StateSummary, StoreError, StoreFuture, StoreRecord, StoredFact, StoredState,
    SummaryFilter, TurnStatus, Value, Values, prompt_preview,
};
use nanocode_gatelog::{
    Block, Call, Committed, Content, Cursor, Effect, GateStore, Hash, Key, LiveContext, Outcome,
    Session, Status, ValueKind, hash,
};
use nanocode_sync::{Atom, AtomMap, OnceCell, OrdMap, Slot};
use nanocode_workspace_fs::{Digest as WorkspaceDigest, Manifest};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::compact::Window;
use crate::effects::{Tools, Workspace};
use crate::extract::{Decided, Extract};
use crate::input::{framed, keyed_id};
use crate::kept::Kept;
use crate::open::Walk;
use crate::task::GateTask;
use crate::turns::{SnapshotTurns, TurnCursor, TurnIndex};
use crate::waypoints::Waypoints;
use crate::writer::{Batch, GateSession, GatesError, Policy};
use nanocode_tool_host::effects::EffectClass;

pub type SharedGates = Arc<dyn GateStore + Send + Sync>;

pub(crate) type Frontier = Arc<AtomicU64>;

const UNREAD: u64 = u64::MAX;

fn frontier() -> Frontier {
    Arc::new(AtomicU64::new(UNREAD))
}

#[derive(Clone)]
pub struct GateConfig {
    pub store: SharedGates,
    pub policy: Policy,
    pub extract: Arc<dyn Extract>,
    pub tools: Arc<dyn Tools>,
    pub workspace: Option<Arc<dyn Workspace>>,
}

pub(crate) const DIGEST_PAGE: usize = 512;

#[derive(Clone, Debug, Default)]
pub(crate) struct DigestLog {
    pages: Vec<Arc<nanocode_sync::ExternalBlob>>,
    tail: Vec<Digest>,
}

impl DigestLog {
    fn from_values(values: &Values) -> Self {
        let mut log = Self::default();
        for &digest in values.iter() {
            log.push(digest);
        }
        log
    }

    fn push(&mut self, digest: Digest) {
        self.tail.push(digest);
        if self.tail.len() >= DIGEST_PAGE && nanocode_sync::external_store().is_some() {
            let mut buf = Vec::with_capacity(self.tail.len() * 32);
            for d in &self.tail {
                buf.extend_from_slice(d.as_bytes());
            }
            if let Some(blob) = nanocode_sync::external_put(&buf) {
                self.pages.push(blob);
                self.tail.clear();
            }
        }
    }

    fn get(&self, index: usize) -> Option<Digest> {
        let sealed = self.pages.len() * DIGEST_PAGE;
        if index >= sealed {
            return self.tail.get(index - sealed).copied();
        }
        let page = index / DIGEST_PAGE;
        let offset = (index % DIGEST_PAGE) * 32;
        let bytes = self.pages[page].read()?;
        let slice = bytes.get(offset..offset + 32)?;
        let mut out = [0_u8; 32];
        out.copy_from_slice(slice);
        Some(Digest::from_bytes(out))
    }

    fn clear(&mut self) {
        self.pages.clear();
        self.tail.clear();
    }

    fn equals_values(&self, other: &Values) -> bool {
        let sealed = self.pages.len() * DIGEST_PAGE;
        if sealed + self.tail.len() != other.len() {
            return false;
        }
        if !other.range(sealed..other.len()).eq(&self.tail) {
            return false;
        }
        for (page, blob) in self.pages.iter().enumerate() {
            let Some(bytes) = blob.read() else {
                return false;
            };
            let base = page * DIGEST_PAGE;
            for (slot, digest) in other.range(base..base + DIGEST_PAGE).enumerate() {
                if bytes.get(slot * 32..slot * 32 + 32) != Some(digest.as_bytes().as_slice()) {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Debug, Default)]
pub(crate) struct FactState {
    pub(crate) blobs: DigestLog,
    pub(crate) turn: String,
    pub(crate) calls: u64,
    pub(crate) unkeyed: u64,
    pub(crate) uses: HashMap<String, (u64, u64)>,
    pub(crate) outputs: HashMap<u64, Vec<Block>>,
    pub(crate) resulted: HashSet<(u64, u64)>,
    pub(crate) template: Option<Hash>,
    pub(crate) route: Option<Vec<u8>>,
    pub(crate) compacting: Option<Box<RawValue>>,
    pub(crate) compacted: Option<u64>,
    pub(crate) replied: String,
}

impl FactState {
    pub(crate) fn between_turns(&self) -> bool {
        self.turn.is_empty()
            && self.calls == 0
            && self.unkeyed == 0
            && self.uses.is_empty()
            && self.outputs.is_empty()
            && self.resulted.is_empty()
            && self.compacting.is_none()
            && self.compacted.is_none()
    }

    pub(crate) fn clear_latest_round(&mut self) {
        let Some(latest) = self.calls.checked_sub(1) else {
            return;
        };
        for &(call, block) in self.uses.values() {
            if call == latest {
                self.resulted.insert((call, block));
            }
        }
    }

    pub(crate) fn closed(&mut self) {
        self.turn.clear();
        self.calls = 0;
        self.unkeyed = 0;
        self.uses.clear();
        self.outputs.clear();
        self.resulted.clear();
        self.compacting = None;
        self.compacted = None;
    }

    pub(crate) fn output(
        &mut self,
        call: u64,
        blocks: &[Block],
        extract: &dyn Extract,
        tools: &dyn Tools,
        keep_reads: bool,
    ) {
        let mut kept_blocks = keep_reads.then(|| Vec::with_capacity(blocks.len()));
        let mut any_read = false;
        for (block, kind) in blocks.iter().enumerate() {
            match kind {
                Block::ToolUse { id, .. } => {
                    self.uses.insert(id.clone(), (call, block as u64));
                }
                Block::Native(_)
                    if !crate::sim::mutated(crate::sim::Mutation::NativeResultDropped) =>
                {
                    if let Some(used) = extract.native(blocks, block) {
                        self.uses.insert(used.id, (call, block as u64));
                    }
                }
                _ => {}
            }
            if let Some(out) = &mut kept_blocks {
                let retain = matches!(kind, Block::ToolUse { .. })
                    && extract
                        .intended(blocks, block)
                        .is_some_and(|intended| tools.reads(&intended.tool));
                if retain {
                    any_read = true;
                    out.push(kind.clone());
                } else {
                    out.push(Block::Native(Vec::new()));
                }
            }
        }
        if any_read && let Some(out) = kept_blocks {
            self.outputs.insert(call, out);
        }
        self.calls = call + 1;
    }

    pub(crate) fn id_of(&self, call: u64, block: u64) -> Option<&str> {
        self.uses
            .iter()
            .find(|(_, at)| **at == (call, block))
            .map(|(id, _)| id.as_str())
    }
}

pub(crate) struct Appended {
    first: u64,
    facts: Vec<StoredFact>,
    blobs: Vec<(Digest, Arc<RawValue>)>,
}

#[derive(Debug, Default)]
enum Retained {
    #[default]
    Unread,
    Held {
        entries: Option<usize>,
    },
    Kept {
        entries: usize,
    },
    Compacted,
}

#[derive(Clone, Copy)]
struct Released {
    base: u64,
    entries: usize,
}

#[derive(Default)]
pub(crate) struct FactSeq {
    last: u64,
    floor: u64,
    retained: Retained,
    prefix: Vec<(u64, StoredFact)>,
    pub(crate) tail: Vec<(u64, StoredFact)>,
    digests: DigestLog,
    blobs: BTreeMap<Digest, Arc<RawValue>>,
    buffered: Vec<Appended>,
    readers: Vec<Weak<AtomicU64>>,
    trimmed: Option<u64>,
    released: Option<Released>,
    kept: Option<Snapshot>,
    waypoints: Waypoints,
}

impl FactSeq {
    pub(crate) fn compacted(&mut self, through: u64) {
        self.prefix.clear();
        self.tail.retain(|(seq, _)| *seq > through);
        let mut named = HashSet::new();
        for (_, fact) in &self.tail {
            self.named(fact, &mut named);
        }
        self.blobs.retain(|digest, _| named.contains(digest));
        self.floor = through;
        self.retained = Retained::Compacted;
        self.released = None;
        self.waypoints = Waypoints::default();
    }

    fn read_by(&mut self, reader: &Frontier) {
        let known = self
            .readers
            .iter()
            .any(|held| std::ptr::eq(held.as_ptr(), Arc::as_ptr(reader)));
        if !known {
            self.readers.push(Arc::downgrade(reader));
        }
    }

    fn all_caught_up(&mut self, seq: u64) -> bool {
        self.readers.retain(|reader| reader.strong_count() > 0);
        self.readers
            .iter()
            .filter_map(Weak::upgrade)
            .map(|reader| reader.load(Ordering::Acquire))
            .filter(|at| *at != UNREAD)
            .all(|at| at >= seq)
    }

    fn trim(&mut self) {
        self.readers.retain(|reader| reader.strong_count() > 0);
        let Some(through) = self
            .readers
            .iter()
            .filter_map(Weak::upgrade)
            .map(|reader| reader.load(Ordering::Acquire))
            .filter(|seq| *seq != UNREAD)
            .min()
        else {
            return;
        };
        let released = self.released.take_if(|_| through >= self.floor).is_some();
        let held = self.prefix.len() + self.tail.len();
        self.prefix.retain(|(seq, _)| *seq > through);
        self.tail.retain(|(seq, _)| *seq > through);
        if !released && self.prefix.len() + self.tail.len() == held {
            return;
        }
        self.trimmed = Some(self.trimmed.map_or(through, |trimmed| trimmed.max(through)));
        let mut named = HashSet::new();
        for (_, fact) in &self.tail {
            self.named(fact, &mut named);
        }
        self.blobs.retain(|digest, _| named.contains(digest));
    }

    fn named(&self, fact: &StoredFact, named: &mut HashSet<Digest>) {
        if let Fact::Marker(Marker::Blob { digest, .. }) = fact {
            named.insert(*digest);
        }
        let visited: Result<Fact<(), ()>, std::convert::Infallible> = fact.try_map(
            |value| {
                if let Value::Blob(blob) = value
                    && let Some(digest) = self.digests.get(blob.index() as usize)
                {
                    named.insert(digest);
                }
                Ok(())
            },
            |_| Ok(()),
        );
        if let Err(never) = visited {
            match never {}
        }
    }
}

fn inlined(fact: OwnedFact<Box<RawValue>>) -> StoredFact {
    match fact {
        Fact::Base(base) => Fact::Base(Base {
            state: base.state,
            revision: base.revision,
            checkpoint: Value::Inline(base.checkpoint),
        }),
        Fact::Input(input) => Fact::Input(Input {
            turn: input.turn,
            kind: input.kind,
            value: Value::Inline(input.value),
            metadata: Value::Inline(input.metadata),
            hand: input.hand,
            first: input.first,
            session_id: None,
            item_id: None,
        }),
        Fact::ModelOut(out) => Fact::ModelOut(ModelOut {
            turn: out.turn,
            response: Value::Inline(out.response),
            content: out.content,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }),
        Fact::Intent(intent) => Fact::Intent(Intent {
            turn: intent.turn,
            call_id: intent.call_id,
            tool: intent.tool,
            target: match intent.target {
                IntentTarget::ToolUse(block) => IntentTarget::ToolUse(block),
                IntentTarget::Nested { parent, input } => IntentTarget::Nested {
                    parent,
                    input: Value::Inline(input),
                },
            },
            cell: intent.cell,
        }),
        Fact::EffectResult(result) => Fact::EffectResult(EffectResult {
            call_id: result.call_id,
            output: Value::Inline(result.output),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        }),
        Fact::Decision(decision) => Fact::Decision(decision),
        Fact::Marker(marker) => Fact::Marker(marker),
    }
}

const fn names_turn(fact: &StoredFact) -> bool {
    matches!(fact, Fact::Input(_) | Fact::Marker(Marker::Status { .. }))
}

fn first_gate(live: &LiveContext) -> u64 {
    live.gates().get(0).map_or(0, |gate| gate.seq)
}

fn last_entry(live: &LiveContext, entries: usize) -> Option<(u64, u64)> {
    let last = entries.checked_sub(1)?;
    live.get(last, &mut Cursor::default())
        .map(|entry| (entry.at.seq, entry.at.entry))
}

/// Whether a turn index still covers the first of a live context's entries: the same window, the
/// same first gate (a compaction starts a new one) and the same last covered entry.
fn covers(
    turns: &SnapshotTurns,
    live: Result<&LiveContext, GatesError>,
    entries: usize,
    window: Option<u64>,
) -> bool {
    let Ok(live) = live else {
        return false;
    };
    let Ok(covered) = usize::try_from(turns.entries) else {
        return false;
    };
    turns.window == window
        && covered <= entries
        && first_gate(live) == turns.first
        && last_entry(live, covered) == turns.last
}

#[derive(Serialize, Deserialize)]
pub(crate) struct StoredContextNotice {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) turn: String,
    pub(crate) role: String,
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after_model_call_index: Option<u64>,
}

const fn kept(fact: &StoredFact) -> bool {
    match fact {
        Fact::Input(_) | Fact::ModelOut(_) | Fact::Intent(_) | Fact::EffectResult(_) => true,
        Fact::Decision(decision) => !matches!(decision, Decision::Host { .. }),
        Fact::Marker(Marker::Status { status, .. }) => {
            matches!(status, TurnStatus::Finished { .. })
        }
        Fact::Marker(Marker::Blob { .. } | Marker::ContextNotice { .. }) => true,
        Fact::Base(_) | Fact::Marker(_) => false,
    }
}

fn external(tools: &dyn Tools, tool: &str) -> bool {
    tools.effect(tool) == EffectClass::External
}

fn eager<V>(tools: &dyn Tools, intent: &Intent<V>) -> bool {
    let cell = intent.cell
        || (crate::sim::mutated(crate::sim::Mutation::ExecNamedCell) && intent.tool == "exec");
    !cell && external(tools, &intent.tool)
}

fn gates(fact: &StoredFact, at_risk: bool, tools: &dyn Tools) -> bool {
    match fact {
        Fact::Intent(intent) => eager(tools, intent),
        Fact::Marker(Marker::Status { status, .. }) => {
            matches!(status, TurnStatus::Finished { .. })
                && !crate::sim::mutated(crate::sim::Mutation::ReplyBeforeGate)
        }
        Fact::ModelOut(_) => at_risk,
        _ => false,
    }
}

fn manifest_id(manifest: &Manifest) -> Hash {
    hash(&manifest.version().to_le_bytes())
}

const fn closing(outcome: &FactOutcome) -> Outcome {
    match outcome {
        FactOutcome::Completed => Outcome::Completed,
        FactOutcome::Failed => Outcome::Failed,
        FactOutcome::Cancelled => Outcome::Cancelled,
    }
}

fn clone_blobs(blobs: &BTreeMap<Digest, Arc<RawValue>>) -> BTreeMap<Digest, Box<RawValue>> {
    let mut out = BTreeMap::new();
    for (digest, json) in blobs {
        out.insert(*digest, (**json).to_owned());
    }
    out
}

fn take_blobs(blobs: BTreeMap<Digest, Arc<RawValue>>) -> BTreeMap<Digest, Box<RawValue>> {
    let mut out = BTreeMap::new();
    for (digest, json) in blobs {
        out.insert(digest, (*json).to_owned());
    }
    out
}

fn clone_named_blobs(
    blobs: &BTreeMap<Digest, Arc<RawValue>>,
    named: &HashSet<Digest>,
) -> BTreeMap<Digest, Box<RawValue>> {
    let mut out = BTreeMap::new();
    for (digest, json) in blobs {
        if named.contains(digest) {
            out.insert(*digest, (**json).to_owned());
        }
    }
    out
}

impl GateSession {
    pub(crate) async fn facts(
        &mut self,
        appended: Vec<Appended>,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        for appended in appended {
            let mut blobs: BTreeMap<Digest, Arc<RawValue>> = BTreeMap::new();
            for (digest, json) in appended.blobs {
                blobs.insert(digest, json);
            }
            for (seq, fact) in (appended.first..).zip(appended.facts) {
                if let Fact::Marker(Marker::Blob { digest, .. }) = &fact {
                    self.facts.blobs.push(*digest);
                    continue;
                }
                if !kept(&fact) {
                    continue;
                }
                match fact {
                    Fact::ModelOut(out) => {
                        let response = self.resolve_ref(&out.response, &blobs)?;
                        if let Some(decision) = self.facts.compacting.take()
                            && !crate::sim::mutated(crate::sim::Mutation::CompactionIgnored)
                        {
                            self.compacted(&decision, response, extract).await?;
                            self.facts.compacted = Some(seq);
                            continue;
                        }
                        let extracted = extract.blocks(response).map_err(GatesError::Facts)?;
                        let call = self.facts.calls;
                        self.facts.output(
                            call,
                            &extracted.blocks,
                            extract,
                            tools,
                            self.workspace.is_some(),
                        );
                        self.output(
                            call,
                            extracted.blocks,
                            extracted.cost,
                            extracted.retrievable,
                        )
                        .await?;
                    }
                    Fact::EffectResult(result) => {
                        let Some(&(call, block)) = self.facts.uses.get(&result.call_id) else {
                            continue;
                        };
                        if self.facts.resulted.contains(&(call, block)) {
                            continue;
                        }
                        let output = self.resolve_ref(&result.output, &blobs)?;
                        match self.view(call, block, output, extract, tools) {
                            Some((status, view)) => self.reproduced(call, block, status, view)?,
                            None => {
                                let (status, bytes) =
                                    extract.result_bytes(output).map_err(GatesError::Facts)?;
                                self.result(call, block, status, &bytes)?;
                            }
                        }
                        self.facts.resulted.insert((call, block));
                        keys.remove_if(&result.call_id, |_| true);
                    }
                    other => {
                        let owned = self.into_owned(other, &blobs)?;
                        self.fact(seq, owned, extract, tools, keys).await?;
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_ref<'a>(
        &self,
        value: &'a Value,
        blobs: &'a BTreeMap<Digest, Arc<RawValue>>,
    ) -> Result<&'a RawValue, GatesError> {
        match value {
            Value::Inline(json) => Ok(json),
            Value::Blob(blob) => self
                .facts
                .blobs
                .get(blob.index() as usize)
                .and_then(|digest| blobs.get(&digest))
                .map(|raw| &**raw)
                .ok_or_else(|| {
                    GatesError::Facts(format!(
                        "fact names blob {} without its value",
                        blob.index()
                    ))
                }),
        }
    }

    fn into_owned(
        &self,
        fact: StoredFact,
        blobs: &BTreeMap<Digest, Arc<RawValue>>,
    ) -> Result<OwnedFact<Box<RawValue>>, GatesError> {
        let known = &self.facts.blobs;
        let resolve = |value: Value| match value {
            Value::Inline(json) => Ok(json),
            Value::Blob(blob) => known
                .get(blob.index() as usize)
                .and_then(|digest| blobs.get(&digest))
                .map(|raw| (**raw).to_owned())
                .ok_or_else(|| {
                    GatesError::Facts(format!(
                        "fact names blob {} without its value",
                        blob.index()
                    ))
                }),
        };
        Ok(match fact {
            Fact::Base(base) => Fact::Base(nanocode_durability_core::Base {
                state: base.state,
                revision: base.revision,
                checkpoint: resolve(base.checkpoint)?,
            }),
            Fact::Input(input) => Fact::Input(nanocode_durability_core::Input {
                turn: input.turn,
                kind: input.kind,
                value: resolve(input.value)?,
                metadata: resolve(input.metadata)?,
                hand: input.hand,
                first: input.first,
                session_id: input.session_id,
                item_id: input.item_id,
            }),
            Fact::ModelOut(out) => Fact::ModelOut(nanocode_durability_core::ModelOut {
                turn: out.turn,
                response: resolve(out.response)?,
                content: out.content,
                duration_ns: None,
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            }),
            Fact::Intent(intent) => Fact::Intent(nanocode_durability_core::Intent {
                turn: intent.turn,
                call_id: intent.call_id,
                tool: intent.tool,
                target: match intent.target {
                    IntentTarget::ToolUse(block) => IntentTarget::ToolUse(block),
                    IntentTarget::Nested { parent, input } => IntentTarget::Nested {
                        parent,
                        input: resolve(input)?,
                    },
                },
                cell: intent.cell,
            }),
            Fact::EffectResult(result) => {
                Fact::EffectResult(nanocode_durability_core::EffectResult {
                    call_id: result.call_id,
                    output: resolve(result.output)?,
                    duration_ns: None,
                    status: None,
                    tool: None,
                    structured_result: None,
                })
            }
            Fact::Decision(decision) => Fact::Decision(decision),
            Fact::Marker(marker) => Fact::Marker(marker),
        })
    }

    async fn fact(
        &mut self,
        seq: u64,
        fact: OwnedFact<Box<RawValue>>,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        match fact {
            Fact::Input(input) => {
                if matches!(input.kind, InputKind::Harness) {
                    if let Some(id) = extract.settled_call(&input.value)
                        && let Some(at) = self.facts.uses.get(&id).copied()
                    {
                        self.facts.resulted.insert(at);
                        keys.remove_if(&id, |_| true);
                    }
                    if extract.clears_round(&input.value) {
                        self.facts.clear_latest_round();
                    }
                }
                let framed = framed(&input, self.facts.unkeyed);
                if !framed.keyed {
                    self.facts.unkeyed += 1;
                }
                if self.input(framed.class, framed.id, &framed.bytes)?
                    == nanocode_gatelog::Accepted::New
                {
                    self.facts.turn.clone_from(&input.turn);
                }
            }
            Fact::ModelOut(out) => {
                if let Some(decision) = self.facts.compacting.take()
                    && !crate::sim::mutated(crate::sim::Mutation::CompactionIgnored)
                {
                    self.compacted(&decision, &out.response, extract).await?;
                    self.facts.compacted = Some(seq);
                    return Ok(());
                }
                let extracted = extract.blocks(&out.response).map_err(GatesError::Facts)?;
                let call = self.facts.calls;
                self.facts.output(
                    call,
                    &extracted.blocks,
                    extract,
                    tools,
                    self.workspace.is_some(),
                );
                self.output(
                    call,
                    extracted.blocks,
                    extracted.cost,
                    extracted.retrievable,
                )
                .await?;
            }
            Fact::Intent(intent) if eager(tools, &intent) => {
                let id = match &intent.target {
                    IntentTarget::ToolUse(_) => intent.call_id.as_str(),
                    IntentTarget::Nested { parent, .. } => parent.as_str(),
                };
                self.gate_call(id, keys).await?;
            }
            Fact::EffectResult(result) => {
                let Some(&(call, block)) = self.facts.uses.get(&result.call_id) else {
                    return Ok(());
                };
                if self.facts.resulted.contains(&(call, block)) {
                    return Ok(());
                }
                match self.view(call, block, &result.output, extract, tools) {
                    Some((status, view)) => self.reproduced(call, block, status, view)?,
                    None => {
                        let (status, bytes) = extract
                            .result_bytes(&result.output)
                            .map_err(GatesError::Facts)?;
                        self.result(call, block, status, &bytes)?;
                    }
                }
                self.facts.resulted.insert((call, block));
                keys.remove_if(&result.call_id, |_| true);
            }
            Fact::Decision(decision) => match decision {
                Decision::Time { unix_millis } => {
                    self.value(ValueKind::Time, unix_millis.to_le_bytes().to_vec())?;
                }
                Decision::Id { id } => self.value(ValueKind::Id, id.into_bytes())?,
                Decision::Route { model } => {
                    self.facts.route = Some(model.clone().into_bytes());
                    self.value(ValueKind::Route, model.into_bytes())?;
                }
                Decision::Host { .. } => {}
                Decision::Backend(body) => match extract.decided(&body) {
                    Decided::Compaction => self.facts.compacting = Some(body),
                    Decided::Template => {
                        let digest = hash(body.get().as_bytes());
                        self.facts.template = Some(digest);
                        self.facts.route = None;
                        self.template(digest, body.get().as_bytes()).await?;
                    }
                    Decided::Turn => {
                        if let Some(id) = extract.settled_call(&body)
                            && let Some(at) = self.facts.uses.get(&id).copied()
                        {
                            self.facts.resulted.insert(at);
                            keys.remove_if(&id, |_| true);
                        }
                        if extract.clears_round(&body) {
                            self.facts.clear_latest_round();
                        }
                        let digest = hash(body.get().as_bytes());
                        self.decision(digest, body.get().as_bytes()).await?;
                    }
                },
            },
            Fact::Marker(Marker::Status {
                turn,
                status:
                    TurnStatus::Finished {
                        outcome, cost_usd, ..
                    },
            }) => {
                if self.facts.turn.is_empty() && self.facts.replied == turn {
                    return Ok(());
                }
                if *self.writer()?.turn() == nanocode_gatelog::Turn::Open
                    && !crate::sim::mutated(crate::sim::Mutation::ReplyWhenOpen)
                {
                    self.facts.replied = turn;
                    match self.facts.compacted {
                        Some(through) => self.log.compacted(through),
                        None => self.log.trim(),
                    }
                    self.facts.closed();
                    keys.update(nanocode_sync::Map::clear);
                    return Ok(());
                }
                if let Some(cost) = cost_usd {
                    self.value(ValueKind::TurnCost, cost.to_le_bytes().to_vec())?;
                }
                self.reply(closing(&outcome)).await?;
                self.published()?;
                self.facts.replied = turn;
                match self.facts.compacted {
                    Some(through) => self.log.compacted(through),
                    None => self.log.trim(),
                }
                self.facts.closed();
                keys.update(nanocode_sync::Map::clear);
            }
            Fact::Marker(Marker::ContextNotice {
                turn,
                role,
                text,
                after_model_call_index,
            }) => {
                let bytes = serde_json::to_vec(&StoredContextNotice {
                    turn,
                    role,
                    text,
                    after_model_call_index,
                })
                .map_err(|error| GatesError::Facts(error.to_string()))?;
                self.value(ValueKind::ContextNotice, bytes)?;
            }
            Fact::Intent(_) | Fact::Base(_) | Fact::Marker(_) => {}
        }
        Ok(())
    }

    pub(crate) async fn pinned(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
        running: &HashSet<String>,
    ) -> Result<Option<Committed>, GatesError> {
        let buffered: Vec<&StoredFact> = self
            .log
            .buffered
            .iter()
            .flat_map(|appended| &appended.facts)
            .collect();
        let round = !self.facts.resulted.is_empty()
            || buffered
                .iter()
                .any(|fact| matches!(fact, Fact::EffectResult(_)));
        let woken = self.facts.turn.is_empty()
            && buffered
                .iter()
                .find_map(|fact| match fact {
                    Fact::Input(input)
                        if input.kind == InputKind::Prompt
                            && input.turn.starts_with(COMPLETION_REQUEST_PREFIX) =>
                    {
                        Some(input.turn.as_str())
                    }
                    _ => None,
                })
                .is_some_and(|wake| {
                    running.iter().all(|turn| turn == wake)
                        && buffered
                            .iter()
                            .all(|fact| !matches!(fact, Fact::Input(input) if input.turn != wake))
                });
        if !buffered.is_empty() && (round || woken) {
            self.drain(extract, tools, keys).await?;
            let committed = self.ack().await?;
            assert!(
                self.log.buffered.is_empty(),
                "a pinned model boundary leaves no fact buffered"
            );
            return Ok(committed);
        }
        // When the internal buffer is empty (drain already ran) but the
        // writer still holds pending gate entries, ack them so a crash
        // cannot lose the model responses and tool intents already written.
        self.ack().await
    }

    #[inline(never)]
    pub(crate) fn drain<'a>(
        &'a mut self,
        extract: &'a dyn Extract,
        tools: &'a dyn Tools,
        keys: &'a AtomMap<String, Key>,
    ) -> crate::GateFuture<'a, Result<(), GatesError>> {
        Box::pin(self.drain_inner(extract, tools, keys))
    }

    async fn drain_inner(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        let buffered = std::mem::take(&mut self.log.buffered);
        self.facts(buffered, extract, tools, keys).await
    }

    #[inline(never)]
    fn reopened<'a>(
        &'a mut self,
        extract: &'a dyn Extract,
        tools: &'a dyn Tools,
        keys: &'a AtomMap<String, Key>,
    ) -> crate::GateFuture<'a, Result<(), GatesError>> {
        Box::pin(self.reopened_inner(extract, tools, keys))
    }

    async fn reopened_inner(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        self.drain(extract, tools, keys).await?;
        let base = self.log.last;
        let (rebuilt, waypoints) = self.rebuild(base, extract, tools, keys).await?;
        self.prefetched_done();
        self.log.last = base + rebuilt.len() as u64;
        self.log.prefix = (base + 1..).zip(rebuilt.into_iter().map(inlined)).collect();
        self.log.floor = self.log.last;
        self.log.tail.clear();
        self.log.digests.clear();
        self.log.blobs.clear();
        let entries = {
            let writer = self.writer()?;
            writer.pending().is_empty().then(|| writer.live().len())
        };
        self.log.retained = Retained::Held { entries };
        self.log.trimmed = None;
        self.log.released = None;
        self.log.waypoints = waypoints;
        Ok(())
    }

    async fn restored(
        &mut self,
        family: &str,
        format: u32,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<(), GatesError> {
        if !self.store().reads_snapshots() {
            return Ok(());
        }
        let (kept, verified, (covers, opened)) = match self.held.take() {
            Some(kept) => (
                kept,
                std::mem::replace(&mut self.held_verified, false),
                std::mem::take(&mut self.held_entries),
            ),
            None => {
                self.held_verified = false;
                let current_last = self.writer()?.live().head().last;
                if self.take_snapshot_absent_at(current_last)
                    && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnvalidated)
                {
                    return Ok(());
                }
                let Some(assembled) =
                    crate::kept::read_snapshot(&**self.store(), self.session()).await?
                else {
                    return Ok(());
                };
                let Some(kept) = Kept::decode(
                    self.session().key(),
                    &assembled.body,
                    assembled.verified,
                    &assembled.pages,
                ) else {
                    return Ok(());
                };
                (kept, false, (0, 0))
            }
        };
        if kept.fold.family != family || kept.fold.format != format {
            return Ok(());
        }
        let writer = self.writer()?;
        let head = writer.live().head();
        let entries = writer.live().len();
        if !writer.pending().is_empty() || !self.unresolved()?.is_empty() {
            return Ok(());
        }
        let behind = verified
            && covers < opened
            && opened == entries
            && kept.last < head.last
            && head.root == kept.root;
        if !behind
            && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnvalidated)
            && !(verified && head.last == kept.last && head.root == kept.root)
        {
            let tip = self.store().tip(self.session()).await?;
            let current = tip.is_some_and(|tip| {
                tip.head.last == kept.last
                    && tip.head.root == kept.root
                    && tip.check == kept.check
                    && head.last == kept.last
                    && head.root == kept.root
            });
            if !current {
                return Ok(());
            }
        }
        let Kept {
            template,
            route,
            fold,
            turns,
            ..
        } = kept;
        let base = fold.seq;
        let covers = if behind { covers } else { entries };
        let state = FactState {
            template,
            route,
            ..FactState::default()
        };
        let (walked, state) = self
            .walked_from(base, covers, state, entries, extract, tools)
            .await?;
        self.turns = turns;
        let digests = DigestLog::from_values(&fold.values);
        self.facts = FactState {
            blobs: digests.clone(),
            ..state
        };
        self.log = FactSeq {
            last: base + walked.len() as u64,
            floor: base,
            retained: Retained::Kept { entries: covers },
            digests,
            kept: Some(fold),
            tail: (base + 1..).zip(walked.into_iter().map(inlined)).collect(),
            ..FactSeq::default()
        };
        self.prefetched_done();
        Ok(())
    }

    pub(crate) async fn kept(
        &mut self,
        snapshot: Snapshot,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<bool, GatesError> {
        if !self.store().keeps_snapshots() || matches!(self.log.retained, Retained::Unread) {
            return Ok(false);
        }
        self.drain(extract, tools, keys).await?;
        let writer = self.writer()?;
        let head = writer.live().head();
        let settled = writer.pending().is_empty()
            && self.unresolved()?.is_empty()
            && self.facts.between_turns()
            && self.log.last == snapshot.seq
            && self.facts.blobs.equals_values(&snapshot.values);
        if !settled {
            return Ok(false);
        }
        let (head_last, head_root) = (head.last, head.root);
        let due = self.take_due();
        if !due && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnpriced) {
            let writer = self.writer()?;
            let live = writer.live();
            let stored = live.stored();
            if Kept::written_lower_bound(&snapshot, live, &self.chunks) >= stored {
                return Ok(false);
            }
        }
        let turns = Some(self.sealed_turns(extract).await?);
        let Some(check) = self.head_check(head_last, head_root).await? else {
            return Ok(false);
        };
        let writer = self.writer()?;
        let live = writer.live();
        let stored = live.stored();
        let sealed = Kept {
            last: head_last,
            root: head_root,
            check,
            template: self.facts.template,
            route: self.facts.route.clone(),
            fold: snapshot,
            turns: turns.clone(),
        }
        .encode(
            self.session().key(),
            self.policy().codec,
            live,
            &self.chunks,
        )
        .map_err(GatesError::Facts)?;
        if !due
            && sealed.written() >= stored
            && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnpriced)
        {
            return Ok(false);
        }
        if !self.put_sealed(sealed).await? {
            return Ok(false);
        }
        self.kept_at(head_last);
        if turns.is_some() {
            self.turns = turns;
        }
        Ok(true)
    }

    const fn turn_window(&self) -> Option<u64> {
        match self.policy().seen {
            Window::Turns(turns) => Some(turns),
        }
    }

    /// The turn index through every live entry, for a fold snapshot to carry: the one this
    /// session restored or last sealed, walked on over the entries after it, or a walk of them all
    /// when the live context no longer starts where it did (a compaction).
    async fn sealed_turns(&self, extract: &dyn Extract) -> Result<SnapshotTurns, GatesError> {
        let window = self.turn_window();
        let entries = self.writer()?.live().len();
        let base = self
            .turns
            .as_ref()
            .filter(|turns| {
                covers(
                    turns,
                    self.writer().map(|writer| writer.live()),
                    entries,
                    window,
                )
            })
            .cloned();
        let (from, mut cursor, mut index) = base.map_or_else(
            || (0, TurnCursor::default(), TurnIndex::default()),
            |turns| {
                let from = if crate::sim::mutated(crate::sim::Mutation::TurnIndexStale) {
                    entries
                } else {
                    turns.entries as usize
                };
                (from, turns.cursor, turns.index)
            },
        );
        self.turn_facts_between(&mut cursor, from, entries, extract, &mut |fact| {
            index.apply(&inlined(fact), window);
        })
        .await?;
        let live = self.writer()?.live();
        Ok(SnapshotTurns {
            window,
            first: first_gate(live),
            entries: entries as u64,
            last: last_entry(live, entries),
            cursor,
            index,
        })
    }

    /// The turn index a fold snapshot carried, walked on over the live entries after it and the
    /// facts past them, when it still covers this live context: what folding every turn fact
    /// visited would give, without decoding the inputs it already covers.
    async fn indexed_turns(
        &self,
        extract: &dyn Extract,
    ) -> Result<Option<(TurnIndex, u64)>, GatesError> {
        let window = self.turn_window();
        let writer = self.writer()?;
        if self.log.trimmed.is_some() {
            return Ok(None);
        }
        let (entries, tail, last, turns) = if matches!(self.log.retained, Retained::Unread)
            && let Some(held) = self.held.as_ref()
            && self.held_entries == (writer.live().len(), writer.live().len())
            && writer.pending().is_empty()
            && self.log.tail.is_empty()
        {
            (
                writer.live().len(),
                false,
                held.fold.seq,
                held.turns.as_ref(),
            )
        } else if let Retained::Kept { entries } = self.log.retained {
            (entries, true, self.log.last, self.turns.as_ref())
        } else {
            return Ok(None);
        };
        let Some(turns) = turns
            .filter(|turns| covers(turns, Ok(writer.live()), entries, window))
            .cloned()
        else {
            return Ok(None);
        };
        let SnapshotTurns {
            entries: from,
            mut cursor,
            mut index,
            ..
        } = turns;
        let from = if crate::sim::mutated(crate::sim::Mutation::TurnIndexStale) {
            entries
        } else {
            from as usize
        };
        self.turn_facts_between(&mut cursor, from, entries, extract, &mut |fact| {
            index.apply(&inlined(fact), window);
        })
        .await?;
        if tail {
            for (_, fact) in &self.log.tail {
                index.apply(fact, window);
            }
        }
        Ok(Some((index, last)))
    }

    pub(crate) async fn turn_indexed(
        &mut self,
        _reader: &Frontier,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(TurnIndex, u64), GatesError> {
        let window = self.turn_window();
        let fold = move |index: &mut TurnIndex, fact: &StoredFact| index.apply(fact, window);
        let Some((index, last)) = self.indexed_turns(extract).await? else {
            return self
                .turns_folded(TurnIndex::default(), extract, tools, keys, fold)
                .await;
        };
        crate::sim::turn_index_used();
        if crate::sim::turn_index_verified() {
            let (folded, _) = self
                .turns_folded(TurnIndex::default(), extract, tools, keys, fold)
                .await?;
            if folded.digest() != index.digest() {
                return Err(GatesError::Facts(format!(
                    "gates_turn_index_stale: the turn index a fold snapshot carried reads {} where folding every turn fact gives {}",
                    index.digest(),
                    folded.digest()
                )));
            }
        }
        Ok((index, last))
    }

    pub(crate) async fn replayed(
        &mut self,
        reader: &Frontier,
        wanted: Option<(&str, u32)>,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(Replay, u64), GatesError> {
        if let Some((family, format)) = wanted {
            if matches!(self.log.retained, Retained::Unread) {
                self.restored(family, format, extract, tools).await?;
            }
            if matches!(self.log.retained, Retained::Kept { .. })
                && self.log.trimmed.is_none()
                && let Some(snapshot) = self.log.kept.take()
            {
                let replay = Replay {
                    snapshot: Some(snapshot),
                    facts: self.log.tail.clone(),
                    blobs: clone_blobs(&self.log.blobs),
                };
                self.log.read_by(reader);
                reader.store(self.log.last, Ordering::Release);
                return Ok((replay, self.log.last));
            }
        }
        if !matches!(self.log.retained, Retained::Held { .. }) || self.log.trimmed.is_some() {
            self.reopened(extract, tools, keys).await?;
        }
        self.log.read_by(reader);
        reader.store(self.log.last, Ordering::Release);
        let (facts, blobs) = if let Some(released) = self.log.released {
            let mut facts: Vec<(u64, StoredFact)> = (released.base + 1..)
                .zip(
                    self.rebuild_prefix(released.base, released.entries, extract, tools)
                        .await?
                        .into_iter()
                        .map(inlined),
                )
                .collect();
            facts.extend(self.log.tail.iter().cloned());
            let blobs = clone_blobs(&self.log.blobs);
            (facts, blobs)
        } else {
            let settled = (self.log.blobs.is_empty() || self.log.all_caught_up(self.log.last))
                && self.log.tail.is_empty()
                && self.log.buffered.is_empty()
                && self.facts.between_turns()
                && self.writer().is_ok_and(|w| w.pending().is_empty())
                && self.unresolved().is_ok_and(|u| u.is_empty())
                && !self.log.prefix.is_empty();
            if settled {
                let base = self.log.prefix[0].0 - 1;
                let entries = self.writer()?.live().len();
                let facts = std::mem::take(&mut self.log.prefix);
                let blobs = take_blobs(std::mem::take(&mut self.log.blobs));
                self.log.released = Some(Released { base, entries });
                (facts, blobs)
            } else {
                let facts = self
                    .log
                    .prefix
                    .iter()
                    .chain(&self.log.tail)
                    .cloned()
                    .collect();
                let blobs = clone_blobs(&self.log.blobs);
                (facts, blobs)
            }
        };
        let replay = Replay {
            snapshot: None,
            facts,
            blobs,
        };
        Ok((replay, self.log.last))
    }

    pub(crate) async fn visited<R>(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
        visit: impl FnOnce(&mut dyn Iterator<Item = &StoredFact>) -> R,
    ) -> Result<(R, u64), GatesError> {
        if !matches!(self.log.retained, Retained::Held { .. }) || self.log.trimmed.is_some() {
            self.reopened(extract, tools, keys).await?;
        }
        if let Some(released) = self.log.released {
            let rebuilt: Vec<StoredFact> = self
                .rebuild_prefix(released.base, released.entries, extract, tools)
                .await?
                .into_iter()
                .map(inlined)
                .collect();
            let visited = visit(
                &mut rebuilt
                    .iter()
                    .chain(self.log.tail.iter().map(|(_, fact)| fact)),
            );
            return Ok((visited, self.log.last));
        }
        let visited = visit(
            &mut self
                .log
                .prefix
                .iter()
                .chain(&self.log.tail)
                .map(|(_, fact)| fact),
        );
        Ok((visited, self.log.last))
    }

    /// Folds every fact that names a turn into state, one at a time and in log order: a walk of
    /// the live context hands each decoded input to fold and drops it, so a session with many
    /// turns never holds them all.
    pub(crate) async fn turns_folded<S: Send>(
        &mut self,
        mut state: S,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
        mut fold: impl FnMut(&mut S, &StoredFact) + Send,
    ) -> Result<(S, u64), GatesError> {
        let mut each = |state: &mut S, fact: &StoredFact| {
            if names_turn(fact) {
                fold(state, fact);
            }
        };
        if matches!(self.log.retained, Retained::Unread)
            && self.log.trimmed.is_none()
            && self.writer()?.pending().is_empty()
            && self.log.tail.is_empty()
        {
            let entries = self.writer()?.live().len();
            let held_matches = self.held.is_some()
                && self.held_entries.0 == self.held_entries.1
                && self.held_entries.1 == entries;
            if held_matches || !crate::sim::mutated(crate::sim::Mutation::ReplyWhenOpen) {
                self.turn_facts(entries, extract, &mut |fact| {
                    each(&mut state, &inlined(fact));
                })
                .await?;
                let last = if held_matches {
                    self.held
                        .as_ref()
                        .map_or(self.log.last, |kept| kept.fold.seq)
                } else {
                    self.log.last
                };
                return Ok((state, last));
            }
        }
        let turn_entries = if self.log.trimmed.is_none() {
            match self.log.retained {
                Retained::Kept { entries } => Some(entries),
                Retained::Held { entries } => self
                    .log
                    .released
                    .map(|released| released.entries)
                    .or_else(|| {
                        (!crate::sim::mutated(crate::sim::Mutation::ReplyWhenOpen))
                            .then_some(entries)
                            .flatten()
                    }),
                _ => None,
            }
        } else {
            None
        };
        if let Some(entries) = turn_entries {
            self.turn_facts(entries, extract, &mut |fact| {
                each(&mut state, &inlined(fact));
            })
            .await?;
            for (_, fact) in &self.log.tail {
                each(&mut state, fact);
            }
            return Ok((state, self.log.last));
        }
        if !matches!(self.log.retained, Retained::Held { .. }) || self.log.trimmed.is_some() {
            self.reopened(extract, tools, keys).await?;
        }
        let held_entries = match self.log.retained {
            Retained::Held { entries }
                if !crate::sim::mutated(crate::sim::Mutation::ReplyWhenOpen) =>
            {
                self.log
                    .released
                    .map(|released| released.entries)
                    .or(entries)
            }
            _ => None,
        };
        if let Some(entries) = held_entries {
            self.turn_facts(entries, extract, &mut |fact| {
                each(&mut state, &inlined(fact));
            })
            .await?;
        } else if let Some(released) = self.log.released {
            for fact in self
                .rebuild_prefix(released.base, released.entries, extract, tools)
                .await?
            {
                each(&mut state, &inlined(fact));
            }
        } else {
            for (_, fact) in &self.log.prefix {
                each(&mut state, fact);
            }
        }
        for (_, fact) in &self.log.tail {
            each(&mut state, fact);
        }
        Ok((state, self.log.last))
    }

    pub(crate) async fn visited_sequenced<R>(
        &mut self,
        _reader: &Frontier,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
        visit: impl FnOnce(&mut dyn Iterator<Item = (u64, &StoredFact)>) -> R,
    ) -> Result<(R, u64), GatesError> {
        if !matches!(self.log.retained, Retained::Held { .. }) || self.log.trimmed.is_some() {
            self.reopened(extract, tools, keys).await?;
        }
        if let Some(released) = self.log.released {
            let rebuilt: Vec<(u64, StoredFact)> = (released.base + 1..)
                .zip(
                    self.rebuild_prefix(released.base, released.entries, extract, tools)
                        .await?
                        .into_iter()
                        .map(inlined),
                )
                .collect();
            let visited = visit(
                &mut rebuilt
                    .iter()
                    .chain(&self.log.tail)
                    .map(|(seq, fact)| (*seq, fact)),
            );
            return Ok((visited, self.log.last));
        }
        let visited = visit(
            &mut self
                .log
                .prefix
                .iter()
                .chain(&self.log.tail)
                .map(|(seq, fact)| (*seq, fact)),
        );
        Ok((visited, self.log.last))
    }

    pub(crate) async fn visited_from(
        &mut self,
        through: u64,
        turn: Option<&str>,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
        visit: &mut Visit<'_>,
    ) -> Result<u64, GatesError> {
        if !matches!(self.log.retained, Retained::Held { .. }) || self.log.trimmed.is_some() {
            self.reopened(extract, tools, keys).await?;
        }
        let walked = if let Some(released) = self.log.released {
            crate::sim::walked_released();
            self.walked_released(released, through, turn, extract, tools, visit)
                .await?
        } else {
            let start = self
                .log
                .waypoints
                .from(through, turn, usize::MAX)
                .map_or(0, |waypoint| waypoint.seq);
            let from = self.log.prefix.partition_point(|(seq, _)| *seq <= start);
            visited(self.log.prefix.get(from..).unwrap_or_default(), visit)
        };
        if walked.is_continue() {
            let _ = visited(&self.log.tail, visit);
        }
        Ok(self.log.last)
    }

    async fn walked_released(
        &mut self,
        released: Released,
        through: u64,
        turn: Option<&str>,
        extract: &dyn Extract,
        tools: &dyn Tools,
        visit: &mut Visit<'_>,
    ) -> Result<ControlFlow<()>, GatesError> {
        let (mut walk, start) = match self.log.waypoints.from(through, turn, released.entries) {
            Some(waypoint) => (Walk::resumed(released.base, waypoint), waypoint.entries),
            None => (Walk::new(released.base), 0),
        };
        assert!(
            start <= released.entries,
            "a released walk starts within the released entries"
        );
        let mut made = Vec::new();
        for index in start..released.entries {
            self.walked(&mut walk, index, false, extract, tools, None, &mut made)
                .await?;
            if drained(&mut made, &walk, visit).is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        walk.summarize(&mut made);
        Ok(drained(&mut made, &walk, visit))
    }

    pub(crate) async fn appended(
        &mut self,
        reader: &Frontier,
        after: Option<u64>,
        write: Append,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(u64, u64), GatesError> {
        if matches!(self.log.retained, Retained::Unread) {
            self.reopened(extract, tools, keys).await?;
        }
        let after = after.unwrap_or(self.log.last);
        let floor = self
            .log
            .trimmed
            .map_or(self.log.floor, |trimmed| trimmed.max(self.log.floor));
        if after < floor || after > self.log.last {
            return Err(GatesError::Store(StoreError::NotCommitted(format!(
                "a fold at fact {after} appends to a gate log holding facts {floor} through {}; replay it",
                self.log.last
            ))));
        }
        self.log.read_by(reader);
        reader.store(after, Ordering::Release);
        let unseen: Vec<(u64, StoredFact)> = self
            .log
            .tail
            .iter()
            .filter(|(seq, _)| *seq > after)
            .cloned()
            .collect();
        let mut named = HashSet::new();
        for (_, fact) in &unseen {
            self.log.named(fact, &mut named);
        }
        let blobs = clone_named_blobs(&self.log.blobs, &named);
        let first = self.log.last + 1;
        let mut sink = Collect {
            next: first,
            facts: Vec::new(),
            blobs: Vec::new(),
        };
        let seq = write(
            Replay {
                snapshot: None,
                facts: unseen,
                blobs,
            },
            &mut sink,
        )
        .map_err(StoreError::from)?;
        let Collect { next, facts, blobs } = sink;
        self.log.tail.extend((first..).zip(facts.iter().cloned()));
        for (seq, fact) in (first..).zip(&facts) {
            self.log.waypoints.made(seq, fact);
        }
        for fact in &facts {
            if let Fact::Marker(Marker::Blob { digest, .. }) = fact {
                self.log.digests.push(*digest);
            }
        }
        self.log.blobs.extend(blobs.iter().cloned());
        self.log.last = next - 1;
        let at_risk = self.policy().at_risk.max.is_some();
        let gate = facts.iter().any(|fact| gates(fact, at_risk, tools))
            || (facts.iter().any(|fact| self.compaction(fact, extract)) && self.between(&facts));
        let opens = facts
            .iter()
            .any(|fact| matches!(fact, Fact::Intent(intent) if intent.cell));
        self.log.buffered.push(Appended {
            first,
            facts,
            blobs,
        });
        if gate || opens {
            self.drain(extract, tools, keys).await?;
        }
        if opens {
            self.ack().await?;
        }
        if !crate::sim::mutated(crate::sim::Mutation::BlobsCopied) {
            reader.store(self.log.last, Ordering::Release);
            self.log.trim();
        }
        Ok((seq, self.log.last))
    }

    fn compaction(&self, fact: &StoredFact, extract: &dyn Extract) -> bool {
        match fact {
            Fact::Decision(Decision::Backend(body)) => {
                extract.decided(body) == Decided::Compaction
                    && !crate::sim::mutated(crate::sim::Mutation::CompactionBuffered)
            }
            Fact::ModelOut(_) => self.facts.compacting.is_some(),
            _ => false,
        }
    }

    fn between(&self, facts: &[StoredFact]) -> bool {
        self.writer()
            .is_ok_and(|writer| *writer.turn() == nanocode_gatelog::Turn::Open)
            && !self
                .log
                .buffered
                .iter()
                .flat_map(|appended| &appended.facts)
                .chain(facts)
                .any(|fact| matches!(fact, Fact::Input(input) if input.kind == InputKind::Prompt))
    }

    fn view(
        &self,
        call: u64,
        block: u64,
        output: &RawValue,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Option<(Status, Content)> {
        let workspace = self
            .workspace
            .as_ref()
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::ViewInline))?;
        let blocks = self.facts.outputs.get(&call)?;
        let at = usize::try_from(block).ok()?;
        let Block::ToolUse { input, .. } = blocks.get(at)? else {
            return None;
        };
        let tool = extract.intended(blocks, at)?.tool;
        if !tools.reads(&tool) {
            return None;
        }
        let path = tools.viewed(&tool, input)?;
        let (status, bytes) = extract.content(output)?;
        let manifest = workspace.manifest();
        let file = manifest.get(&path)?;
        let digest = file.digest()?;
        if file.size() != bytes.len() as u64 || digest != WorkspaceDigest::of(&bytes) {
            return None;
        }
        Some((
            status,
            Content::Workspace {
                manifest: manifest_id(&manifest),
                path,
                hash: digest.0,
                len: file.size(),
            },
        ))
    }

    pub(crate) async fn gate_call(
        &mut self,
        id: &str,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        if keys.contains_key(id) {
            return Ok(());
        }
        let Some(&(call, _)) = self.facts.uses.get(id) else {
            return Err(GatesError::Facts(format!(
                "call {id} has no tool use in the open turn"
            )));
        };
        let mut calls: Vec<Call> = self
            .facts
            .uses
            .iter()
            .filter(|(_, at)| at.0 == call && !self.facts.resulted.contains(at))
            .map(|(known, at)| Call {
                call: at.0,
                block: at.1,
                effect: if known == id {
                    Effect::External
                } else {
                    Effect::None
                },
            })
            .collect();
        nanocode_sync::sort::sort_unstable_by(&mut calls, |a, b| a.block.cmp(&b.block));
        let copied = crate::sim::mutated(crate::sim::Mutation::BlobsCopied)
            .then(|| clone_blobs(&self.log.blobs));
        if let Batch::Gated { keys: gated, .. } = self.batch(calls).await? {
            for (call, key) in gated {
                if let Some(known) = self.facts.id_of(call.call, call.block) {
                    keys.insert(known.to_owned(), key);
                }
            }
        }
        drop(std::hint::black_box(copied));
        Ok(())
    }
}

pub(crate) type Visit<'a> = dyn FnMut(u64, &StoredFact) -> ControlFlow<()> + Send + 'a;

fn visited(facts: &[(u64, StoredFact)], visit: &mut Visit<'_>) -> ControlFlow<()> {
    for (seq, fact) in facts {
        visit(*seq, fact)?;
    }
    ControlFlow::Continue(())
}

fn drained(
    made: &mut Vec<OwnedFact<Box<RawValue>>>,
    walk: &Walk,
    visit: &mut Visit<'_>,
) -> ControlFlow<()> {
    let first = walk.seq() + 1 - made.len() as u64;
    assert!(first > 0, "a walked fact takes a sequence past zero");
    for (seq, fact) in (first..).zip(made.drain(..)) {
        visit(seq, &inlined(fact))?;
    }
    ControlFlow::Continue(())
}

struct Collect {
    next: u64,
    facts: Vec<StoredFact>,
    blobs: Vec<(Digest, Arc<RawValue>)>,
}

impl FactSink for Collect {
    fn next(&self) -> u64 {
        self.next
    }

    fn put_blob(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.blobs.push((*digest, Arc::from(json.to_owned())));
        Ok(())
    }

    fn put_interned(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.put_blob(digest, json)
    }

    fn append(&mut self, fact: StoredFact) -> Result<u64, FoldError> {
        let seq = self.next;
        self.next += 1;
        self.facts.push(fact);
        Ok(seq)
    }
}

pub(crate) fn stored(error: GatesError) -> StoreError {
    match error {
        GatesError::Fenced(_) => StoreError::Fenced,
        GatesError::Store(error) => error,
        GatesError::Uncommitted => StoreError::NotCommitted(error.to_string()),
        other => StoreError::Backend(other.to_string()),
    }
}

pub struct GateFactLog {
    pub(crate) config: Arc<GateConfig>,
    session: Session,
    task: OnceCell<GateTask>,
    last: AtomicU64,
    absent_at_replay: std::sync::atomic::AtomicBool,
    frontier: Frontier,
    pub(crate) keys: Arc<AtomMap<String, Key>>,
    index: Option<Arc<SessionIndex>>,
    bound: std::sync::OnceLock<Arc<dyn Extract>>,
    pins: bool,
    acked: Atom<HashSet<String>>,
    running: Atom<HashSet<String>>,
    preloaded: nanocode_sync::Slot<crate::open::Preloaded>,
}

impl GateFactLog {
    pub fn note_acked(&self, turn: &str) {
        if !self.acked.read(|acked| acked.contains(turn)) {
            self.acked.update(|acked| acked.insert(turn.to_owned()));
        }
    }

    pub fn note_running(&self, turn: &str) {
        if !self.running.read(|running| running.contains(turn)) {
            self.running
                .update(|running| running.insert(turn.to_owned()));
        }
    }

    pub fn note_closed(&self, turn: &str) {
        if self.acked.read(|acked| acked.contains(turn)) {
            self.acked.update(|acked| acked.remove(turn));
        }
        if self.running.read(|running| running.contains(turn)) {
            self.running.update(|running| running.remove(turn));
        }
    }

    #[must_use]
    pub fn acked_open(&self, turn: &str) -> bool {
        self.acked.read(|acked| acked.contains(turn))
    }

    #[must_use]
    pub fn new(config: Arc<GateConfig>, session: Session) -> Self {
        Self {
            config,
            session,
            task: OnceCell::new(),
            last: AtomicU64::new(0),
            absent_at_replay: std::sync::atomic::AtomicBool::new(false),
            frontier: frontier(),
            keys: Arc::new(AtomMap::new()),
            index: None,
            bound: std::sync::OnceLock::new(),
            pins: false,
            acked: Atom::new(HashSet::new()),
            running: Atom::new(HashSet::new()),
            preloaded: nanocode_sync::Slot::new(None),
        }
    }

    #[must_use]
    pub fn extract(&self) -> Arc<dyn Extract> {
        Arc::clone(self.bound.get().unwrap_or(&self.config.extract))
    }

    pub fn bind(&self, extract: &Arc<dyn Extract>) -> Result<(), GatesError> {
        let current = self.bound.get_or_init(|| match self.task.get() {
            Some(_) => self.extract(),
            None => Arc::clone(extract),
        });
        if std::ptr::addr_eq(Arc::as_ptr(current), Arc::as_ptr(extract)) {
            return Ok(());
        }
        Err(GatesError::Facts(format!(
            "session {} already reads its gate log with another backend's extractor",
            self.session.id()
        )))
    }

    async fn pinned(&self) -> Result<(), StoreError> {
        if !self.pins || crate::sim::mutated(crate::sim::Mutation::BoundaryUnpinned) {
            return Ok(());
        }
        let task = self.task().await.map_err(stored)?;
        task.pin(
            self.extract(),
            Arc::clone(&self.config.tools),
            Arc::clone(&self.keys),
            self.running.read(Clone::clone),
        )
        .await
        .map(drop)
        .map_err(stored)
    }

    #[must_use]
    pub fn last(&self) -> u64 {
        self.last.load(Ordering::Acquire)
    }

    async fn held(&self, input: &InputKind) -> Result<bool, StoreError> {
        let Some(id) =
            keyed_id(input).filter(|_| !crate::sim::mutated(crate::sim::Mutation::SeenIgnored))
        else {
            return Ok(false);
        };
        self.task()
            .await
            .map_err(stored)?
            .seen(id)
            .await
            .map_err(stored)
    }

    #[inline(never)]
    pub fn task<'a>(&'a self) -> crate::GateFuture<'a, Result<&'a GateTask, GatesError>> {
        Box::pin(self.task_inner())
    }

    async fn task_inner(&self) -> Result<&GateTask, GatesError> {
        self.absent_at_replay.store(false, Ordering::Release);
        self.task
            .get_or_try_init(|| async {
                let mut opened = GateSession::open(
                    Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                    self.session.clone(),
                    self.config.policy,
                )
                .await?;
                if let Some(pre) = self.preloaded.take() {
                    opened.decoded_chunks = pre.decoded_chunks;
                }
                let task = GateTask::from_session(opened, self.config.workspace.clone())?;
                task.tool_uses(self.extract()).await?;
                Ok(task)
            })
            .await
    }

    async fn task_for_append(&self, after: Option<u64>) -> Result<&GateTask, GatesError> {
        if self.task.get().is_none()
            && after.is_none_or(|a| a == 0)
            && self.config.store.next_epoch(0).is_some()
            && self.absent_at_replay.swap(false, Ordering::AcqRel)
        {
            return self
                .task
                .get_or_try_init(|| async {
                    let fresh = crate::writer::GateSession::fresh(
                        Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                        self.session.clone(),
                        self.config.policy,
                    );
                    let task = GateTask::from_session(fresh, self.config.workspace.clone())?;
                    task.tool_uses(self.extract()).await?;
                    Ok(task)
                })
                .await;
        }
        self.task().await
    }

    pub async fn task_resumed(
        &self,
        live: nanocode_gatelog::LiveContext,
        prefetched: Vec<(nanocode_gatelog::Hash, Vec<u8>)>,
        prefetched_chunks: Vec<(nanocode_gatelog::ChunkKey, Vec<u8>)>,
    ) -> Result<&GateTask, GatesError> {
        self.absent_at_replay.store(false, Ordering::Release);
        self.task
            .get_or_try_init(|| async {
                let task = GateTask::open_resumed(
                    Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                    self.session.clone(),
                    self.config.policy,
                    self.config.workspace.clone(),
                    live,
                    prefetched,
                    prefetched_chunks,
                )
                .await?;
                task.tool_uses(self.extract()).await?;
                Ok(task)
            })
            .await
    }

    pub async fn task_resumable(
        &self,
        resumable: crate::Resumable,
    ) -> Result<&GateTask, GatesError> {
        if crate::sim::mutated(crate::sim::Mutation::ResumableReread) {
            return self.task().await;
        }
        self.absent_at_replay.store(false, Ordering::Release);
        self.task
            .get_or_try_init(|| async {
                let task = GateTask::open_resumable(
                    Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                    self.session.clone(),
                    self.config.policy,
                    self.config.workspace.clone(),
                    resumable,
                )
                .await?;
                task.tool_uses(self.extract()).await?;
                Ok(task)
            })
            .await
    }

    pub async fn claim(&self) -> Result<(), GatesError> {
        if crate::sim::mutated(crate::sim::Mutation::TakeoverUnclaimed) {
            return Ok(());
        }
        self.task().await?.claim().await
    }

    /// Reads the tip from SQL and verifies the epoch matches, returning
    /// a fencing error if another backend has claimed the session since
    /// this one last wrote.
    pub async fn verify_fence(&self) -> Result<(), GatesError> {
        self.task().await?.verify_fence().await
    }

    /// Returns the epoch this session was claimed with.  Used by
    /// GateWakes/GateHolds to pass the epoch to fenced record writes.
    pub async fn head_epoch(&self) -> Result<u64, GatesError> {
        Ok(self.task().await?.head().await?.epoch)
    }

    /// Writes the facts this session has buffered as one gate, so they
    /// survive a crash, and returns `None` when nothing was buffered.
    ///
    /// Facts that gate nothing (a turn's prompt `Input`, for one) wait in
    /// the buffer for the next gate. A host that answers a caller before that
    /// gate, such as replying that a turn was accepted, and keeps no durable
    /// copy of what it answered for, calls this first.
    pub async fn ack(&self) -> Result<Option<Committed>, GatesError> {
        self.apply(None).await?;
        self.task().await?.ack().await
    }

    pub(crate) async fn apply(&self, call: Option<String>) -> Result<(), GatesError> {
        let task = self.task().await?;
        task.apply(
            self.extract(),
            Arc::clone(&self.config.tools),
            Arc::clone(&self.keys),
            call,
        )
        .await
    }

    pub async fn sync(&self) -> Result<(), GatesError> {
        self.apply(None).await
    }

    async fn replayed(
        &self,
        reader: &Frontier,
        wanted: Option<(&str, u32)>,
    ) -> Result<(Replay, u64), StoreError> {
        let preloaded = self.preloaded.take();
        let task = if self.task.get().is_none()
            && !crate::sim::mutated(crate::sim::Mutation::ReplayedUntipped)
        {
            let mut reusable_preloaded = None;
            let mut reusable_decoded = None;
            if let Some(pre) = preloaded {
                let expected = pre.resumable.live.head();
                if !crate::sim::mutated(crate::sim::Mutation::ResumableReread)
                    && self
                        .config
                        .store
                        .tip(&self.session)
                        .await?
                        .is_some_and(|tip| tip.head == expected)
                {
                    reusable_preloaded = Some(pre);
                } else {
                    reusable_decoded = Some(pre.decoded_chunks);
                }
            }
            if let Some(pre) = reusable_preloaded {
                let workspace = self.config.workspace.clone();
                let mut slot = Some(pre);
                self.task
                    .get_or_try_init(|| async {
                        let pre = slot.take().expect("preloaded session once");
                        let mut session = GateSession::open_resumable(
                            Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                            self.session.clone(),
                            self.config.policy,
                            pre.resumable,
                        )
                        .await?;
                        session.decoded_chunks = pre.decoded_chunks;
                        GateTask::from_session(session, workspace)
                    })
                    .await
                    .map_err(stored)?
            } else {
                match crate::writer::GateSession::open_if_present(
                    self.config.store.clone(),
                    self.session.clone(),
                    self.config.policy,
                )
                .await
                .map_err(stored)?
                {
                    None if self.task.get().is_none() => {
                        self.absent_at_replay.store(true, Ordering::Release);
                        reader.store(0, Ordering::Release);
                        self.last.store(0, Ordering::Release);
                        return Ok((
                            Replay {
                                snapshot: None,
                                facts: Vec::new(),
                                blobs: BTreeMap::new(),
                            },
                            0,
                        ));
                    }
                    Some(mut opened) => {
                        if let Some(decoded) = reusable_decoded {
                            opened.decoded_chunks = decoded;
                        }
                        let workspace = self.config.workspace.clone();
                        let mut slot = Some(opened);
                        self.task
                            .get_or_try_init(|| async {
                                let session = slot.take().expect("open_if_present session once");
                                let task = GateTask::from_session(session, workspace)?;
                                task.tool_uses(self.extract()).await?;
                                Ok(task)
                            })
                            .await
                            .map_err(stored)?
                    }
                    None => self.task().await.map_err(stored)?,
                }
            }
        } else {
            self.task().await.map_err(stored)?
        };
        let (replay, last) = task
            .replay(
                Arc::clone(reader),
                wanted.map(|(family, format)| (family.to_owned(), format)),
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok((replay, last))
    }

    pub async fn visit<R: Send + 'static>(
        &self,
        visit: impl FnOnce(&mut dyn Iterator<Item = &StoredFact>) -> R + Send + 'static,
    ) -> Result<R, StoreError> {
        let task = self.task().await.map_err(stored)?;
        let (visited, last) = task
            .visit(
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
                visit,
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok(visited)
    }

    pub async fn visit_sequenced<R: Send + 'static>(
        &self,
        visit: impl FnOnce(&mut dyn Iterator<Item = (u64, &StoredFact)>) -> R + Send + 'static,
    ) -> Result<R, StoreError> {
        let task = self.task().await.map_err(stored)?;
        let (visited, last) = task
            .visit_sequenced(
                Arc::clone(&self.frontier),
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
                visit,
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok(visited)
    }

    pub async fn visit_from<S: Send + 'static>(
        &self,
        through: u64,
        turn: Option<&str>,
        state: S,
        visit: impl FnMut(&mut S, u64, &StoredFact) -> ControlFlow<()> + Send + 'static,
    ) -> Result<S, StoreError> {
        let task = self.task().await.map_err(stored)?;
        let (state, last) = task
            .visit_from(
                through,
                turn.map(str::to_owned),
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
                state,
                visit,
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok(state)
    }

    /// The turns this session's facts name, folded with its resend window: from a fold snapshot's
    /// turn index when it still covers the live gates, otherwise by folding every turn fact.
    pub async fn turn_index(&self) -> Result<TurnIndex, StoreError> {
        let task = self.task().await.map_err(stored)?;
        let (index, last) = task
            .turn_index(
                Arc::clone(&self.frontier),
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok(index)
    }

    /// Folds every fact that names a turn into state, one at a time and in log order.
    pub async fn fold_turns<S: Send + 'static>(
        &self,
        state: S,
        fold: impl FnMut(&mut S, &StoredFact) + Send + 'static,
    ) -> Result<S, StoreError> {
        let task = self.task().await.map_err(stored)?;
        let (state, last) = task
            .fold_turns(
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
                state,
                fold,
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        Ok(state)
    }

    async fn persisted(&self, snapshot: Snapshot) -> Result<(), StoreError> {
        let task = self.task().await.map_err(stored)?;
        task.keep(
            snapshot,
            self.extract(),
            Arc::clone(&self.config.tools),
            Arc::clone(&self.keys),
        )
        .await
        .map(drop)
        .map_err(stored)
    }

    pub async fn append_at_tip(&self, write: Append) -> Result<u64, StoreError> {
        self.appended(&self.frontier, None, write).await
    }

    async fn appended(
        &self,
        reader: &Frontier,
        after: Option<u64>,
        write: Append,
    ) -> Result<u64, StoreError> {
        let task = self.task_for_append(after).await.map_err(stored)?;
        let prompted: Arc<Slot<Option<String>>> = Arc::new(Slot::default());
        let seen = Arc::clone(&prompted);
        let write: Append = Box::new(move |replay, sink| {
            let mut observed = Prompted { sink, prompt: None };
            let seq = write(replay, &mut observed)?;
            if let Some(prompt) = observed.prompt {
                seen.put(prompt);
            }
            Ok(seq)
        });
        let (seq, last) = task
            .append(
                Arc::clone(reader),
                after,
                write,
                self.extract(),
                Arc::clone(&self.config.tools),
                Arc::clone(&self.keys),
            )
            .await
            .map_err(stored)?;
        self.last.store(last, Ordering::Release);
        if let (Some(index), Some(prompt)) = (&self.index, prompted.take()) {
            index.touch(self.session.id(), prompt).await?;
        }
        Ok(seq)
    }
}

impl FactLog for GateFactLog {
    fn pin(&self) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(self.pinned())
    }

    fn replay(&self) -> StoreFuture<'_, Result<Replay, StoreError>> {
        Box::pin(async move {
            self.replayed(&self.frontier, None)
                .await
                .map(|(replay, _)| replay)
        })
    }

    fn replay_head<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<(Replay, u64), StoreError>> {
        Box::pin(self.replayed(&self.frontier, Some((family, format))))
    }

    fn persists(&self) -> bool {
        self.config.store.keeps_snapshots()
    }

    fn persist(&self, snapshot: Snapshot) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(self.persisted(snapshot))
    }

    fn snapshot_due(&self, gates: u64, bytes: u64) -> StoreFuture<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            if !self.config.store.keeps_snapshots() {
                return Ok(false);
            }
            let task = self.task().await.map_err(stored)?;
            task.snapshot_due(gates, bytes).await.map_err(stored)
        })
    }

    fn snapshot_budget(&self) -> StoreFuture<'_, Result<Option<u64>, StoreError>> {
        Box::pin(async move {
            if !self.config.store.keeps_snapshots() {
                return Ok(Some(0));
            }
            let task = self.task().await.map_err(stored)?;
            task.snapshot_budget().await.map_err(stored)
        })
    }

    fn append(&self, after: u64, write: Append) -> StoreFuture<'_, Result<u64, StoreError>> {
        Box::pin(self.appended(&self.frontier, Some(after), write))
    }

    fn logs_facts(&self) -> StoreFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(true) })
    }

    fn resend_turns(&self) -> Option<u64> {
        match self.config.policy.seen {
            Window::Turns(turns) => Some(turns),
        }
    }

    fn reconciles(&self) -> bool {
        true
    }

    fn holds<'a>(&'a self, input: &'a InputKind) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(self.held(input))
    }
}

struct GateReader {
    log: Arc<GateFactLog>,
    frontier: Frontier,
}

impl FactLog for GateReader {
    fn pin(&self) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(self.log.pinned())
    }

    fn replay(&self) -> StoreFuture<'_, Result<Replay, StoreError>> {
        Box::pin(async move {
            self.log
                .replayed(&self.frontier, None)
                .await
                .map(|(replay, _)| replay)
        })
    }

    fn replay_head<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<(Replay, u64), StoreError>> {
        Box::pin(self.log.replayed(&self.frontier, Some((family, format))))
    }

    fn persists(&self) -> bool {
        self.log.persists()
    }

    fn persist(&self, snapshot: Snapshot) -> StoreFuture<'_, Result<(), StoreError>> {
        self.log.persist(snapshot)
    }

    fn snapshot_due(&self, gates: u64, bytes: u64) -> StoreFuture<'_, Result<bool, StoreError>> {
        self.log.snapshot_due(gates, bytes)
    }

    fn snapshot_budget(&self) -> StoreFuture<'_, Result<Option<u64>, StoreError>> {
        self.log.snapshot_budget()
    }

    fn append(&self, after: u64, write: Append) -> StoreFuture<'_, Result<u64, StoreError>> {
        Box::pin(self.log.appended(&self.frontier, Some(after), write))
    }

    fn logs_facts(&self) -> StoreFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(true) })
    }

    fn resend_turns(&self) -> Option<u64> {
        self.log.resend_turns()
    }

    fn reconciles(&self) -> bool {
        self.log.reconciles()
    }

    fn holds<'a>(&'a self, input: &'a InputKind) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(self.log.held(input))
    }
}

pub struct GateFacts {
    config: Arc<GateConfig>,
    logs: AtomMap<String, Arc<GateFactLog>>,
    index: Arc<SessionIndex>,
    pub(crate) calls: AtomMap<String, String>,
    pins: bool,
    #[cfg(not(nanocode_gates_only))]
    cells: Option<Arc<crate::cells::GateCells>>,
}

impl GateFacts {
    #[must_use]
    pub fn new(config: GateConfig) -> Self {
        let index = Arc::new(SessionIndex {
            gates: Arc::clone(&config.store),
            sessions: OnceCell::new(),
        });
        Self {
            #[cfg(not(nanocode_gates_only))]
            cells: config
                .store
                .keeps_cells()
                .then(|| crate::cells::GateCells::new(Arc::clone(&config.store))),
            config: Arc::new(config),
            logs: AtomMap::new(),
            index,
            calls: AtomMap::new(),
            pins: false,
        }
    }

    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn cell_journals(&self) -> Option<Arc<crate::cells::GateCells>> {
        self.cells.clone()
    }

    pub(crate) fn config(&self) -> &GateConfig {
        &self.config
    }

    pub fn bind(&self, state: &str, extract: &Arc<dyn Extract>) -> Result<(), GatesError> {
        self.log(state).bind(extract)
    }

    #[must_use]
    pub fn extract(&self) -> Arc<dyn Extract> {
        Arc::clone(&self.config.extract)
    }

    pub async fn ack(&self) -> Result<(), GatesError> {
        let logs: Vec<Arc<GateFactLog>> = self.logs.update(|logs| logs.values().cloned().collect());
        for log in logs {
            if log.task.get().is_some() {
                log.ack().await?;
            }
        }
        Ok(())
    }

    pub async fn holds(&self, state: &str) -> Result<bool, StoreError> {
        Ok(self.config.store.tip(&Session::new(state)).await?.is_some())
    }

    #[must_use]
    pub fn bound(&self, state: &str) -> Option<Arc<dyn Extract>> {
        self.logs.get(state)?.bound.get().cloned()
    }

    #[must_use]
    pub const fn pin_model_boundaries(mut self) -> Self {
        self.pins = true;
        self
    }

    pub async fn reopen(&self, state: &str) -> Result<bool, GatesError> {
        let Some(log) = self.logs.get(state) else {
            return Ok(false);
        };
        let Some(task) = log.task.get() else {
            return Ok(false);
        };
        match task.fenced().await {
            Ok(None) => return Ok(false),
            Ok(Some(_)) | Err(GatesError::Stopped) => {}
            Err(error) => return Err(error),
        }
        self.logs.remove_if(state, |kept| Arc::ptr_eq(kept, &log));
        Ok(true)
    }

    #[must_use]
    pub fn log(&self, state: &str) -> Arc<GateFactLog> {
        if let Some(log) = self.logs.get(state) {
            return log;
        }
        let mut made = GateFactLog::new(Arc::clone(&self.config), Session::new(state));
        made.index = Some(Arc::clone(&self.index));
        made.pins = self.pins;
        let made = Arc::new(made);
        self.logs.update(|logs| {
            if let Some(log) = logs.get(state) {
                return Arc::clone(log);
            }
            logs.insert(state.to_owned(), Arc::clone(&made));
            Arc::clone(&made)
        })
    }
}

impl FactLogs for GateFacts {
    fn scoped(&self, state: &str, _turns: bool) -> Arc<dyn FactLog> {
        Arc::new(GateReader {
            log: self.log(state),
            frontier: frontier(),
        })
    }

    fn described(
        &self,
        state: String,
        summary: StateSummary,
    ) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.index.describe(&state, summary).await })
    }

    fn history(
        &self,
        state: String,
    ) -> StoreFuture<'_, Result<Option<serde_json::Value>, StoreError>> {
        Box::pin(async move {
            crate::open::history(
                &*self.config.store,
                &Session::new(state),
                &*self.config.extract,
            )
            .await
            .map_err(stored)
        })
    }

    fn typed_history(
        &self,
        state: String,
    ) -> StoreFuture<'_, Result<Option<nanocode_durability_core::FactHistory>, StoreError>> {
        Box::pin(async move {
            let (history, opened) = crate::open::history_typed(
                Arc::clone(&self.config.store) as Arc<dyn GateStore>,
                &Session::new(state.clone()),
                self.config.policy,
                &*self.config.extract,
            )
            .await
            .map_err(stored)?;
            if let Some(opened) = opened {
                drop(self.log(&state).preloaded.put(opened));
            }
            Ok(history)
        })
    }

    fn answers_after(
        &self,
        state: String,
        request_id: String,
    ) -> StoreFuture<'_, Result<Option<Vec<(String, String)>>, StoreError>> {
        Box::pin(async move {
            if crate::sim::mutated(crate::sim::Mutation::AnswersUnread) {
                return Ok(None);
            }
            let log = self.log(&state);
            let extract = log.extract();
            let passes = log
                .visit(move |facts| {
                    let mut passes: Vec<(String, Option<String>)> = Vec::new();
                    let mut compacting = false;
                    for fact in facts {
                        match fact {
                            Fact::Input(input)
                                if matches!(input.kind, InputKind::Prompt | InputKind::Harness) =>
                            {
                                if passes.last().is_none_or(|(turn, _)| *turn != input.turn) {
                                    passes.push((input.turn.clone(), None));
                                }
                            }
                            Fact::Decision(Decision::Backend(body))
                                if extract.decided(body) == Decided::Compaction =>
                            {
                                compacting = true;
                            }
                            Fact::ModelOut(out) => {
                                if std::mem::take(&mut compacting) {
                                    continue;
                                }
                                if let (Some((_, answer)), Value::Inline(response)) =
                                    (passes.last_mut(), &out.response)
                                {
                                    *answer = final_text(&*extract, response);
                                }
                            }
                            _ => {}
                        }
                    }
                    passes
                })
                .await?;
            let Some(at) = passes.iter().position(|(turn, _)| *turn == request_id) else {
                return Ok(Some(Vec::new()));
            };
            Ok(Some(
                passes[at + 1..]
                    .iter()
                    .filter_map(|(turn, answer)| Some((turn.clone(), answer.clone()?)))
                    .collect(),
            ))
        })
    }

    fn steer_read(
        &self,
        state: String,
        message_id: String,
    ) -> StoreFuture<'_, Result<Option<Option<bool>>, StoreError>> {
        Box::pin(async move {
            if crate::sim::mutated(crate::sim::Mutation::SteerReadFromOperations) {
                return Ok(None);
            }
            if let Some(log) = self.logs.get(&state)
                && let Some(task) = log.task.get()
            {
                log.sync().await.map_err(stored)?;
                return task
                    .steer_read(crate::input::steer_id(&message_id))
                    .await
                    .map(Some)
                    .map_err(stored);
            }
            crate::open::steer_read(
                &*self.config.store,
                &Session::new(state),
                crate::input::steer_id(&message_id),
            )
            .await
            .map(Some)
            .map_err(stored)
        })
    }
}

fn final_text(extract: &dyn Extract, response: &RawValue) -> Option<String> {
    let blocks = extract.blocks(response).ok()?.blocks;
    let calls = blocks.iter().enumerate().any(|(at, block)| match block {
        Block::ToolUse { .. } => true,
        Block::Native(_) => extract.native(&blocks, at).is_some(),
        _ => false,
    });
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    (!calls && !text.is_empty()).then_some(text)
}

#[derive(Clone)]
struct Indexed {
    summary: Option<StateSummary>,
    kept: Option<String>,
    listed: bool,
}

#[derive(Clone, Default)]
struct Sessions {
    known: OrdMap<String, Indexed>,
    newest: Option<(u64, String)>,
}

pub(crate) struct SessionIndex {
    gates: SharedGates,
    sessions: OnceCell<Atom<Sessions>>,
}

fn invalid(error: serde_json::Error) -> StoreError {
    StoreError::Backend(format!("a session record is invalid: {error}"))
}

const FACING: [&str; 3] = ["root", "fork", "branch"];

fn facing(summary: &StateSummary) -> bool {
    match summary.attributes.get("origin") {
        Some(origin) => FACING.contains(&origin.as_str()),
        None => summary.parent.is_none(),
    }
}

fn stable(summary: Option<&StateSummary>) -> Result<String, StoreError> {
    let Some(summary) = summary else {
        return Ok(String::new());
    };
    let mut value: serde_json::Value = serde_json::from_str(&summary.value).map_err(invalid)?;
    if let Some(record) = value.as_object_mut() {
        record.remove("updated_at_ms");
    }
    let mut stable = summary.clone();
    stable.updated_at_ms = 0;
    stable.value = serde_json::to_string(&value).map_err(invalid)?;
    serde_json::to_string(&stable).map_err(invalid)
}

fn touched(
    summary: &StateSummary,
    at: u64,
    prompt: Option<String>,
) -> Result<StateSummary, StoreError> {
    let mut next = summary.clone();
    next.updated_at_ms = summary.updated_at_ms.max(at);
    let mut value: serde_json::Value = serde_json::from_str(&summary.value).map_err(invalid)?;
    if let Some(record) = value.as_object_mut() {
        record.insert("updated_at_ms".to_owned(), next.updated_at_ms.into());
    }
    next.value = serde_json::to_string(&value).map_err(invalid)?;
    next.preview = if crate::sim::mutated(crate::sim::Mutation::PreviewForgotten) {
        prompt.or(next.preview)
    } else {
        next.preview.or(prompt)
    };
    Ok(next)
}

impl SessionIndex {
    #[inline(never)]
    fn sessions<'a>(&'a self) -> crate::GateFuture<'a, Result<&'a Atom<Sessions>, StoreError>> {
        Box::pin(self.sessions_inner())
    }

    async fn sessions_inner(&self) -> Result<&Atom<Sessions>, StoreError> {
        self.sessions
            .get_or_try_init(|| async {
                let mut sessions = Sessions::default();
                if self.gates.keeps_records() {
                    for (state_id, body) in self.gates.records().await? {
                        let summary: Option<StateSummary> =
                            serde_json::from_slice(&body).map_err(invalid)?;
                        let kept = Some(stable(summary.as_ref())?);
                        if let Some(summary) = summary.as_ref().filter(|summary| facing(summary))
                            && sessions
                                .newest
                                .as_ref()
                                .is_none_or(|(at, _)| summary.updated_at_ms > *at)
                        {
                            sessions.newest = Some((summary.updated_at_ms, state_id.clone()));
                        }
                        sessions.known.insert(
                            state_id,
                            Indexed {
                                summary,
                                kept,
                                listed: true,
                            },
                        );
                    }
                }
                Ok::<_, StoreError>(Atom::new(sessions))
            })
            .await
    }

    async fn summary(&self, state_id: &str) -> Result<Option<StateSummary>, StoreError> {
        Ok(self.sessions().await?.read(|sessions| {
            sessions
                .known
                .get(state_id)
                .and_then(|known| known.summary.clone())
        }))
    }

    async fn remember(
        &self,
        state_id: &str,
        summary: Option<StateSummary>,
    ) -> Result<(), StoreError> {
        let known = self.summary(state_id).await?;
        let summary = summary.map(|mut summary| {
            summary.preview = known
                .as_ref()
                .and_then(|known| known.preview.clone())
                .or(summary.preview);
            summary
        });
        self.settle(state_id, summary, true).await
    }

    async fn describe(&self, state_id: &str, summary: StateSummary) -> Result<(), StoreError> {
        self.sessions().await?.update(|sessions| {
            if !sessions.known.contains_key(state_id) {
                sessions.known.insert(
                    state_id.to_owned(),
                    Indexed {
                        summary: Some(summary.clone()),
                        kept: None,
                        listed: false,
                    },
                );
            }
        });
        Ok(())
    }

    async fn touch(&self, state_id: &str, prompt: Option<String>) -> Result<(), StoreError> {
        let Some(known) = self.summary(state_id).await? else {
            return Ok(());
        };
        let after = self
            .sessions()
            .await?
            .read(|sessions| match &sessions.newest {
                Some((at, newest)) if newest != state_id => at + 1,
                Some(_) | None => 0,
            });
        let next = touched(&known, nanocode_platform::unix_millis().max(after), prompt)?;
        self.settle(state_id, Some(next), true).await
    }

    async fn settle(
        &self,
        state_id: &str,
        summary: Option<StateSummary>,
        listed: bool,
    ) -> Result<(), StoreError> {
        let atom = self.sessions().await?;
        let kept = stable(summary.as_ref())?;
        let keeps = self.gates.keeps_records()
            && !crate::sim::mutated(crate::sim::Mutation::SessionUnindexed);
        let root = summary
            .as_ref()
            .filter(|summary| facing(summary))
            .map(|summary| summary.updated_at_ms);
        let write = atom.update(|sessions| {
            let previous = sessions
                .known
                .get(state_id)
                .and_then(|known| known.kept.clone());
            let changed = previous.as_deref() != Some(kept.as_str());
            let behind = root.is_some()
                && sessions
                    .newest
                    .as_ref()
                    .is_none_or(|(_, newest)| newest != state_id);
            let write = keeps && listed && (changed || behind);
            if write {
                match root {
                    Some(at) => sessions.newest = Some((at, state_id.to_owned())),
                    None if sessions
                        .newest
                        .as_ref()
                        .is_some_and(|(_, newest)| newest == state_id) =>
                    {
                        sessions.newest = None;
                    }
                    None => {}
                }
            }
            sessions.known.insert(
                state_id.to_owned(),
                Indexed {
                    summary: summary.clone(),
                    kept: if write { Some(kept.clone()) } else { previous },
                    listed,
                },
            );
            write
        });
        if !write {
            return Ok(());
        }
        let body = serde_json::to_vec(&summary).map_err(invalid)?;
        let written = self.gates.put_record(&Session::new(state_id), &body).await;
        if written.is_err() {
            atom.update(|sessions| {
                if let Some(known) = sessions.known.get_mut(state_id) {
                    known.kept = None;
                }
                if sessions
                    .newest
                    .as_ref()
                    .is_some_and(|(_, newest)| newest == state_id)
                {
                    sessions.newest = None;
                }
            });
        }
        written
    }

    async fn listed(
        &self,
        scope: Option<&str>,
        limit: usize,
        keep: impl Fn(&str, &StateSummary) -> bool,
    ) -> Result<Vec<(String, StateSummary)>, StoreError> {
        let mut listed: Vec<(String, StateSummary)> = self.sessions().await?.read(|sessions| {
            sessions
                .known
                .iter()
                .filter_map(|(state_id, known)| {
                    let summary = known.summary.as_ref().filter(|_| known.listed)?;
                    (scope.is_none_or(|scope| summary.scope.as_deref() == Some(scope))
                        && keep(state_id, summary))
                    .then(|| (state_id.clone(), summary.clone()))
                })
                .collect()
        });
        nanocode_sync::sort::sort_unstable_by(&mut listed, |(left_id, left), (right_id, right)| {
            right
                .updated_at_ms
                .cmp(&left.updated_at_ms)
                .then_with(|| right_id.cmp(left_id))
        });
        listed.truncate(limit);
        Ok(listed)
    }
}

struct Prompted<'a> {
    sink: &'a mut dyn FactSink,
    prompt: Option<Option<String>>,
}

impl FactSink for Prompted<'_> {
    fn next(&self) -> u64 {
        self.sink.next()
    }

    fn put_blob(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.sink.put_blob(digest, json)
    }

    fn put_interned(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.sink.put_interned(digest, json)
    }

    fn append(&mut self, fact: StoredFact) -> Result<u64, FoldError> {
        if let Fact::Input(input) = &fact
            && input.kind != InputKind::Harness
        {
            let text = match &input.value {
                Value::Inline(json) => serde_json::from_str::<serde_json::Value>(json.get())
                    .ok()
                    .and_then(|value| prompt_preview(&value)),
                Value::Blob(_) => None,
            };
            self.prompt = Some(self.prompt.take().flatten().or(text));
        }
        self.sink.append(fact)
    }

    fn cache_due(&self) -> bool {
        self.sink.cache_due()
    }

    fn cache(&mut self, snapshot: &Snapshot) -> Result<Vec<(u64, StoredFact)>, FoldError> {
        self.sink.cache(snapshot)
    }

    fn values(&self) -> Option<&Values> {
        self.sink.values()
    }
}

pub struct GateStateStore {
    facts: Arc<GateFacts>,
}

impl GateStateStore {
    #[must_use]
    pub const fn new(facts: Arc<GateFacts>) -> Self {
        Self { facts }
    }
}

fn listed_state(state_id: String, summary: StateSummary) -> ListedState {
    ListedState {
        state_id,
        revision: 0,
        summary: ListedSummary::Listed(summary),
    }
}

fn facts_only() -> StoreError {
    StoreError::Backend(
        "a minimum write set session keeps only facts; state payloads are never written".to_owned(),
    )
}

const EMPTY: StoredState = StoredState {
    revision: 0,
    payload: None,
};

impl StateStore for GateStateStore {
    fn facts(&self) -> Option<Arc<dyn FactLogs>> {
        Some(Arc::clone(&self.facts) as Arc<dyn FactLogs>)
    }

    fn facts_only(&self) -> bool {
        true
    }

    fn supports_summaries(&self) -> bool {
        true
    }

    fn remember_summaries<'a>(
        &'a mut self,
        summaries: Vec<KnownSummary>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            for known in summaries {
                self.facts
                    .index
                    .remember(&known.state_id, known.summary)
                    .await?;
            }
            Ok(())
        })
    }

    fn read_summary<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<Option<StateSummary>, StoreError>> {
        Box::pin(async move { self.facts.index.summary(state_id).await })
    }

    fn list_briefs<'a>(
        &'a mut self,
        scope: Option<String>,
        limit: usize,
        keep: BriefFilter,
    ) -> StoreFuture<'a, Result<Option<Vec<BriefState>>, StoreError>> {
        Box::pin(async move {
            let listed = self
                .facts
                .index
                .listed(scope.as_deref(), limit, |state_id, summary| {
                    keep(state_id) && facing(summary)
                })
                .await?;
            Ok(Some(
                listed
                    .into_iter()
                    .map(|(state_id, summary)| BriefState {
                        preview: summary.preview,
                        scope: summary.scope,
                        state_id,
                        updated_at_ms: summary.updated_at_ms,
                    })
                    .collect(),
            ))
        })
    }

    fn list_summaries<'a>(
        &'a mut self,
        limit: usize,
    ) -> StoreFuture<'a, Result<Option<Vec<ListedState>>, StoreError>> {
        Box::pin(async move {
            let listed = self.facts.index.listed(None, limit, |_, _| true).await?;
            Ok(Some(
                listed
                    .into_iter()
                    .map(|(state_id, summary)| listed_state(state_id, summary))
                    .collect(),
            ))
        })
    }

    fn newest_summaries<'a>(
        &'a mut self,
        scope: String,
        limit: usize,
        keep: SummaryFilter,
    ) -> StoreFuture<'a, Result<Option<Vec<ListedState>>, StoreError>> {
        Box::pin(async move {
            let listed = self
                .facts
                .index
                .listed(Some(&scope), limit, |state_id, summary| {
                    keep(state_id, summary)
                })
                .await?;
            Ok(Some(
                listed
                    .into_iter()
                    .map(|(state_id, summary)| listed_state(state_id, summary))
                    .collect(),
            ))
        })
    }

    fn read_record<'a>(
        &'a mut self,
        _state_id: &'a str,
        _key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn peek<'a>(
        &'a mut self,
        _state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        Box::pin(async { Ok(EMPTY) })
    }

    fn acquire<'a>(
        &'a mut self,
        _state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        Box::pin(async move {
            Ok(OwnedState {
                owner: OwnerToken::new(owner_id, 0),
                state: EMPTY,
            })
        })
    }

    fn replace<'a>(
        &'a mut self,
        _state_id: &'a str,
        _owner: &'a OwnerToken,
        _expected_revision: u64,
        _payload: &'a str,
        _records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        Box::pin(async { Err(facts_only()) })
    }
}
