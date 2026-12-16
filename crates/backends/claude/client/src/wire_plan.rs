use std::{
    collections::VecDeque,
    sync::{Arc, OnceLock, Weak},
};

use nanocode_bytes::Bytes;
use nanocode_sync::{SharedStr, Stream, stream};
use serde_json::{Value, value::RawValue};

use crate::{ClaudeError, ClaudeToolSpec, transport::layer::BoxFuture, wire_cache::Encoded};

pub(crate) enum Raw {
    System(Arc<Encoded<Arc<Value>>>),
    Tools(Arc<Encoded<Vec<ClaudeToolSpec>>>),
    Owned(Box<RawValue>),
}

impl Raw {
    pub(crate) fn digest(&self) -> Option<nanocode_digest::Hash> {
        match self {
            Self::System(encoded) => Some(encoded.digest),
            Self::Tools(encoded) => Some(encoded.digest),
            Self::Owned(_) => None,
        }
    }

    fn get(&self) -> &str {
        match self {
            Self::System(encoded) => encoded.raw.get(),
            Self::Tools(encoded) => encoded.raw.get(),
            Self::Owned(raw) => raw.get(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Literal,
    System,
    Tools,
    Message,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
    pub start: u32,
    pub end: u32,
    pub with: &'static str,
}

#[derive(Clone, Debug)]
enum Resident {
    Held(Arc<str>),
    Cached(Weak<str>),
}

#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct PlannedMessage {
    key: Arc<str>,
    resident: Resident,
    original: u32,
    splices: Arc<[Splice]>,
    length: u32,
}

#[doc(hidden)]
#[must_use]
pub fn spliced(json: &str, splices: &[Splice]) -> String {
    let removed = splices
        .iter()
        .map(|splice| (splice.end - splice.start) as usize)
        .sum::<usize>();
    let added = splices
        .iter()
        .map(|splice| splice.with.len())
        .sum::<usize>();
    let mut written = String::with_capacity(json.len() - removed + added);
    let mut from = 0;
    for splice in splices {
        assert!(
            from <= splice.start as usize,
            "a message's splices are sorted"
        );
        written.push_str(&json[from..splice.start as usize]);
        written.push_str(splice.with);
        from = splice.end as usize;
    }
    written.push_str(&json[from..]);
    assert_eq!(
        written.len(),
        json.len() - removed + added,
        "a spliced message has its length"
    );
    written
}

impl PlannedMessage {
    #[must_use]
    pub fn held(key: Arc<str>, owner: Arc<str>, original: u32, splices: Arc<[Splice]>) -> Self {
        assert_eq!(
            owner.len(),
            original as usize,
            "a held message has its indexed length"
        );
        Self::new(key, Resident::Held(owner), original, splices)
    }

    #[must_use]
    pub fn cached(key: Arc<str>, owner: Weak<str>, original: u32, splices: Arc<[Splice]>) -> Self {
        Self::new(key, Resident::Cached(owner), original, splices)
    }

    fn new(key: Arc<str>, resident: Resident, original: u32, splices: Arc<[Splice]>) -> Self {
        let mut from = 0;
        let mut length = u64::from(original);
        for splice in splices.iter() {
            assert!(from <= splice.start, "a message's splices are sorted");
            assert!(splice.start <= splice.end, "a splice is a range");
            assert!(splice.end <= original, "a splice lies inside its message");
            from = splice.end;
            length = length - u64::from(splice.end - splice.start) + splice.with.len() as u64;
        }
        let length = u32::try_from(length).expect("a spliced message stays within u32 bytes");
        assert!(length > 0, "a planned message has bytes");
        Self {
            key,
            resident,
            original,
            splices,
            length,
        }
    }

    #[must_use]
    pub const fn length(&self) -> u32 {
        self.length
    }

    fn written(&self, json: Arc<str>, hold: Option<Arc<Hold>>) -> Result<Bytes, ClaudeError> {
        if json.len() != self.original as usize {
            return Err(ClaudeError::Protocol(format!(
                "message record {} holds {} bytes where its index records {}",
                self.key,
                json.len(),
                self.original
            )));
        }
        if self.splices.is_empty() {
            return Ok(held(Held::Shared(json), hold));
        }
        let mut written = String::with_capacity(self.length as usize);
        let mut from = 0;
        for splice in self.splices.iter() {
            let kept = json.get(from..splice.start as usize);
            let (Some(kept), true) = (kept, json.is_char_boundary(splice.end as usize)) else {
                return Err(ClaudeError::Protocol(format!(
                    "message record {} does not split at its indexed tool results",
                    self.key
                )));
            };
            written.push_str(kept);
            written.push_str(splice.with);
            from = splice.end as usize;
        }
        written.push_str(json.get(from..).unwrap_or_default());
        assert_eq!(
            written.len(),
            self.length as usize,
            "a spliced message has its planned length"
        );
        Ok(held(Held::Owned(written), hold))
    }

    fn resident(&self) -> Option<Arc<str>> {
        match &self.resident {
            Resident::Held(owner) => Some(Arc::clone(owner)),
            Resident::Cached(owner) => owner.upgrade(),
        }
    }
}

#[doc(hidden)]
pub type Hold = Box<dyn std::any::Any + Send + Sync>;

#[doc(hidden)]
pub struct RecordBatch {
    pub records: Vec<Arc<str>>,
    pub hold: Hold,
}

#[doc(hidden)]
pub trait RecordSource: Send + Sync {
    fn batch_bytes(&self) -> u64;

    fn hold(&self, bytes: u64) -> BoxFuture<'_, Result<Hold, ClaudeError>>;

    fn read(
        &self,
        keys: Vec<Arc<str>>,
        bytes: u64,
    ) -> BoxFuture<'_, Result<RecordBatch, ClaudeError>>;
}

pub(crate) enum Item {
    Bytes(Arc<str>),
    Slice(SharedStr),
    Planned(PlannedMessage),
}

impl Item {
    fn length(&self) -> usize {
        match self {
            Self::Bytes(json) => json.len(),
            Self::Slice(json) => json.len(),
            Self::Planned(planned) => planned.length as usize,
        }
    }
}

pub(crate) struct Plan {
    head: String,
    system: Option<Raw>,
    messages: Vec<Item>,
    middle: String,
    tools: Option<Raw>,
    tail: String,
    length: usize,
    source: Option<Arc<dyn RecordSource>>,
    whole: OnceLock<String>,
}

const OPEN: &str = ",\"messages\":[";

type Literals<'a> = [(&'a str, Kind); 3];

