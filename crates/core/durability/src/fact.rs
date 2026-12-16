use std::{
    fmt, mem,
    ops::Range,
    sync::{Arc, OnceLock},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::value::RawValue;

use nanocode_sys::base64::STANDARD_NO_PAD;

use crate::{BlobKey, StoreError};

pub const DIGEST_BYTES: usize = nanocode_digest::BLAKE3_OUTPUT_BYTES;

pub const VALUE_INLINE_BYTES: usize = crate::payload::INLINE_BYTES;

pub const PENDING_AFTER: &str = "accepted_after_model_call_index";

pub const COMPLETION_REQUEST_PREFIX: &str = "subagent-completion:";

pub const MOVED: &str = "moved";

#[must_use]
pub fn pending_after(metadata: &RawValue) -> Option<u64> {
    #[derive(Deserialize)]
    struct Pending {
        accepted_after_model_call_index: Option<u64>,
    }
    serde_json::from_str::<Pending>(metadata.get())
        .ok()?
        .accepted_after_model_call_index
}

#[must_use]
pub fn moved_after(metadata: &RawValue) -> Option<u64> {
    #[derive(Deserialize)]
    struct Moved {
        accepted_after_model_call_index: Option<u64>,
        #[serde(default)]
        moved: bool,
    }
    let moved = serde_json::from_str::<Moved>(metadata.get()).ok()?;
    moved
        .moved
        .then_some(moved.accepted_after_model_call_index?)
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Digest([u8; DIGEST_BYTES]);

impl Digest {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(*nanocode_digest::blake3(bytes).as_bytes())
    }

    #[must_use]
    pub const fn from_bytes(bytes: [u8; DIGEST_BYTES]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; DIGEST_BYTES] {
        &self.0
    }

    #[must_use]
    pub fn key(&self) -> BlobKey {
        BlobKey::from_hash(&nanocode_digest::Hash::from_bytes(self.0))
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD_NO_PAD.encode(self.0))
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        let bytes = STANDARD_NO_PAD
            .decode(text.as_bytes())
            .map_err(|error| serde::de::Error::custom(format!("digest is not base64: {error}")))?;
        let bytes: [u8; DIGEST_BYTES] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            serde::de::Error::custom(format!(
                "digest has {} bytes, not {DIGEST_BYTES}",
                bytes.len()
            ))
        })?;
        Ok(Self(bytes))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct BlobRef(u32);

