use std::borrow::Cow;
use std::fmt;

use nanocode_digest::blake3;
use nanocode_machine::{Illegal, Machine, machine};

use crate::content::{At, ContentIndex};
use crate::dictionary::Codec;
use crate::live::{LiveContext, LiveError};
use crate::sim::{self, Mutation};
use crate::store::{Head, Session};
use crate::wire::{
    Block, ChunkRow, ClientId, Content, Decoded, Encoded, Entry, Hash, Header, ID_BYTES,
    InputClass, Kind, Outcome, Status, ValueKind, WireError, encode,
};

machine! {
    pub enum TurnGate {
        Open = "open",
        Pending = "pending",
        Gated = "gated",
        Executing = "executing",
        Reconciling = "reconciling",
        Replied = "replied",
        Closed = "closed",
    }
    moves {
        Open => [Pending],
        Pending => [Pending, Gated, Replied],
        Gated => [Executing],
        Executing => [Pending],
        Reconciling => [Pending, Replied],
        Replied => [Closed],
        Closed => [],
    }
}

pub type Key = [u8; ID_BYTES];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Idempotent,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Call {
    pub call: u64,
    pub block: u64,
    pub effect: Effect,
}

pub const DEFAULT_AT_RISK_TOKENS: u64 = 25_000;

pub const DEFAULT_AT_RISK_ROUNDS: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtRisk {
    pub max: Option<u64>,
}

impl Default for AtRisk {
    fn default() -> Self {
        Self::STANDARD
    }
}

impl AtRisk {
    pub const DISABLED: Self = Self { max: None };

    pub const STANDARD: Self = Self {
        max: Some(DEFAULT_AT_RISK_TOKENS),
    };