enum SlotBytes {
    Shared(Arc<str>),
    Slice(SharedStr),
}

struct Run {
    end: usize,
    slots: Vec<Option<SlotBytes>>,
    keys: Vec<Arc<str>>,
    bytes: u64,
}
const SEPARATOR: &str = ",";

pub(crate) struct Parts {
    pub(crate) head: String,
    pub(crate) system: Option<Raw>,
    pub(crate) messages: Vec<Item>,
    pub(crate) middle: String,
    pub(crate) tools: Option<Raw>,
    pub(crate) tail: String,
    pub(crate) source: Option<Arc<dyn RecordSource>>,
}

enum Held {
    Shared(Arc<str>),
    Slice(SharedStr),
    Owned(String),
}

struct Holding {
    bytes: Held,
    _hold: Option<Arc<Hold>>,
}

impl AsRef<[u8]> for Holding {
    fn as_ref(&self) -> &[u8] {
        match &self.bytes {
            Held::Shared(json) => json.as_bytes(),
            Held::Slice(json) => json.as_str().as_bytes(),
            Held::Owned(json) => json.as_bytes(),
        }
    }
}

fn held(bytes: Held, hold: Option<Arc<Hold>>) -> Bytes {
    Bytes::from_owner(Holding { bytes, _hold: hold })
}