impl BlobRef {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn from_index(index: u32) -> Self {
        Self(index)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Value {
    Inline(Box<RawValue>),
    Blob(BlobRef),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BlockRef {
    pub model_out: u64,
    pub block: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Prompt,
    Steer { message_id: Option<String> },
    Edit { edit_id: String },
    Harness,
    AgentMessage(Box<AgentMessageInput>),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentMessageInput {
    pub from: String,
    pub message_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Cancelled,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Cancelling,
    Interrupted {
        note: String,
    },
    Retrying {
        attempts: u64,
        error: String,
        kind: String,
        retry_at: u64,
    },
    Finished {
        last: u64,
        outcome: Outcome,
        result: Box<RawValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Base<V> {
    pub state: String,
    pub revision: u64,
    pub checkpoint: V,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Input<V> {
    pub turn: String,
    pub kind: InputKind,
    pub value: V,
    pub metadata: V,
    pub hand: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentRef {
    Record {
        key: String,
        bytes: u64,
        digest: Digest,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelOut<V> {
    pub turn: String,
    pub response: V,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ContentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_event_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_output_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replayed: bool,
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentTarget<V> {
    ToolUse(BlockRef),
    Nested { parent: String, input: V },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Intent<V> {
    pub turn: Option<String>,
    pub call_id: String,
    pub tool: String,
    pub target: IntentTarget<V>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cell: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EffectResult<V> {
    pub call_id: String,
    pub output: V,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_result: Option<std::sync::Arc<RawValue>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision<D> {
    Time { unix_millis: u64 },
    Id { id: String },
    Route { model: String },
    Host { key: String, value: Box<RawValue> },
    Backend(D),
}

/// A marker fact a writer may emit only once a released build reads it.
pub struct MarkerFormat {
    pub family: &'static str,
    pub version: u8,
    /// The first released build that reads it, or None while unreleased.
    pub release: Option<&'static str>,
    /// Whether writers emit it by default.
    pub written: bool,
}

/// The gated marker facts, in the order docs/FORMATS.md and formats.txt list them.
pub const MARKER_FORMATS: [MarkerFormat; 2] = [
    MarkerFormat {
        family: "context_notice",
        version: 1,
        release: None,
        written: false,
    },
    MarkerFormat {
        family: "run_config",
        version: 1,
        release: None,
        written: false,
    },
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Marker {
    Status {
        turn: String,
        status: TurnStatus,
    },
    Recovery {
        turn: String,
        attempt: u64,
        at: Option<u64>,
    },
    Fence {
        owner: String,
    },
    Floor {
        seq: u64,
    },
    Wake {
        key: String,
        generation: u64,
        armed: bool,
    },
    Hold {
        key: String,
        held: bool,
    },
    ContextNotice {
        turn: String,
        role: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_model_call_index: Option<u64>,
    },
    RunConfig {
        turn: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orchestration: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        websocket_url: Option<String>,
    },
    Blob {
        digest: Digest,
        bytes: u64,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fact<V, D> {
    Base(Base<V>),
    Input(Input<V>),
    ModelOut(ModelOut<V>),
    Intent(Intent<V>),
    EffectResult(EffectResult<V>),
    Decision(Decision<D>),
    Marker(Marker),
}

pub type StoredFact = Fact<Value, Box<RawValue>>;

pub type OwnedFact<D> = Fact<Box<RawValue>, D>;

pub type Seen<'a, D> = Fact<&'a RawValue, &'a D>;

impl<V, D> Fact<V, D> {
    pub fn try_map<'a, W, E, X>(
        &'a self,
        mut value: impl FnMut(&'a V) -> Result<W, X>,
        decision: impl FnOnce(&'a D) -> Result<E, X>,
    ) -> Result<Fact<W, E>, X> {
        Ok(match self {
            Self::Base(base) => Fact::Base(Base {
                state: base.state.clone(),
                revision: base.revision,
                checkpoint: value(&base.checkpoint)?,
            }),
            Self::Input(input) => Fact::Input(Input {
                turn: input.turn.clone(),
                kind: input.kind.clone(),
                value: value(&input.value)?,
                metadata: value(&input.metadata)?,
                hand: input.hand.clone(),
                first: input.first,
                session_id: input.session_id.clone(),
                item_id: input.item_id.clone(),
            }),
            Self::ModelOut(out) => Fact::ModelOut(ModelOut {
                turn: out.turn.clone(),
                response: value(&out.response)?,
                content: if crate::sim::mutated(crate::sim::Mutation::ContentRefDropped) {
                    None
                } else {
                    out.content.clone()
                },
                duration_ns: out.duration_ns,
                attempt: out.attempt.clone(),
                time_to_first_event_ns: out.time_to_first_event_ns,
                time_to_first_output_ns: out.time_to_first_output_ns,
                replayed: out.replayed,
            }),
            Self::Intent(intent) => Fact::Intent(Intent {
                turn: intent.turn.clone(),
                call_id: intent.call_id.clone(),
                tool: intent.tool.clone(),
                target: match &intent.target {
                    IntentTarget::ToolUse(block) => IntentTarget::ToolUse(*block),
                    IntentTarget::Nested { parent, input } => IntentTarget::Nested {
                        parent: parent.clone(),
                        input: value(input)?,
                    },
                },
                cell: intent.cell,
            }),
            Self::EffectResult(result) => Fact::EffectResult(EffectResult {
                call_id: result.call_id.clone(),
                output: value(&result.output)?,
                duration_ns: result.duration_ns,
                status: result.status.clone(),
                tool: result.tool.clone(),
                structured_result: result.structured_result.clone(),
            }),
            Self::Decision(chosen) => Fact::Decision(match chosen {
                Decision::Time { unix_millis } => Decision::Time {
                    unix_millis: *unix_millis,
                },
                Decision::Id { id } => Decision::Id { id: id.clone() },
                Decision::Route { model } => Decision::Route {
                    model: model.clone(),
                },
                Decision::Host { key, value } => Decision::Host {
                    key: key.clone(),
                    value: value.clone(),
                },
                Decision::Backend(backend) => Decision::Backend(decision(backend)?),
            }),
            Self::Marker(marker) => Fact::Marker(marker.clone()),
        })
    }
}

impl<D> OwnedFact<D> {
    #[must_use]
    pub fn seen(&self) -> Seen<'_, D> {
        let seen: Result<Seen<'_, D>, std::convert::Infallible> =
            self.try_map(|value| Ok(&**value), Ok);
        match seen {
            Ok(seen) => seen,
            Err(never) => match never {},
        }
    }
}

#[derive(Debug)]
pub enum FoldError {
    Rejected { seq: u64, reason: String },
    Decode { seq: u64, reason: String },
    UnknownBlob { seq: u64, blob: BlobRef },
    MissingBlob { digest: Digest },
    CorruptBlob { digest: Digest },
    OutOfOrder { seq: u64, after: u64 },
    Encode(String),
    Sink(StoreError),
}

impl std::fmt::Display for FoldError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected { seq, reason } => {
                write!(formatter, "fact {seq} does not fold: {reason}")
            }
            Self::Decode { seq, reason } => write!(formatter, "fact {seq} is invalid: {reason}"),
            Self::UnknownBlob { seq, blob } => write!(
                formatter,
                "fact {seq} names blob {} that the log never interned",
                blob.index()
            ),
            Self::MissingBlob { digest } => {
                write!(formatter, "blob {} is missing", digest.key())
            }
            Self::CorruptBlob { digest } => {
                write!(
                    formatter,
                    "blob {} does not hold the value its digest names",
                    digest.key()
                )
            }
            Self::OutOfOrder { seq, after } => {
                write!(formatter, "fact {seq} arrived after fact {after}")
            }
            Self::Encode(reason) => {
                write!(formatter, "fact or folded state does not encode: {reason}")
            }
            Self::Sink(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for FoldError {}

impl From<FoldError> for StoreError {
    fn from(error: FoldError) -> Self {
        match error {
            FoldError::Sink(error) => error,
            FoldError::Encode(reason) => Self::NotCommitted(reason),
            other => Self::Backend(other.to_string()),
        }
    }
}

pub trait DurableFold: Default + Serialize + DeserializeOwned {
    const FAMILY: &'static str;
    const FORMAT: u32;
    type Decision: Serialize + DeserializeOwned;

    fn apply(&mut self, seq: u64, fact: Seen<'_, Self::Decision>) -> Result<(), FoldError>;

    fn request(&self) -> Result<Vec<u8>, FoldError>;

    fn pack(&self) -> Result<Option<Vec<u8>>, FoldError> {
        Ok(None)
    }

    fn unpack(seq: u64, _packed: &[u8]) -> Result<Self, FoldError> {
        Err(FoldError::Decode {
            seq,
            reason: format!("a {} fold keeps no packed state", Self::FAMILY),
        })
    }

    fn unpack_from(seq: u64, packed: &mut dyn PackRead) -> Result<Self, FoldError> {
        let bytes = packed.read_vec(packed.remaining())?;
        Self::unpack(seq, &bytes)
    }

    fn prepare_replay(&mut self, _facts: &[(u64, StoredFact)]) {}

    fn finish_replay(&mut self) {}
}

pub trait FactSink {
    fn next(&self) -> u64;

    fn put_blob(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError>;

    fn put_interned(&mut self, _digest: &Digest, _json: &RawValue) -> Result<(), FoldError> {
        Ok(())
    }

    fn append(&mut self, fact: StoredFact) -> Result<u64, FoldError>;

    fn cache_due(&self) -> bool {
        false
    }

    fn cache(&mut self, _snapshot: &Snapshot) -> Result<Vec<(u64, StoredFact)>, FoldError> {
        Ok(Vec::new())
    }

    fn values(&self) -> Option<&Values> {
        None
    }
}

const VALUES_PAGE: usize = 512;

#[derive(Default)]
pub struct Values {
    pages: Vec<Arc<[Digest]>>,
    tail: Vec<Digest>,
    known: OnceLock<Known>,
}

#[derive(Default)]
struct Known {
    slots: Vec<u32>,
    held: usize,
}

impl Known {
    fn built(values: &Values) -> Self {
        let mut known = Self::default();
        known.rebuild(values, values.len());
        known
    }

    fn rebuild(&mut self, values: &Values, through: usize) {
        self.slots = vec![0; (through * 2).max(64).next_power_of_two()];
        self.held = 0;
        for (index, digest) in values.iter().take(through).enumerate() {
            self.place(digest, blob_index(index), values);
        }
    }

    fn find(&self, digest: &Digest, values: &Values) -> Result<usize, usize> {
        let mask = self.slots.len() - 1;
        let mut at = slot_hash(digest) & mask;
        loop {
            match self.slots[at] {
                0 => return Err(at),
                held if values.digest(BlobRef(held - 1)) == Some(digest) => return Ok(at),
                _ => at = (at + 1) & mask,
            }
        }
    }

    fn place(&mut self, digest: &Digest, index: u32, values: &Values) {
        match self.find(digest, values) {
            Ok(at) => self.slots[at] = index + 1,
            Err(at) => {
                self.slots[at] = index + 1;
                self.held += 1;
            }
        }
    }

    fn insert(&mut self, digest: &Digest, index: u32, values: &Values) {
        if (self.held + 1) * 4 > self.slots.len() * 3 {
            self.rebuild(values, index as usize);
        }
        self.place(digest, index, values);
    }

    fn get(&self, digest: &Digest, values: &Values) -> Option<BlobRef> {
        let at = self.find(digest, values).ok()?;
        Some(BlobRef(self.slots[at] - 1))
    }
}

fn slot_hash(digest: &Digest) -> usize {
    let mut head = [0; 8];
    head.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(head) as usize
}

impl Clone for Values {
    fn clone(&self) -> Self {
        Self {
            pages: self.pages.clone(),
            tail: self.tail.clone(),
            known: OnceLock::new(),
        }
    }
}

impl fmt::Debug for Values {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl Serialize for Values {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for Values {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Digest>::deserialize(deserializer).map(Self::of)
    }
}

impl FromIterator<Digest> for Values {
    fn from_iter<I: IntoIterator<Item = Digest>>(digests: I) -> Self {
        let mut values = Self::default();
        for digest in digests {
            values.push(digest);
        }
        values
    }
}

impl Values {
    #[must_use]
    pub fn of(digests: Vec<Digest>) -> Self {
        digests.into_iter().collect()
    }

    #[must_use]
    pub fn digest(&self, blob: BlobRef) -> Option<&Digest> {
        let index = blob.0 as usize;
        let sealed = self.pages.len() * VALUES_PAGE;
        match self.pages.get(index / VALUES_PAGE) {
            Some(page) => page.get(index % VALUES_PAGE),
            None => self.tail.get(index - sealed),
        }
    }

    #[must_use]
    pub fn blob(&self, digest: &Digest) -> Option<BlobRef> {
        self.known
            .get_or_init(|| Known::built(self))
            .get(digest, self)
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.pages.len() * VALUES_PAGE + self.tail.len()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Digest> + '_ {
        self.pages
            .iter()
            .flat_map(|page| page.iter())
            .chain(&self.tail)
    }

    pub fn range(&self, range: Range<usize>) -> impl Iterator<Item = &Digest> + '_ {
        range.map_while(|index| self.digest(BlobRef(blob_index(index))))
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.tail.is_empty()
    }

    pub fn caught_up(&mut self, seq: u64, log: &Self) -> Result<(), FoldError> {
        let held = self.len();
        let last = held.checked_sub(1).map(|last| BlobRef(blob_index(last)));
        if log.len() < held || last.is_some_and(|last| log.digest(last) != self.digest(last)) {
            return Err(FoldError::Decode {
                seq,
                reason: format!(
                    "a fold of {held} blobs is not a prefix of the log's {}",
                    log.len()
                ),
            });
        }
        for digest in log.range(held..log.len()) {
            self.intern(*digest);
        }
        Ok(())
    }

    fn push(&mut self, digest: Digest) {
        if self.tail.capacity() == 0 {
            self.tail.reserve_exact(VALUES_PAGE);
        }
        self.tail.push(digest);
        if self.tail.len() == VALUES_PAGE {
            self.pages.push(Arc::from(mem::take(&mut self.tail)));
        }
    }

    fn intern(&mut self, digest: Digest) -> (BlobRef, bool) {
        if let Some(blob) = self.blob(&digest) {
            return (blob, false);
        }
        let blob = BlobRef(blob_index(self.len()));
        let mut known = self.known.take().unwrap_or_default();
        self.push(digest);
        known.insert(&digest, blob.0, self);
        self.known = OnceLock::from(known);
        (blob, true)
    }

    pub fn observe(&mut self, seq: u64, fact: &StoredFact) -> Result<(), FoldError> {
        if let Fact::Marker(Marker::Blob { digest, .. }) = fact {
            let (_, fresh) = self.intern(*digest);
            if !fresh {
                return Err(FoldError::Decode {
                    seq,
                    reason: format!("blob {} is interned twice", digest.key()),
                });
            }
        }
        Ok(())
    }
}

fn blob_index(index: usize) -> u32 {
    u32::try_from(index).expect("a log interns fewer blobs than u32 counts")
}

pub fn referenced<'a>(facts: impl IntoIterator<Item = &'a StoredFact>) -> Vec<Digest> {
    facts
        .into_iter()
        .filter_map(|fact| match fact {
            Fact::Marker(Marker::Blob { digest, .. }) => Some(*digest),
            _ => None,
        })
        .collect()
}

pub trait PackSource: Send + Sync {
    fn packed_len(&self) -> u64;

    fn pack_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError>;

    fn reader(&self) -> Result<Box<dyn PackRead + '_>, FoldError> {
        let mut bytes = Vec::with_capacity(usize::try_from(self.packed_len()).unwrap_or(0));
        self.pack_into(&mut |chunk| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(Box::new(OwnedRead { bytes, at: 0 }))
    }

    fn split(&self) -> Result<Option<Split>, FoldError> {
        Ok(None)
    }
}

pub trait SectionSource: Send + Sync {
    fn section_len(&self) -> u64;

    fn appended_from(&self) -> Option<u64> {
        None
    }

    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        self.appended_from()
            .map(|start| vec![(start, None)])
            .unwrap_or_default()
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError>;
}

impl SectionSource for Vec<u8> {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        write(self)
    }
}

impl SectionSource for std::sync::Arc<[u8]> {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        write(self)
    }
}

impl SectionSource for nanocode_sync::SectionBytes {
    fn section_len(&self) -> u64 {
        self.len() as u64
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        match self {
            Self::Whole(bytes) => write(bytes),
            Self::Paged(pages) => pages.each(write, || {
                FoldError::Encode("a paged snapshot section lost a page".to_owned())
            }),
        }
    }
}

#[derive(Clone, Default)]
pub struct Split {
    pub head: Vec<u8>,
    pub sections: Vec<(u8, std::sync::Arc<dyn SectionSource>)>,
}

pub trait PackRead {
    fn remaining(&self) -> u64;

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError>;

    fn section(&self, _kind: u8) -> Option<nanocode_sync::SectionBytes> {
        None
    }

    fn read_vec(&mut self, len: u64) -> Result<Vec<u8>, FoldError> {
        if len > self.remaining() {
            return Err(FoldError::Encode(format!(
                "a packed read of {len} bytes passes the {} left",
                self.remaining()
            )));
        }
        let mut out = vec![0; usize::try_from(len).unwrap_or(usize::MAX)];
        self.read_exact(&mut out)?;
        Ok(out)
    }
}

impl PackRead for &[u8] {
    fn remaining(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError> {
        let Some((now, rest)) = self.split_at_checked(out.len()) else {
            return Err(FoldError::Encode(format!(
                "a packed read of {} bytes passes the {} left",
                out.len(),
                self.len()
            )));
        };
        out.copy_from_slice(now);
        *self = rest;
        Ok(())
    }
}

struct OwnedRead {
    bytes: Vec<u8>,
    at: usize,
}

impl PackRead for OwnedRead {
    fn remaining(&self) -> u64 {
        (self.bytes.len() - self.at) as u64
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError> {
        let mut rest = &self.bytes[self.at..];
        rest.read_exact(out)?;
        self.at += out.len();
        Ok(())
    }
}

#[derive(Clone)]
pub enum Packed {
    Bytes(Vec<u8>),
    Deferred(std::sync::Arc<dyn PackSource>),
}

impl Packed {
    #[must_use]
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes.len() as u64,
            Self::Deferred(source) => source.packed_len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn write_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        match self {
            Self::Bytes(bytes) => write(bytes),
            Self::Deferred(source) => {
                let mut written = 0_u64;
                source.pack_into(&mut |bytes| {
                    written += bytes.len() as u64;
                    write(bytes)
                })?;
                if written != source.packed_len() {
                    return Err(FoldError::Encode(format!(
                        "a deferred pack wrote {written} bytes of the {} it measured",
                        source.packed_len()
                    )));
                }
                Ok(())
            }
        }
    }

    pub fn into_bytes(self) -> Result<Vec<u8>, FoldError> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            Self::Deferred(_) => {
                let mut bytes = Vec::with_capacity(usize::try_from(self.len()).unwrap_or(0));
                self.write_into(&mut |chunk| {
                    bytes.extend_from_slice(chunk);
                    Ok(())
                })?;
                Ok(bytes)
            }
        }
    }
}

impl std::fmt::Debug for Packed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => formatter.debug_tuple("Bytes").field(&bytes.len()).finish(),
            Self::Deferred(source) => formatter
                .debug_tuple("Deferred")
                .field(&source.packed_len())
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub family: String,
    pub format: u32,
    pub seq: u64,
    pub applied: u64,
    pub values: Values,
    pub state: Box<RawValue>,
    #[serde(skip)]
    pub packed: Option<Packed>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Start {
    Empty,
    Snapshot { seq: u64 },
    Replayed { stale: Option<u32> },
}

#[derive(Debug)]
pub enum Divergence {
    State {
        seq: u64,
        live: String,
        folded: String,
    },
    Request {
        seq: u64,
        live: Vec<u8>,
        folded: Vec<u8>,
    },
}

impl std::fmt::Display for Divergence {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::State { seq, .. } => write!(
                formatter,
                "live state at fact {seq} differs from the fold of its log"
            ),
            Self::Request { seq, .. } => write!(
                formatter,
                "live next request at fact {seq} differs from the one the fold of its log builds"
            ),
        }
    }
}

pub struct Folded<F: DurableFold> {
    state: F,
    seq: u64,
    applied: u64,
    values: Values,
}

impl<F: DurableFold> Default for Folded<F> {
    fn default() -> Self {
        Self {
            state: F::default(),
            seq: 0,
            applied: 0,
            values: Values::default(),
        }
    }
}

impl<F: DurableFold + Clone> Clone for Folded<F> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
        }
    }
}

impl<F: DurableFold> Folded<F> {
    #[must_use]
    pub const fn state(&self) -> &F {
        &self.state
    }

    pub const fn state_mut(&mut self) -> &mut F {
        &mut self.state
    }

    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    #[must_use]
    pub const fn values(&self) -> &Values {
        &self.values
    }

    pub fn request(&self) -> Result<Vec<u8>, FoldError> {
        self.state.request()
    }

    #[must_use]
    pub fn over(values: Values) -> Self {
        let folded = Self {
            state: F::default(),
            seq: 0,
            applied: 0,
            values,
        };
        assert_eq!(
            folded.seq, 0,
            "a fold over a log's blobs starts before every fact"
        );
        assert_eq!(
            folded.applied, 0,
            "a fold over a log's blobs has applied no fact"
        );
        folded
    }

    #[must_use]
    pub fn indexed_through(mut self, head: u64, values: &Values) -> Result<Self, FoldError> {
        assert!(
            head >= self.seq,
            "a log's values reach at or past every fact the fold has seen"
        );
        self.values.caught_up(head, values)?;
        self.seq = head;
        Ok(self)
    }

    pub fn seen_through(mut self, head: u64) -> Self {
        assert!(
            head >= self.seq,
            "a replay's head is at or past every fact it returned"
        );
        self.seq = head;
        self
    }

    pub fn open<'b>(
        snapshot: Option<Snapshot>,
        facts: impl IntoIterator<Item = (u64, StoredFact)>,
        blob: impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
    ) -> Result<(Self, Start), FoldError> {
        let (mut folded, mut start) = Self::start(snapshot)?;
        let facts: Vec<(u64, StoredFact)> = facts.into_iter().collect();
        folded.state.prepare_replay(&facts);
        let outcome = (|| {
            for (seq, fact) in &facts {
                if *seq <= folded.seq && matches!(start, Start::Snapshot { .. }) {
                    continue;
                }
                folded.replay(*seq, fact, &blob)?;
                if start == Start::Empty {
                    start = Start::Replayed { stale: None };
                }
            }
            Ok(())
        })();
        folded.state.finish_replay();
        outcome?;
        Ok((folded, start))
    }

    pub(crate) fn prepare_replay(&mut self, facts: &[(u64, StoredFact)]) {
        self.state.prepare_replay(facts);
    }

    pub(crate) fn finish_replay(&mut self) {
        self.state.finish_replay();
    }

    fn start(snapshot: Option<Snapshot>) -> Result<(Self, Start), FoldError> {
        let Some(snapshot) = snapshot else {
            return Ok((Self::default(), Start::Empty));
        };
        if snapshot.family != F::FAMILY || snapshot.format != F::FORMAT {
            let stale = Some(snapshot.format);
            return Ok((Self::default(), Start::Replayed { stale }));
        }
        let state = match snapshot.packed {
            Some(Packed::Bytes(packed)) => F::unpack(snapshot.seq, &packed)?,
            Some(Packed::Deferred(source)) => {
                let mut reader = source.reader()?;
                let state = F::unpack_from(snapshot.seq, &mut *reader)?;
                if reader.remaining() != 0 {
                    return Err(FoldError::Decode {
                        seq: snapshot.seq,
                        reason: format!(
                            "a packed {} fold leaves {} bytes unread",
                            F::FAMILY,
                            reader.remaining()
                        ),
                    });
                }
                state
            }
            None => {
                serde_json::from_str(snapshot.state.get()).map_err(|error| FoldError::Decode {
                    seq: snapshot.seq,
                    reason: format!("snapshot does not decode: {error}"),
                })?
            }
        };
        let values = snapshot.values;
        let seq = snapshot.seq;
        let applied = snapshot.applied;
        let folded = Self {
            state,
            seq,
            applied,
            values,
        };
        Ok((folded, Start::Snapshot { seq }))
    }

    pub(crate) fn replay<'b>(
        &mut self,
        seq: u64,
        fact: &StoredFact,
        blob: &impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
    ) -> Result<(), FoldError> {
        if seq <= self.seq {
            return Err(FoldError::OutOfOrder {
                seq,
                after: self.seq,
            });
        }
        self.values.observe(seq, fact)?;
        self.seq = seq;
        if matches!(fact, Fact::Marker(Marker::Blob { .. })) {
            return Ok(());
        }
        let values = &self.values;
        let decoded: Fact<&RawValue, F::Decision> = fact.try_map(
            |value| match value {
                Value::Inline(json) => Ok(&**json),
                Value::Blob(reference) => {
                    let digest = values.digest(*reference).ok_or(FoldError::UnknownBlob {
                        seq,
                        blob: *reference,
                    })?;
                    blob(digest)
                }
            },
            |decision| {
                serde_json::from_str(decision.get()).map_err(|error| FoldError::Decode {
                    seq,
                    reason: format!("{} decision does not decode: {error}", F::FAMILY),
                })
            },
        )?;
        let seen: Result<Seen<'_, F::Decision>, std::convert::Infallible> =
            decoded.try_map(|value| Ok(*value), Ok);
        match seen {
            Ok(seen) => self.fold(seq, seen),
            Err(never) => match never {},
        }
    }

    fn fold(&mut self, seq: u64, fact: Seen<'_, F::Decision>) -> Result<(), FoldError> {
        if matches!(fact, Fact::Base(_)) && self.applied > 0 {
            return Err(FoldError::Decode {
                seq,
                reason: format!("a base follows {} folded facts", self.applied),
            });
        }
        self.state.apply(seq, fact)?;
        self.applied += 1;
        Ok(())
    }

    #[must_use]
    pub const fn applied(&self) -> u64 {
        self.applied
    }

    pub fn commit(
        mut self,
        sink: &mut impl FactSink,
        fact: &OwnedFact<F::Decision>,
    ) -> Result<(Self, u64), FoldError> {
        let next = sink.next();
        assert!(
            next > self.seq,
            "a sink hands out sequence numbers past the fold"
        );
        let mut fresh: Vec<(Digest, &RawValue)> = Vec::new();
        let mut interned: Vec<(Digest, &RawValue)> = Vec::new();
        let values = &mut self.values;
        let stored: StoredFact = fact.try_map(
            |json| {
                if json.get().len() < VALUE_INLINE_BYTES {
                    return Ok(Value::Inline(json.clone()));
                }
                let digest = Digest::of(json.get().as_bytes());
                let (blob, new) = values.intern(digest);
                if new {
                    fresh.push((digest, &**json));
                } else {
                    interned.push((digest, &**json));
                }
                Ok(Value::Blob(blob))
            },
            |decision| {
                serde_json::value::to_raw_value(decision)
                    .map_err(|error| FoldError::Encode(error.to_string()))
            },
        )?;
        let seq = next + fresh.len() as u64;
        assert!(
            !matches!(fact, Fact::Base(_)) || self.applied == 0,
            "a base is committed before any other fact"
        );
        self.fold(seq, fact.seen())?;
        for (digest, json) in &fresh {
            sink.put_blob(digest, json)?;
            let marker = Fact::Marker(Marker::Blob {
                digest: *digest,
                bytes: json.get().len() as u64,
            });
            sink.append(marker)?;
        }
        for (digest, json) in &interned {
            sink.put_interned(digest, json)?;
        }
        let written = sink.append(stored)?;
        assert_eq!(
            written, seq,
            "the sink appended the fact where it said it would"
        );
        self.seq = written;
        Ok((self, written))
    }

    pub fn cache(mut self, sink: &mut impl FactSink) -> Result<Self, FoldError> {
        for (seq, fact) in sink.cache(&self.snapshot()?)? {
            assert!(
                matches!(fact, Fact::Marker(Marker::Blob { .. })),
                "a cached fold appends only the marker of its own blob"
            );
            assert!(seq > self.seq, "a cached fold's marker follows the fold");
            self.values.observe(seq, &fact)?;
            self.seq = seq;
        }
        Ok(self)
    }

    pub fn snapshot(&self) -> Result<Snapshot, FoldError> {
        let state = serde_json::value::to_raw_value(&self.state)
            .map_err(|error| FoldError::Encode(error.to_string()))?;
        Ok(Snapshot {
            family: F::FAMILY.to_owned(),
            format: F::FORMAT,
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
            state,
            packed: None,
        })
    }

    pub fn packed(&self) -> Result<Snapshot, FoldError> {
        let Some(packed) = self.state.pack()? else {
            return self.snapshot();
        };
        assert!(!packed.is_empty(), "a packed fold holds its bytes");
        Ok(Snapshot {
            family: F::FAMILY.to_owned(),
            format: F::FORMAT,
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
            state: RawValue::NULL.to_owned(),
            packed: Some(Packed::Bytes(packed)),
        })
    }

    #[must_use]
    pub fn packed_by(&self, source: std::sync::Arc<dyn PackSource>) -> Snapshot {
        Snapshot {
            family: F::FAMILY.to_owned(),
            format: F::FORMAT,
            seq: self.seq,
            applied: self.applied,
            values: self.values.clone(),
            state: RawValue::NULL.to_owned(),
            packed: Some(Packed::Deferred(source)),
        }
    }

    pub fn diverges<'b>(
        &self,
        facts: impl IntoIterator<Item = (u64, StoredFact)>,
        blob: impl Fn(&Digest) -> Result<&'b RawValue, FoldError>,
    ) -> Result<Option<Divergence>, FoldError> {
        let (folded, _) = Self::open(None, facts, blob)?;
        let live = serde_json::to_string(&self.state)
            .map_err(|error| FoldError::Encode(error.to_string()))?;
        let again = serde_json::to_string(&folded.state)
            .map_err(|error| FoldError::Encode(error.to_string()))?;
        if live != again {
            return Ok(Some(Divergence::State {
                seq: self.seq,
                live,
                folded: again,
            }));
        }
        let (live, again) = (self.request()?, folded.request()?);
        Ok((live != again).then_some(Divergence::Request {
            seq: self.seq,
            live,
            folded: again,
        }))
    }
}