    #[must_use]
    pub fn exceeded(self, cost: u64, rounds: u64, retrievable: bool) -> bool {
        let Some(max) = self.max else {
            return false;
        };
        if max == 0 {
            cost > 0 || !retrievable
        } else {
            let round_hit =
                !sim::mutated(Mutation::AtRiskRoundsIgnored) && rounds >= DEFAULT_AT_RISK_ROUNDS;
            cost > max || round_hit
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThinkingRetention {
    #[default]
    Session,
    Turn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Open,
    Pending,
    Gated {
        seq: u64,
        batch: Vec<Call>,
    },
    Executing {
        seq: u64,
        waiting: Vec<Call>,
    },
    Reconciling {
        seq: u64,
        unresolved: Vec<(u64, u64)>,
    },
    Replied {
        seq: u64,
    },
    Closed,
}

impl Turn {
    #[must_use]
    pub const fn state(&self) -> TurnGate {
        match self {
            Self::Open => TurnGate::Open,
            Self::Pending => TurnGate::Pending,
            Self::Gated { .. } => TurnGate::Gated,
            Self::Executing { .. } => TurnGate::Executing,
            Self::Reconciling { .. } => TurnGate::Reconciling,
            Self::Replied { .. } => TurnGate::Replied,
            Self::Closed => TurnGate::Closed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    New,
    Duplicate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed {
    pub head: Head,
    pub kind: Kind,
    pub acked: Vec<ClientId>,
    pub chunks: Vec<ChunkRow>,
    pub compressed: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriterError {
    Illegal(Illegal<TurnGate>),
    Sending,
    NotSending,
    Seq { expected: u64, got: u64 },
    UnknownCall { call: u64, block: u64 },
    Unresolved(Content),
    Wire(WireError),
    Live(LiveError),
}

impl fmt::Display for WriterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Illegal(illegal) => write!(f, "{illegal}"),
            Self::Sending => f.write_str("a gate is still being appended"),
            Self::NotSending => f.write_str("no gate is being appended"),
            Self::Seq { expected, got } => {
                write!(
                    f,
                    "the store committed gate {got} where {expected} was sent"
                )
            }
            Self::UnknownCall { call, block } => {
                write!(f, "call {call} block {block} is not waiting for a result")
            }
            Self::Unresolved(_) => f.write_str(
                "retained compaction content must be given inline or as a workspace view",
            ),
            Self::Wire(error) => write!(f, "{error}"),
            Self::Live(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for WriterError {}

impl From<Illegal<TurnGate>> for WriterError {
    fn from(illegal: Illegal<TurnGate>) -> Self {
        Self::Illegal(illegal)
    }
}

impl From<WireError> for WriterError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

impl From<LiveError> for WriterError {
    fn from(error: LiveError) -> Self {
        Self::Live(error)
    }
}

#[derive(Clone, Debug, Default)]
struct Pending {
    entries: Vec<Entry>,
    rows: Vec<ChunkRow>,
    cost: u64,
    rounds: u64,
    shifted: bool,
}

#[derive(Clone, Debug)]
struct Sending {
    gate: Encoded,
    entries: Vec<Entry>,
    restore_entries: Option<Vec<Entry>>,
    templates: Vec<Hash>,
    then: Turn,
    cost: u64,
    index_valid: bool,
    compaction_index: Option<ContentIndex>,
}

#[derive(Debug)]
pub struct Writer {
    session: Session,
    live: LiveContext,
    codec: Codec,
    at_risk: AtRisk,
    thinking: ThinkingRetention,
    turn: Turn,
    ordinal: u64,
    pending: Pending,
    sending: Option<Sending>,
    previous: Option<Entry>,
    predicted_epoch: Option<u64>,
}

const fn retains_turn(live: &LiveContext) -> bool {
    live.holds_turn()
}

#[must_use]
pub fn key(session_key: u64, epoch: u64, turn: u64, seq: u64, call: u64, block: u64) -> Key {
    let mut buf = [0_u8; 48];
    buf[0..8].copy_from_slice(&session_key.to_le_bytes());
    buf[8..16].copy_from_slice(&epoch.to_le_bytes());
    buf[16..24].copy_from_slice(&turn.to_le_bytes());
    buf[24..32].copy_from_slice(&seq.to_le_bytes());
    buf[32..40].copy_from_slice(&call.to_le_bytes());
    buf[40..48].copy_from_slice(&block.to_le_bytes());
    let mut key = [0; ID_BYTES];
    key.copy_from_slice(&blake3(&buf).as_bytes()[..ID_BYTES]);
    key
}

impl Writer {
    #[must_use]
    pub fn new(session: Session, live: LiveContext, codec: Codec, at_risk: AtRisk) -> Self {
        let last = live.gates().last();
        let ordinal = last.map_or(0, |gate| {
            if gate.kind == Kind::Reply {
                gate.turn + 1
            } else {
                gate.turn
            }
        });
        let turn = opened(&live, &live.open_calls());
        let previous = live.last().map(|live| live.into_owned().entry);
        Self {
            session,
            live,
            codec,
            at_risk,
            thinking: ThinkingRetention::Session,
            turn,
            ordinal,
            pending: Pending::default(),
            sending: None,
            previous,
            predicted_epoch: None,
        }
    }

    pub fn reconcile_uses(&mut self, uses: impl Fn(&[Block], usize) -> bool) {
        if self.pending.entries.is_empty()
            && self.sending.is_none()
            && matches!(
                self.turn,
                Turn::Open | Turn::Pending | Turn::Reconciling { .. }
            )
        {
            self.turn = opened(&self.live, &self.live.open_calls_with(uses));
        }
    }

    pub fn retable(
        &mut self,
        names: &[String],
        unlisted: impl Fn(&str, &str, &[u8]) -> Result<Block, String>,
    ) -> Result<(), WriterError> {
        self.idle()?;
        assert!(
            !self
                .pending
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Output { .. })),
            "a session retables its live context before it writes an output"
        );
        self.live.retable(names, unlisted)?;
        Ok(())
    }

    #[must_use]
    pub const fn with_thinking(mut self, thinking: ThinkingRetention) -> Self {
        self.thinking = thinking;
        self
    }

    pub fn into_parts(self) -> (Session, LiveContext) {
        (self.session, self.live)
    }

    #[must_use]
    pub const fn turn(&self) -> &Turn {
        &self.turn
    }

    #[must_use]
    pub const fn ordinal(&self) -> u64 {
        self.ordinal
    }

    #[must_use]
    pub const fn live(&self) -> &LiveContext {
        &self.live
    }

    #[must_use]
    pub const fn session(&self) -> &Session {
        &self.session
    }

    #[must_use]
    pub fn sending(&self) -> Option<&Encoded> {
        self.sending.as_ref().map(|sending| &sending.gate)
    }

    #[must_use]
    pub fn sending_templates(&self) -> &[Hash] {
        self.sending
            .as_ref()
            .map_or(&[], |sending| sending.templates.as_slice())
    }

    #[must_use]
    pub fn pending(&self) -> &[Entry] {
        &self.pending.entries
    }

    #[must_use]
    pub fn pending_chunks(&self) -> &[ChunkRow] {
        &self.pending.rows
    }

    const fn idle(&self) -> Result<(), WriterError> {
        if self.sending.is_some() {
            return Err(WriterError::Sending);
        }
        Ok(())
    }

    fn next_seq(&self) -> u64 {
        self.live.head().next() + u64::from(self.sending.is_some())
    }

    fn at(&self) -> At {
        At {
            seq: self.next_seq(),
            entry: self.pending.entries.len() as u64,
        }
    }

    fn place(&mut self, bytes: &[u8]) -> Content {
        let at = self.at();
        let placed = self.live.index().place(bytes, at);
        self.pending.rows.extend(placed.rows);
        placed.content
    }

    fn open(&mut self) -> Result<(), WriterError> {
        if self.turn == Turn::Open {
            self.turn.state().next(TurnGate::Pending)?;
            self.turn = Turn::Pending;
        }
        Ok(())
    }

    const fn writable(&self) -> Result<(), WriterError> {
        match self.turn {
            Turn::Replied { .. } | Turn::Closed => Err(WriterError::Illegal(Illegal {
                from: self.turn.state(),
                to: TurnGate::Pending,
            })),
            _ => Ok(()),
        }
    }

    pub fn input(
        &mut self,
        class: InputClass,
        id: ClientId,
        bytes: &[u8],
    ) -> Result<Accepted, WriterError> {
        self.writable()?;
        if class != InputClass::Harness || sim::mutated(Mutation::HarnessDeduplicated) {
            let queued = self.pending.entries.iter().any(|entry| {
                matches!(
                    entry,
                    Entry::Input {
                        class: kind,
                        id: known,
                        ..
                    } if (*kind != InputClass::Harness
                        || sim::mutated(Mutation::HarnessDeduplicated))
                        && *known == id
                )
            });
            if self.live.seen(&id) || queued {
                return Ok(Accepted::Duplicate);
            }
        }
        self.open()?;
        let content = self.place(bytes);
        self.pending
            .entries
            .push(Entry::Input { class, id, content });
        Ok(Accepted::New)
    }

    pub fn template(&mut self, digest: Hash) -> Result<(), WriterError> {
        self.writable()?;
        let queued = self
            .pending
            .entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                Entry::Template(digest) => Some(*digest),
                _ => None,
            });
        if queued.or(self.live.template()) != Some(digest) {
            self.pending.entries.push(Entry::Template(digest));
        }
        Ok(())
    }

    pub fn decided(&mut self, digest: Hash) -> Result<(), WriterError> {
        self.writable()?;
        self.pending.entries.push(Entry::Template(digest));
        Ok(())
    }

    pub fn value(&mut self, what: ValueKind, bytes: Vec<u8>) -> Result<(), WriterError> {
        self.writable()?;
        self.open()?;
        self.pending.entries.push(Entry::Value { what, bytes });
        Ok(())
    }

    pub fn output(
        &mut self,
        call: u64,
        blocks: Vec<Block>,
        cost: u64,
        retrievable: bool,
    ) -> Result<bool, WriterError> {
        self.writable()?;
        self.open()?;
        if let Some(names) = self.live.indexed()
            && blocks
                .iter()
                .any(|block| matches!(block, Block::ToolUse { .. }))
        {
            let queued = self
                .pending
                .entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    Entry::Tools(names) => Some(names.as_slice()),
                    _ => None,
                });
            if queued.or_else(|| self.live.tools()) != Some(names) {
                self.pending.entries.push(Entry::Tools(names.to_vec()));
            }
        }
        self.pending.entries.push(Entry::Output { call, blocks });
        self.pending.cost = self.pending.cost.saturating_add(cost);
        self.pending.rounds = self.pending.rounds.saturating_add(1);
        Ok(self
            .at_risk
            .exceeded(self.pending.cost, self.pending.rounds, retrievable))
    }

    pub fn batch(&mut self, calls: Vec<Call>) -> Result<Option<&Encoded>, WriterError> {
        self.idle()?;
        if self.turn != Turn::Pending {
            return Err(WriterError::Illegal(Illegal {
                from: self.turn.state(),
                to: TurnGate::Gated,
            }));
        }
        if !calls.iter().any(|call| call.effect == Effect::External) {
            self.turn.state().next(TurnGate::Pending)?;
            return Ok(None);
        }
        self.turn.state().next(TurnGate::Gated)?;
        let seq = self.next_seq();
        let then = Turn::Gated { seq, batch: calls };
        self.send(Kind::Effect, then).map(Some)
    }

    pub fn at_risk(&mut self) -> Result<&Encoded, WriterError> {
        self.idle()?;
        self.turn.state().next(TurnGate::Pending)?;
        self.send(Kind::AtRisk, Turn::Pending)
    }

    pub fn reply(&mut self, outcome: Outcome) -> Result<&Encoded, WriterError> {
        self.idle()?;
        self.turn.state().next(TurnGate::Replied)?;
        let strip_thinking = self.thinking == ThinkingRetention::Turn
            && !sim::mutated(Mutation::ClosedThinkingWritten)
            && self.pending.entries.iter().any(|entry| {
                matches!(
                    entry,
                    Entry::Output { blocks, .. }
                        if blocks
                            .iter()
                            .any(|block| matches!(block, Block::Thinking { .. } | Block::Redacted(_)))
                )
            });
        let restore_entries = if strip_thinking {
            let snapshot = (!sim::mutated(Mutation::ReplyCancelLosesThinking))
                .then(|| self.pending.entries.clone());
            for entry in &mut self.pending.entries {
                if let Entry::Output { blocks, .. } = entry {
                    blocks.retain(|block| {
                        !matches!(block, Block::Thinking { .. } | Block::Redacted(_))
                    });
                }
            }
            snapshot
        } else {
            None
        };
        self.pending.entries.push(Entry::Close(outcome));
        let seq = self.next_seq();
        self.send_inner(Kind::Reply, Turn::Replied { seq }, None, restore_entries)
    }

    fn carried(&self) -> impl Iterator<Item = &Entry> {
        self.pending.entries.iter().filter(|entry| match entry {
            Entry::Input { class, .. } => *class != InputClass::Harness,
            Entry::Value { .. } => !sim::mutated(Mutation::CompactionValuesDropped),
            _ => false,
        })
    }

    #[must_use]
    pub fn carried_chunks(&self) -> Vec<Hash> {
        let mut missing = Vec::new();
        for entry in self.carried() {
            let Some(Content::Chunks { chunks, .. }) = entry.content() else {
                continue;
            };
            for chunk in chunks {
                if !self.pending.rows.iter().any(|row| row.hash == chunk.hash)
                    && !missing.contains(&chunk.hash)
                {
                    missing.push(chunk.hash);
                }
            }
        }
        missing
    }

    fn carried_bytes(
        &self,
        content: &Content,
        bodies: &[ChunkRow],
    ) -> Result<Option<Vec<u8>>, WriterError> {
        let unresolved = || WriterError::Unresolved(content.clone());
        match content {
            Content::Inline(bytes) => Ok(Some(bytes.clone())),
            Content::Same { seq, entry } => {
                let first = if *seq == self.next_seq() {
                    usize::try_from(*entry)
                        .ok()
                        .and_then(|entry| self.pending.entries.get(entry))
                        .and_then(Entry::content)
                        .map(Cow::Borrowed)
                } else {
                    Some(self.live.resolve(content))
                };
                match first.as_deref() {
                    Some(Content::Inline(bytes)) => Ok(Some(bytes.clone())),
                    _ => Err(unresolved()),
                }
            }
            Content::Chunks { chunks, .. } => {
                let mut bytes = Vec::new();
                for chunk in chunks {
                    let row = self
                        .pending
                        .rows
                        .iter()
                        .chain(bodies)
                        .find(|row| row.hash == chunk.hash)
                        .ok_or_else(unresolved)?;
                    bytes.extend_from_slice(&row.body);
                }
                Ok(Some(bytes))
            }
            Content::Workspace { .. } => Ok(None),
        }
    }

    pub fn compact(
        &mut self,
        template: Hash,
        summary: &[u8],
        retained: Vec<Entry>,
        (seen, prompts): (Vec<(u64, ClientId)>, Vec<(u64, ClientId)>),
        bodies: &[ChunkRow],
    ) -> Result<&Encoded, WriterError> {
        self.idle()?;
        let then = match self.turn {
            Turn::Open => Turn::Open,
            Turn::Pending => Turn::Pending,
            _ => {
                return Err(WriterError::Illegal(Illegal {
                    from: self.turn.state(),
                    to: TurnGate::Open,
                }));
            }
        };
        let carried = self
            .carried()
            .map(|entry| {
                let bytes = match entry.content() {
                    Some(content) => self.carried_bytes(content, bodies)?,
                    None => None,
                };
                Ok((entry.clone(), bytes))
            })
            .collect::<Result<Vec<_>, WriterError>>()?;
        let values: Vec<Entry> = self
            .live
            .turn_entries(self.ordinal)
            .filter(|live| {
                matches!(live.entry, Entry::Value { .. })
                    && !sim::mutated(Mutation::CompactionValuesDropped)
            })
            .map(|live| live.into_owned().entry)
            .collect();
        let seq = self.next_seq();
        let mut index = ContentIndex::default();
        let mut rows = Vec::new();
        let mut entries = vec![Entry::Template(template)];
        let mut place = |bytes: &[u8], entry: usize, rows: &mut Vec<ChunkRow>| {
            let placed = index.place(
                bytes,
                At {
                    seq,
                    entry: entry as u64,
                },
            );
            rows.extend(placed.rows);
            placed.content
        };
        let summary = place(summary, entries.len(), &mut rows);
        entries.push(Entry::Summary(summary));
        for mut entry in retained {
            let at = entries.len();
            let replaced = match &entry {
                Entry::Input { content, .. }
                | Entry::Result { content, .. }
                | Entry::Summary(content) => match content {
                    Content::Inline(bytes) => Some(place(bytes, at, &mut rows)),
                    Content::Workspace { .. } => None,
                    other => return Err(WriterError::Unresolved(other.clone())),
                },
                _ => None,
            };
            if let Some(placed) = replaced {
                match &mut entry {
                    Entry::Input { content, .. }
                    | Entry::Result { content, .. }
                    | Entry::Summary(content) => *content = placed,
                    _ => {}
                }
            }
            entries.push(entry);
        }
        entries.extend(values);
        for (mut entry, bytes) in carried {
            if let (Entry::Input { content, .. }, Some(bytes)) = (&mut entry, bytes) {
                *content = place(&bytes, entries.len(), &mut rows);
            }
            entries.push(entry);
        }
        if then == Turn::Open
            && !sim::mutated(Mutation::CompactionCloseDropped)
            && let Some((_, outcome)) = self.live.last_close()
        {
            entries.push(Entry::Close(outcome));
        }
        entries.push(Entry::Seen(seen));
        if !prompts.is_empty() {
            entries.push(Entry::Seen(prompts));
        }
        self.pending = Pending {
            entries,
            rows,
            cost: 0,
            rounds: 0,
            shifted: false,
        };
        self.send_with_index(Kind::Compaction, then, Some(index))
    }

    pub fn predict_epoch(&mut self, epoch: Option<u64>) {
        self.predicted_epoch = epoch;
    }

    fn send(&mut self, kind: Kind, then: Turn) -> Result<&Encoded, WriterError> {
        self.send_with_index(kind, then, None)
    }

    fn send_with_index(
        &mut self,
        kind: Kind,
        then: Turn,
        compaction_index: Option<ContentIndex>,
    ) -> Result<&Encoded, WriterError> {
        self.send_inner(kind, then, compaction_index, None)
    }

    fn send_inner(
        &mut self,
        kind: Kind,
        then: Turn,
        compaction_index: Option<ContentIndex>,
        restore_entries: Option<Vec<Entry>>,
    ) -> Result<&Encoded, WriterError> {
        let head = self.live.head();
        let header = Header {
            kind,
            epoch: self.predicted_epoch.unwrap_or(head.epoch),
            seq: head.next(),
            turn: self.ordinal,
        };
        let mut pending = std::mem::take(&mut self.pending);
        let mut index_valid = !pending.shifted;
        if sim::mutated(Mutation::EntryRewritten)
            && let Some(previous) = self.previous.clone()
        {
            pending.entries.insert(0, previous);
            index_valid = false;
        }
        let mut templates = Vec::new();
        for entry in &pending.entries {
            if let Entry::Template(digest) = entry
                && !templates.contains(digest)
            {
                templates.push(*digest);
            }
        }
        let gate = encode(
            self.session.key(),
            header,
            &pending.entries,
            pending.rows,
            self.codec,
        )?;
        Ok(&self
            .sending
            .insert(Sending {
                gate,
                entries: pending.entries,
                restore_entries,
                templates,
                then,
                cost: pending.cost,
                index_valid,
                compaction_index,
            })
            .gate)
    }

    pub fn claimed(&mut self, head: Head) -> Result<(), WriterError> {
        self.predicted_epoch = None;
        if let Some(sending) = &mut self.sending {
            let header = Header {
                epoch: head.epoch,
                seq: head.next(),
                ..sending.gate.header.clone()
            };
            if header != sending.gate.header {
                if header.seq != sending.gate.header.seq {
                    sending.index_valid = false;
                }
                let chunks = sending.gate.plain_chunks().to_vec();
                sending.gate = encode(
                    self.session.key(),
                    header,
                    &sending.entries,
                    chunks,
                    self.codec,
                )?;
            }
            assert_eq!(sending.gate.header.epoch, head.epoch);
            assert_eq!(sending.gate.header.seq, head.next());
        }
        self.live.claimed(head);
        Ok(())
    }

    pub fn committed(&mut self, head: Head) -> Result<Committed, WriterError> {
        self.committed_stored(head, None)
    }

    pub fn committed_stored(
        &mut self,
        head: Head,
        stored_bytes: Option<u64>,
    ) -> Result<Committed, WriterError> {
        let Some(Sending {
            gate,
            entries,
            restore_entries,
            templates,
            then,
            cost,
            index_valid,
            compaction_index,
        }) = self.sending.take()
        else {
            return Err(WriterError::NotSending);
        };
        if head.last != gate.header.seq {
            let expected = gate.header.seq;
            self.sending = Some(Sending {
                gate,
                entries,
                restore_entries,
                templates,
                then,
                cost,
                index_valid,
                compaction_index,
            });
            return Err(WriterError::Seq {
                expected,
                got: head.last,
            });
        }
        let compressed = gate.compressed();
        let decoded = Decoded {
            header: gate.header.clone(),
            entries,
            compressed,
            chunked: !gate.chunks.is_empty(),
        };
        let acked = decoded
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Input { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        self.previous = decoded.entries.last().cloned();
        let stored = stored_bytes.unwrap_or(gate.bytes.len() as u64);
        if index_valid {
            self.live.apply_stored_inner(decoded, stored, false)?;
            if let Some(index) = compaction_index {
                self.live.set_index(index);
            }
        } else {
            self.live.apply_stored_inner(decoded, stored, true)?;
        }
        self.live.claimed(head);
        self.turn = then;
        Ok(Committed {
            head,
            kind: gate.header.kind,
            acked,
            chunks: gate.into_plain_chunks(),
            compressed,
        })
    }

    pub fn cancel_sending(&mut self) -> Result<(), WriterError> {
        let Some(Sending {
            gate,
            mut entries,
            restore_entries,
            cost,
            ..
        }) = self.sending.take()
        else {
            return Err(WriterError::NotSending);
        };
        if gate.header.kind == Kind::Compaction {
            return Ok(());
        }
        if let Some(restored) = restore_entries {
            entries = restored;
        } else if gate.header.kind == Kind::Reply && matches!(entries.last(), Some(Entry::Close(_)))
        {
            entries.pop();
        }
        let rows = gate.into_plain_chunks();
        let restored_rounds = entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Output { .. }))
            .count() as u64;
        self.pending.rounds = self.pending.rounds.saturating_add(restored_rounds);
        if !sim::mutated(Mutation::AtRiskCancelDropsCost) {
            self.pending.cost = self.pending.cost.saturating_add(cost);
        }
        self.pending.entries.splice(0..0, entries);
        self.pending.rows.splice(0..0, rows);
        self.pending.shifted = true;
        Ok(())
    }

    pub fn dispatch(&mut self) -> Result<Vec<(Call, Key)>, WriterError> {
        self.idle()?;
        let Turn::Gated { seq, batch } = &self.turn else {
            return Err(WriterError::Illegal(Illegal {
                from: self.turn.state(),
                to: TurnGate::Executing,
            }));
        };
        let (seq, batch) = (*seq, batch.clone());
        self.turn.state().next(TurnGate::Executing)?;
        let epoch = self
            .live
            .gates()
            .find(seq)
            .map_or(self.live.head().epoch, |gate| gate.epoch);
        let keys = batch
            .iter()
            .map(|call| {
                (
                    *call,
                    key(
                        self.session.key(),
                        epoch,
                        self.ordinal,
                        seq,
                        call.call,
                        call.block,
                    ),
                )
            })
            .collect();
        self.turn = Turn::Executing {
            seq,
            waiting: batch,
        };
        Ok(keys)
    }

    #[must_use]
    pub fn recovery_key(&self, call: u64, block: u64) -> Option<Key> {
        let Turn::Reconciling { seq, .. } = &self.turn else {
            return None;
        };
        let gate = self.live.gates().find(*seq)?;
        Some(key(
            self.session.key(),
            gate.epoch,
            gate.turn,
            *seq,
            call,
            block,
        ))
    }

    pub fn result(
        &mut self,
        call: u64,
        block: u64,
        status: Status,
        bytes: &[u8],
    ) -> Result<(), WriterError> {
        self.awaited(call, block)?;
        let content = self.place(bytes);
        self.resulted(call, block, status, content)
    }

    pub fn reproduced(
        &mut self,
        call: u64,
        block: u64,
        status: Status,
        view: Content,
    ) -> Result<(), WriterError> {
        if !matches!(view, Content::Workspace { .. }) {
            return Err(WriterError::Unresolved(view));
        }
        self.awaited(call, block)?;
        self.resulted(call, block, status, view)
    }

    fn awaited(&mut self, call: u64, block: u64) -> Result<(), WriterError> {
        match &mut self.turn {
            Turn::Pending => {}
            Turn::Executing { waiting, .. } => {
                let Some(at) = waiting
                    .iter()
                    .position(|known| known.call == call && known.block == block)
                else {
                    return Err(WriterError::UnknownCall { call, block });
                };
                waiting.remove(at);
            }
            Turn::Reconciling { unresolved, .. } => {
                let Some(at) = unresolved.iter().position(|known| *known == (call, block)) else {
                    return Err(WriterError::UnknownCall { call, block });
                };
                unresolved.remove(at);
            }
            _ => {
                return Err(WriterError::Illegal(Illegal {
                    from: self.turn.state(),
                    to: TurnGate::Pending,
                }));
            }
        }
        Ok(())
    }

    fn resulted(
        &mut self,
        call: u64,
        block: u64,
        status: Status,
        content: Content,
    ) -> Result<(), WriterError> {
        self.pending.entries.push(Entry::Result {
            call,
            block,
            status,
            content,
        });
        let done = match &self.turn {
            Turn::Executing { waiting, .. } => waiting.is_empty(),
            Turn::Reconciling { unresolved, .. } => unresolved.is_empty(),
            _ => false,
        };
        if done {
            self.turn.state().next(TurnGate::Pending)?;
            self.turn = Turn::Pending;
        }
        Ok(())
    }

    pub fn published(&mut self) -> Result<(), WriterError> {
        self.idle()?;
        self.turn.state().next(TurnGate::Closed)?;
        self.turn = Turn::Open;
        self.ordinal += 1;
        Ok(())
    }
}

fn opened(live: &LiveContext, open: &[(u64, u64, u64)]) -> Turn {
    match (live.gates().last(), open.first()) {
        (_, Some((seq, _, _))) => Turn::Reconciling {
            seq: *seq,
            unresolved: open
                .iter()
                .map(|(_, call, block)| (*call, *block))
                .collect(),
        },
        (Some(gate), None) if gate.kind != Kind::Reply && gate.kind != Kind::Compaction => {
            Turn::Pending
        }
        (Some(gate), None) if gate.kind == Kind::Compaction && retains_turn(live) => Turn::Pending,
        _ => Turn::Open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_sending_restores_pending_and_allows_retry() {
        let session = Session::new("dst-cancel-sending");
        let mut writer = Writer::new(
            session,
            LiveContext::default(),
            Codec::Plain,
            AtRisk::default(),
        );
        writer
            .claimed(Head {
                epoch: 1,
                last: 0,
                root: 0,
                deferred_base: 0,
            })
            .unwrap();
        let prompt = b"hello world";
        writer
            .input(InputClass::Prompt, [1u8; ID_BYTES], prompt)
            .unwrap();
        writer.reply(Outcome::Completed).unwrap();
        assert!(writer.sending().is_some());
        assert!(matches!(
            writer.reply(Outcome::Completed),
            Err(WriterError::Sending)
        ));

        writer.cancel_sending().unwrap();
        assert!(writer.sending().is_none());
        assert!(!writer.pending().is_empty());
        assert!(!matches!(writer.pending().last(), Some(Entry::Close(_))));

        let encoded = writer.reply(Outcome::Completed).unwrap();
        assert_eq!(encoded.header.seq, 1);
        let head = Head {
            epoch: 1,
            last: 1,
            root: 0,
            deferred_base: 0,
        };
        writer.committed(head).unwrap();
        assert_eq!(writer.live().head().last, 1);
    }

    #[test]
    fn reconciling_allows_direct_reply_on_cancel_or_failure() {
        assert!(TurnGate::Reconciling.next(TurnGate::Replied).is_ok());
        assert!(TurnGate::Reconciling.next(TurnGate::Pending).is_ok());
    }
}