impl Plan {
    pub(crate) fn new(parts: Parts) -> Self {
        let Parts {
            head,
            system,
            messages,
            middle,
            tools,
            tail,
            source,
        } = parts;
        let reads = messages.iter().any(|item| {
            matches!(
                item,
                Item::Planned(PlannedMessage {
                    resident: Resident::Cached(_),
                    ..
                })
            )
        });
        assert!(
            !reads || source.is_some(),
            "a plan that reads records has their source"
        );
        let mut plan = Self {
            head,
            system,
            messages,
            middle,
            tools,
            tail,
            length: 0,
            source,
            whole: OnceLock::new(),
        };
        plan.length =
            plan.messages_end() + plan.middle.len() + plan.tools_length() + plan.tail.len();
        assert!(
            plan.length > plan.head.len(),
            "a plan holds more than its head"
        );
        assert!(
            plan.tail.ends_with('}'),
            "a plan's tail closes the request object"
        );
        plan
    }

    pub(crate) const fn length(&self) -> usize {
        self.length
    }

    fn tools_length(&self) -> usize {
        self.tools.as_ref().map_or(0, |raw| raw.get().len())
    }

    pub(crate) fn messages_start(&self) -> usize {
        self.head.len() + self.system.as_ref().map_or(0, |raw| raw.get().len()) + OPEN.len()
    }

    pub(crate) fn messages_end(&self) -> usize {
        let joined = self.messages.iter().map(Item::length).sum::<usize>()
            + self.messages.len().saturating_sub(1) * SEPARATOR.len();
        self.messages_start() + joined
    }

    pub(crate) fn system_range(&self) -> Option<std::ops::Range<usize>> {
        let raw = self.system.as_ref()?;
        Some(self.head.len()..self.head.len() + raw.get().len())
    }

    pub(crate) fn tools_range(&self) -> Option<std::ops::Range<usize>> {
        let raw = self.tools.as_ref()?;
        let start = self.messages_end() + self.middle.len();
        Some(start..start + raw.get().len())
    }

    pub(crate) fn resolved(&self) -> bool {
        self.messages
            .iter()
            .all(|item| matches!(item, Item::Bytes(_) | Item::Slice(_)))
    }

    fn literals(&self) -> (Literals<'_>, Literals<'_>) {
        (
            [
                (self.head.as_str(), Kind::Literal),
                (self.system.as_ref().map_or("", Raw::get), Kind::System),
                (OPEN, Kind::Literal),
            ],
            [
                (self.middle.as_str(), Kind::Literal),
                (self.tools.as_ref().map_or("", Raw::get), Kind::Tools),
                (self.tail.as_str(), Kind::Literal),
            ],
        )
    }

    pub(crate) fn literal_pieces(&self) -> impl Iterator<Item = (&str, Kind)> {
        let (opening, closing) = self.literals();
        opening
            .into_iter()
            .chain(closing)
            .filter(|(piece, _)| !piece.is_empty())
    }

    pub(crate) fn pieces(&self) -> impl Iterator<Item = (&str, Kind)> {
        let (opening, closing) = self.literals();
        let messages = self.messages.iter().enumerate().flat_map(|(at, item)| {
            let separator = (at > 0).then_some((SEPARATOR, Kind::Message));
            let json = match item {
                Item::Bytes(json) => &**json,
                Item::Slice(json) => json.as_str(),
                Item::Planned(_) => "",
            };
            separator
                .into_iter()
                .chain(std::iter::once((json, Kind::Message)))
        });
        opening
            .into_iter()
            .chain(messages)
            .chain(closing)
            .filter(|(piece, kind)| !piece.is_empty() || *kind == Kind::Message)
    }

    fn written(&self) -> String {
        assert!(
            self.resolved(),
            "only a resolved plan writes its message bytes"
        );
        let mut body = String::with_capacity(self.length);
        self.pieces().for_each(|(piece, _)| body.push_str(piece));
        assert_eq!(body.len(), self.length, "a plan writes its planned length");
        assert!(
            body.ends_with('}'),
            "a written plan closes the request object"
        );
        body
    }

    pub(crate) fn whole(&self) -> &str {
        self.whole.get_or_init(|| self.written())
    }

    pub(crate) fn open(self: &Arc<Self>) -> impl Stream<Item = Result<Bytes, ClaudeError>> + use<> {
        let opening = Opening {
            plan: Arc::clone(self),
            next: 0,
            stage: Stage::Opening(0),
            ready: VecDeque::new(),
            written: 0,
            pending: None,
            chunk_bytes: self.chunk_bytes(),
        };
        stream::unfold(Some(opening), |opening| async move {
            let mut opening = opening?;
            match opening.coalesced().await {
                Ok(Some(chunk)) => Some((Ok(chunk), Some(opening))),
                Ok(None) => None,
                Err(error) => Some((Err(error), None)),
            }
        })
    }

    pub(crate) async fn collected(self: &Arc<Self>) -> Result<String, ClaudeError> {
        use nanocode_sync::StreamExt;
        let mut body = Vec::with_capacity(self.length);
        let mut chunks = std::pin::pin!(self.open());
        while let Some(chunk) = chunks.next().await {
            body.extend_from_slice(&chunk?);
        }
        assert_eq!(
            body.len(),
            self.length,
            "a collected plan has its planned length"
        );
        String::from_utf8(body).map_err(|error| ClaudeError::Protocol(error.to_string()))
    }

    fn chunk_bytes(&self) -> usize {
        self.source
            .as_ref()
            .and_then(|source| usize::try_from(source.batch_bytes()).ok())
            .unwrap_or(0)
    }

    async fn batch(&self, at: usize) -> Result<Batch, ClaudeError> {
        let Run {
            end,
            mut slots,
            keys,
            bytes,
        } = self.run(at);
        if keys.is_empty() {
            return Ok(Batch {
                end,
                slots,
                hold: None,
            });
        }
        let source = self
            .source
            .as_ref()
            .expect("a plan that reads records has their source");
        let wanted = keys.len();
        let batch = source.read(keys, bytes).await?;
        if batch.records.len() != wanted {
            return Err(ClaudeError::Protocol(format!(
                "reading {wanted} message records returned {}",
                batch.records.len()
            )));
        }
        let mut records = batch.records.into_iter();
        for slot in slots.iter_mut().filter(|slot| slot.is_none()) {
            *slot = records.next().map(SlotBytes::Shared);
        }
        assert!(records.next().is_none(), "a batch fills every stored slot");
        Ok(Batch {
            end,
            slots,
            hold: Some(Arc::new(batch.hold)),
        })
    }

    fn run(&self, at: usize) -> Run {
        let limit = self
            .source
            .as_ref()
            .map_or(0, |source| source.batch_bytes());
        let mut slots = Vec::new();
        let mut keys = Vec::new();
        let mut bytes = 0_u64;
        for item in &self.messages[at..] {
            let resident = match item {
                Item::Bytes(json) => Some(SlotBytes::Shared(Arc::clone(json))),
                Item::Slice(json) => Some(SlotBytes::Slice(json.clone())),
                Item::Planned(planned) => planned.resident().map(SlotBytes::Shared),
            };
            if let (None, Item::Planned(planned)) = (&resident, item) {
                let original = u64::from(planned.original);
                if !keys.is_empty() && bytes + original > limit {
                    break;
                }
                keys.push(Arc::clone(&planned.key));
                bytes += original;
            }
            slots.push(resident);
        }
        assert!(!slots.is_empty(), "a batch advances");
        Run {
            end: at + slots.len(),
            slots,
            keys,
            bytes,
        }
    }
}

struct Batch {
    end: usize,
    slots: Vec<Option<SlotBytes>>,
    hold: Option<Arc<Hold>>,
}

enum Stage {
    Opening(usize),
    Messages,
    Closing(usize),
    Done,
}

struct Joined {
    bytes: Vec<u8>,
    _hold: Hold,
}

impl AsRef<[u8]> for Joined {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

struct Opening {
    plan: Arc<Plan>,
    next: usize,
    stage: Stage,
    ready: VecDeque<Bytes>,
    written: usize,
    pending: Option<Bytes>,
    chunk_bytes: usize,
}

impl Opening {
    async fn coalesced(&mut self) -> Result<Option<Bytes>, ClaudeError> {
        let first = match self.pending.take() {
            Some(chunk) => chunk,
            None => match self.advance().await? {
                Some(chunk) => chunk,
                None => return Ok(None),
            },
        };
        if first.len() >= self.chunk_bytes {
            return Ok(Some(first));
        }
        let capacity = self.chunk_bytes.min(self.plan.length);
        let source = self
            .plan
            .source
            .clone()
            .expect("a plan joins chunks only under a record source");
        let hold = source.hold(capacity as u64).await?;
        let mut joined = Vec::with_capacity(capacity);
        joined.extend_from_slice(&first);
        let mut length = first.len();
        drop(first);
        while let Some(chunk) = self.advance().await? {
            if length + chunk.len() > self.chunk_bytes {
                self.pending = Some(chunk);
                break;
            }
            length += chunk.len();
            joined.extend_from_slice(&chunk);
        }
        assert!(
            joined.len() <= capacity,
            "a coalesced chunk stays within the bytes it holds"
        );
        let joined = Bytes::from_owner(Joined {
            bytes: joined,
            _hold: hold,
        });
        assert_eq!(joined.len(), length, "a coalesced chunk holds its pieces");
        assert!(
            joined.len() <= self.chunk_bytes,
            "a coalesced chunk stays within its batch bytes"
        );
        Ok(Some(joined))
    }

    async fn advance(&mut self) -> Result<Option<Bytes>, ClaudeError> {
        loop {
            if let Some(chunk) = self.ready.pop_front() {
                self.written += chunk.len();
                assert!(
                    self.written <= self.plan.length,
                    "a plan streams at most its length"
                );
                return Ok(Some(chunk));
            }
            let plan = Arc::clone(&self.plan);
            let (opening, closing) = plan.literals();
            match self.stage {
                Stage::Opening(at) => {
                    self.stage = opening
                        .get(at + 1)
                        .map_or(Stage::Messages, |_| Stage::Opening(at + 1));
                    self.literal(opening[at].0);
                }
                Stage::Messages if self.next < self.plan.messages.len() => self.messages().await?,
                Stage::Messages => self.stage = Stage::Closing(0),
                Stage::Closing(at) => {
                    self.stage = closing
                        .get(at + 1)
                        .map_or(Stage::Done, |_| Stage::Closing(at + 1));
                    self.literal(closing[at].0);
                }
                Stage::Done => {
                    assert_eq!(
                        self.written, self.plan.length,
                        "a plan streams its whole length"
                    );
                    return Ok(None);
                }
            }
        }
    }

    fn literal(&mut self, text: &str) {
        if !text.is_empty() {
            self.ready
                .push_back(Bytes::copy_from_slice(text.as_bytes()));
        }
    }

    async fn messages(&mut self) -> Result<(), ClaudeError> {
        let at = self.next;
        let Batch { end, slots, hold } = self.plan.batch(at).await?;
        let plan = Arc::clone(&self.plan);
        for (offset, (item, json)) in plan.messages[at..end].iter().zip(slots).enumerate() {
            let json = json.expect("a batch fills every slot");
            if at + offset > 0 {
                self.ready
                    .push_back(Bytes::from_static(SEPARATOR.as_bytes()));
            }
            let chunk = match (item, json) {
                (Item::Bytes(_), SlotBytes::Shared(json)) => held(Held::Shared(json), None),
                (Item::Slice(_), SlotBytes::Slice(json)) => held(Held::Slice(json), None),
                (Item::Planned(planned), SlotBytes::Shared(json)) => {
                    planned.written(json, hold.clone())?
                }
                _ => unreachable!("a batch slot matches its item variant"),
            };
            self.ready.push_back(chunk);
        }
        self.next = end;
        Ok(())
    }
}

pub(crate) struct Source(Arc<Plan>);

impl From<Arc<Plan>> for Source {
    fn from(plan: Arc<Plan>) -> Self {
        Self(plan)
    }
}

impl crate::transport::layer::BodySource for Source {
    fn length(&self) -> u64 {
        self.0.length() as u64
    }

    fn open(&self) -> crate::transport::layer::BodyChunks {
        use nanocode_sync::StreamExt;
        Box::pin(self.0.open().map(|chunk| {
            chunk.map_err(|error| crate::transport::layer::Error::new(error.to_string()))
        }))
    }
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Plan")
            .field("length", &self.length)
            .field("messages", &self.messages.len())
            .finish_non_exhaustive()
    }
}
