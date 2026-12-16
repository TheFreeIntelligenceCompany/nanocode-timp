#[cfg(not(target_family = "wasm"))]
const fn spill_wire_chunks() -> bool {
    true
}

#[cfg(target_family = "wasm")]
const fn spill_wire_chunks() -> bool {
    false
}

use std::{
    ops::Range,
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_sync::{Atom, SharedStr, Slot};
use serde::Serialize;
use serde_json::{Value, value::RawValue};

use crate::{
    ClaudeError, ClaudeToolSpec, MessageDigests, MessageLayout, RecordSource, WireMessage,
};

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct WireStamp {
    pub list: u64,
    pub edits: u64,
    pub prev_edits: u64,
    pub edit_floor: usize,
}

impl PartialEq for WireStamp {
    fn eq(&self, other: &Self) -> bool {
        self.list == other.list && self.edits == other.edits
    }
}

impl Eq for WireStamp {}

impl WireStamp {
    #[must_use]
    pub const fn new(list: u64, edits: u64) -> Self {
        Self {
            list,
            edits,
            prev_edits: edits,
            edit_floor: usize::MAX,
        }
    }

    #[must_use]
    pub const fn shares(&self, earlier: Self) -> Option<usize> {
        if self.list != earlier.list {
            return None;
        }
        if self.edits == earlier.edits {
            return Some(usize::MAX);
        }
        if self.edit_floor < usize::MAX
            && earlier.edits >= self.prev_edits
            && earlier.edits < self.edits
        {
            return Some(self.edit_floor);
        }
        None
    }
}

pub(crate) struct Encoded<T> {
    value: T,
    pub(crate) raw: Box<RawValue>,
    pub(crate) digest: nanocode_digest::Hash,
    pub(crate) fingerprint: String,
}

type Entries<T> = Atom<Vec<Weak<Encoded<T>>>>;

#[derive(Clone, Default)]
struct Chain {
    at: usize,
    read: nanocode_digest::Blake3,
    sent: nanocode_digest::Blake3,
    checks: Option<nanocode_digest::Xxh64>,
}

#[derive(Clone)]
enum CompactMarkData {
    Inline { read: Box<[u8]>, sent: Box<[u8]> },
    External(Arc<nanocode_sync::ExternalBlob>),
}

#[derive(Clone)]
struct CompactMark {
    at: usize,
    data: CompactMarkData,
    checks: Option<nanocode_digest::Xxh64>,
}

impl CompactMark {
    fn from_chain(
        at: usize,
        read: &nanocode_digest::Blake3,
        sent: &nanocode_digest::Blake3,
        checks: Option<nanocode_digest::Xxh64>,
    ) -> Self {
        let read_bytes = read.state();
        let sent_bytes = sent.state();
        if nanocode_sync::external_store().is_some() {
            let mut buf = Vec::with_capacity(8 + read_bytes.len() + sent_bytes.len());
            buf.extend_from_slice(&(read_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(&read_bytes);
            buf.extend_from_slice(&(sent_bytes.len() as u32).to_le_bytes());
            buf.extend_from_slice(&sent_bytes);
            if let Some(blob) = nanocode_sync::external_put(&buf) {
                return Self {
                    at,
                    data: CompactMarkData::External(blob),
                    checks,
                };
            }
        }
        Self {
            at,
            data: CompactMarkData::Inline {
                read: read_bytes.into_boxed_slice(),
                sent: sent_bytes.into_boxed_slice(),
            },
            checks,
        }
    }

    fn states(&self) -> (Vec<u8>, Vec<u8>) {
        match &self.data {
            CompactMarkData::Inline { read, sent } => (read.to_vec(), sent.to_vec()),
            CompactMarkData::External(blob) => {
                let bytes = blob.read().expect("external compact mark is readable");
                let rlen = u32::from_le_bytes(bytes[0..4].try_into().expect("read len")) as usize;
                let read = bytes[4..4 + rlen].to_vec();
                let off = 4 + rlen;
                let slen =
                    u32::from_le_bytes(bytes[off..off + 4].try_into().expect("sent len")) as usize;
                let sent = bytes[off + 4..off + 4 + slen].to_vec();
                (read, sent)
            }
        }
    }

    fn into_chain(&self) -> Chain {
        let (read, sent) = self.states();
        Chain {
            at: self.at,
            read: nanocode_digest::Blake3::from_state(&read)
                .expect("stored compact mark read hasher is valid"),
            sent: nanocode_digest::Blake3::from_state(&sent)
                .expect("stored compact mark sent hasher is valid"),
            checks: self.checks.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Hashed {
    hashes_from: usize,
    sent_hashes: Vec<[u8; 32]>,
    read_overrides: Vec<(usize, [u8; 32])>,
    checks_from: usize,
    checks: Vec<u64>,
    checks_hash: Option<nanocode_digest::Xxh64>,
    planted_chunks: Option<(usize, Vec<Arc<ExternalChunk>>)>,
    ids: Vec<usize>,
    len: usize,
    stamp: Option<WireStamp>,
    pub(crate) read: nanocode_digest::Blake3,
    pub(crate) sent: nanocode_digest::Blake3,
    marks: Vec<CompactMark>,
}

const NO_WIRE_ID: usize = usize::MAX;

const SEED_TAG: u8 = 1;

const CHAIN_MARK_EVERY: usize = 256;

fn pack_id(id: Option<u64>) -> usize {
    match id {
        Some(id) => usize::try_from(id)
            .ok()
            .filter(|&v| v != NO_WIRE_ID)
            .unwrap_or(NO_WIRE_ID),
        _ => NO_WIRE_ID,
    }
}

fn known_packed<M: WireMessage>(ids: &[usize], messages: &[M]) -> usize {
    ids.iter()
        .zip(messages)
        .take_while(|(kept, message)| {
            **kept != NO_WIRE_ID && Some(**kept as u64) == message.wire_id()
        })
        .count()
}

fn fingerprint(checks: &[u64]) -> u64 {
    let mut bytes = Vec::with_capacity(checks.len() * 8);
    for check in checks {
        bytes.extend_from_slice(&check.to_le_bytes());
    }
    nanocode_digest::xxh64(&bytes, 0)
}

struct SeedReader<'a>(&'a [u8]);

impl<'a> SeedReader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn word(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn hasher(&mut self) -> Option<nanocode_digest::Blake3> {
        let length = usize::try_from(self.word()?).ok()?;
        nanocode_digest::Blake3::from_state(self.take(length)?)
    }
}

fn put_hasher(seed: &mut Vec<u8>, hasher: &nanocode_digest::Blake3) {
    let state = hasher.state();
    seed.extend_from_slice(&(state.len() as u64).to_le_bytes());
    seed.extend_from_slice(&state);
}

impl Hashed {
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn known_stamped<M: WireMessage>(
        &self,
        messages: &[M],
        stamp: Option<WireStamp>,
    ) -> usize {
        if let (Some(mine), Some(theirs)) = (self.stamp, stamp)
            && let Some(upto) = theirs.shares(mine)
        {
            return self.len.min(upto).min(messages.len());
        }
        if self.ids.is_empty() {
            return 0;
        }
        known_packed(&self.ids, messages)
    }

    pub(crate) fn shared(&self, known: usize, fresh: &[MessageDigests]) -> usize {
        if known < self.hashes_from {
            return known;
        }
        known
            + self.sent_hashes[known - self.hashes_from..]
                .iter()
                .zip(fresh)
                .take_while(|(kept, message)| *kept == message.sent.as_bytes())
                .count()
    }

    fn start(&self, shared: usize) -> usize {
        if self.len <= shared {
            return self.len;
        }
        self.marks
            .iter()
            .rev()
            .find(|mark| mark.at <= shared)
            .map_or(0, |mark| mark.at)
    }

    pub(crate) fn missing(&self, shared: usize, known: usize) -> std::ops::Range<usize> {
        let start = self.start(shared);
        let end = self.hashes_from.min(known);
        start.min(end)..end
    }

    pub(crate) fn resume(
        self,
        shared: usize,
        known: usize,
        ids: impl Iterator<Item = Option<u64>>,
        filled: Vec<MessageDigests>,
        fresh: Vec<MessageDigests>,
        stamp: Option<WireStamp>,
    ) -> Self {
        let missing = self.missing(shared, known);
        assert_eq!(
            filled.len(),
            missing.len(),
            "a resumed chain is given every digest it lacks"
        );
        let start = if self.len <= shared {
            Chain {
                at: self.len,
                read: self.read.clone(),
                sent: self.sent.clone(),
                checks: self.checks_hash.clone(),
            }
        } else {
            self.marks
                .iter()
                .rev()
                .find(|mark| mark.at <= shared)
                .map(CompactMark::into_chain)
                .unwrap_or(Chain {
                    at: 0,
                    read: nanocode_digest::Blake3::default(),
                    sent: nanocode_digest::Blake3::default(),
                    checks: Some(nanocode_digest::Xxh64::default()),
                })
        };
        let Self {
            hashes_from,
            mut sent_hashes,
            mut read_overrides,
            mut checks_from,
            mut checks,
            checks_hash: _,
            mut planted_chunks,
            ids: mut kept,
            marks,
            ..
        } = self;
        let mut hashes_from = hashes_from;
        if hashes_from >= known {
            sent_hashes.clear();
            hashes_from = known;
        } else {
            sent_hashes.truncate(known - hashes_from);
        }
        if !missing.is_empty() {
            assert_eq!(
                missing.end, hashes_from,
                "filled digests end where held ones start"
            );
            let mut prefix = Vec::with_capacity(filled.len() + sent_hashes.len());
            for (offset, digest) in filled.iter().enumerate() {
                prefix.push(*digest.sent.as_bytes());
                if digest.marked() {
                    read_overrides.push((missing.start + offset, *digest.read.as_bytes()));
                }
                let at = missing.start + offset;
                if at >= checks_from {
                    assert_eq!(
                        checks.get(at - checks_from),
                        Some(&digest.check),
                        "a filled digest is the message its check names"
                    );
                }
            }
            prefix.extend(sent_hashes);
            sent_hashes = prefix;
            hashes_from = missing.start;
            nanocode_sync::sort::insertion_by(&mut read_overrides, |a, b| a.0.cmp(&b.0));
        }
        let override_cut = read_overrides.partition_point(|&(index, _)| index < known);
        read_overrides.truncate(override_cut);
        if checks_from >= known {
            checks.clear();
            checks_from = known;
            if known < planted_chunks.as_ref().map_or(0, |(n, _)| *n) {
                let mut restored = Vec::with_capacity(known);
                if let Some((_, chunks)) = planted_chunks.take() {
                    'outer: for chunk in chunks {
                        if let Some(chunk_checks) = chunk.cached_checks() {
                            for check in chunk_checks.iter() {
                                if restored.len() >= known {
                                    break 'outer;
                                }
                                restored.push(*check);
                            }
                        }
                    }
                }
                if restored.len() == known {
                    checks = restored;
                    checks_from = 0;
                }
            }
        } else {
            checks.truncate(known - checks_from);
        }
        if !missing.is_empty() && missing.start < checks_from {
            let mut prefix = Vec::with_capacity(filled.len() + checks.len());
            for digest in &filled {
                prefix.push(digest.check);
            }
            prefix.extend(checks);
            checks = prefix;
            checks_from = missing.start;
        }
        for (offset, digest) in fresh.into_iter().enumerate() {
            let index = known + offset;
            sent_hashes.push(*digest.sent.as_bytes());
            checks.push(digest.check);
            if digest.marked() {
                read_overrides.push((index, *digest.read.as_bytes()));
            }
        }
        let len = hashes_from + sent_hashes.len();
        kept.truncate(known);
        if stamp.is_some() {
            kept.clear();
            kept.shrink_to_fit();
        } else {
            kept.extend(ids.map(pack_id));
        }
        assert!(
            start.at >= hashes_from,
            "a chain resumes from a point whose later digests it holds"
        );
        let mut marks = marks
            .into_iter()
            .filter(|mark| mark.at < start.at)
            .collect::<Vec<_>>();
        let Chain {
            at,
            mut read,
            mut sent,
            checks: mut checks_stream,
        } = start;
        if checks_stream.is_none() && checks_from == 0 && at <= checks.len() {
            let mut hasher = nanocode_digest::Xxh64::default();
            for check in &checks[..at] {
                hasher.update(&check.to_le_bytes());
            }
            checks_stream = Some(hasher);
        }
        let mut ov = read_overrides.partition_point(|&(index, _)| index < at);
        for (index, sent_hash) in sent_hashes[at - hashes_from..]
            .iter()
            .enumerate()
            .map(|(offset, hash)| (at + offset, hash))
        {
            let mut marked = false;
            let read_hash = if read_overrides.get(ov).is_some_and(|&(idx, _)| idx == index) {
                let hash = &read_overrides[ov].1;
                ov += 1;
                marked = true;
                hash
            } else {
                sent_hash
            };
            if marked || (index > 0 && index % CHAIN_MARK_EVERY == 0) {
                marks.push(CompactMark::from_chain(
                    index,
                    &read,
                    &sent,
                    checks_stream.clone(),
                ));
            }
            read.update(read_hash);
            sent.update(sent_hash);
            if let Some(hasher) = &mut checks_stream {
                if let Some(&check) = index.checked_sub(checks_from).and_then(|i| checks.get(i)) {
                    hasher.update(&check.to_le_bytes());
                } else {
                    checks_stream = None;
                }
            }
        }
        let checks_hash = checks_stream;
        assert_eq!(
            len,
            checks_from + checks.len(),
            "a chain checks every message it hashes"
        );
        if sent_hashes.len() >= 2 * CHAIN_MARK_EVERY {
            let keep_from = hashes_from + sent_hashes.len() - CHAIN_MARK_EVERY;
            if let Some(mark) = marks
                .iter()
                .rev()
                .find(|mark| mark.at > hashes_from && mark.at <= keep_from)
            {
                let drop = mark.at - hashes_from;
                sent_hashes.drain(..drop);
                hashes_from = mark.at;
                if sent_hashes.capacity() > 4 * CHAIN_MARK_EVERY {
                    sent_hashes.shrink_to(2 * CHAIN_MARK_EVERY);
                }
                if checks_hash.is_some() && mark.checks.is_some() && mark.at > checks_from {
                    let drop_checks = mark.at - checks_from;
                    checks.drain(..drop_checks);
                    checks_from = mark.at;
                    if checks.capacity() > 4 * CHAIN_MARK_EVERY {
                        checks.shrink_to(2 * CHAIN_MARK_EVERY);
                    }
                }
                let ov_drop = read_overrides.partition_point(|&(index, _)| index < hashes_from);
                if ov_drop > 0 {
                    read_overrides.drain(..ov_drop);
                    if read_overrides.capacity() > 4 * CHAIN_MARK_EVERY {
                        read_overrides.shrink_to(2 * CHAIN_MARK_EVERY);
                    }
                }
                if marks.capacity() > marks.len().saturating_mul(2).max(64) {
                    marks.shrink_to_fit();
                }
            }
        }
        Self {
            hashes_from,
            sent_hashes,
            read_overrides,
            checks_from,
            checks,
            checks_hash,
            planted_chunks,
            ids: kept,
            len,
            stamp,
            read,
            sent,
            marks,
        }
    }

    pub(crate) fn seed(&self, claims_short: bool) -> Option<Vec<u8>> {
        let count = self.len;
        if count == 0 || self.checks_from + self.checks.len() != count {
            return None;
        }
        let print = match &self.checks_hash {
            Some(hasher) => hasher.finish(),
            None if self.checks_from == 0 => fingerprint(&self.checks),
            None => {
                let (planted_count, chunks) = self.planted_chunks.as_ref()?;
                if *planted_count != self.checks_from {
                    return None;
                }
                let mut hasher = nanocode_digest::Xxh64::default();
                let mut seen = 0_usize;
                for chunk in chunks {
                    let chunk_checks = chunk.cached_checks()?;
                    for check in chunk_checks.iter() {
                        hasher.update(&check.to_le_bytes());
                        seen += 1;
                    }
                }
                if seen != self.checks_from {
                    return None;
                }
                for check in &self.checks {
                    hasher.update(&check.to_le_bytes());
                }
                hasher.finish()
            }
        };
        let latest = self
            .marks
            .iter()
            .rev()
            .find(|mark| mark.at % CHAIN_MARK_EVERY == 0);
        let kept = self
            .marks
            .iter()
            .filter(|mark| {
                self.read_overrides
                    .binary_search_by_key(&mark.at, |&(index, _)| index)
                    .is_ok()
                    || latest.is_some_and(|latest| latest.at == mark.at)
            })
            .collect::<Vec<_>>();
        let mut seed = vec![SEED_TAG];
        let claimed = if claims_short { count - 1 } else { count };
        seed.extend_from_slice(&(claimed as u64).to_le_bytes());
        seed.extend_from_slice(&print.to_le_bytes());
        put_hasher(&mut seed, &self.read);
        put_hasher(&mut seed, &self.sent);
        seed.extend_from_slice(&(kept.len() as u64).to_le_bytes());
        for mark in kept {
            let (read, sent) = mark.states();
            seed.extend_from_slice(&(mark.at as u64).to_le_bytes());
            seed.extend_from_slice(&(read.len() as u64).to_le_bytes());
            seed.extend_from_slice(&read);
            seed.extend_from_slice(&(sent.len() as u64).to_le_bytes());
            seed.extend_from_slice(&sent);
        }
        Some(seed)
    }

    pub(crate) fn seeded<M: WireMessage>(
        seed: &[u8],
        verify: bool,
        messages: &[M],
        body: Option<&CachedBody>,
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Option<Self>, ClaudeError> {
        let mut reader = SeedReader(seed);
        let parsed = (|| {
            let [tag] = <[u8; 1]>::try_from(reader.take(1)?).ok()?;
            if tag != SEED_TAG {
                return None;
            }
            let count = usize::try_from(reader.word()?).ok()?;
            let print = reader.word()?;
            let read = reader.hasher()?;
            let sent = reader.hasher()?;
            let marks_len = usize::try_from(reader.word()?).ok()?;
            let mut marks = Vec::new();
            for _ in 0..marks_len {
                let at = usize::try_from(reader.word()?).ok()?;
                let read = reader.hasher()?;
                let sent = reader.hasher()?;
                if at >= count || marks.last().is_some_and(|last: &CompactMark| last.at >= at) {
                    return None;
                }
                marks.push(CompactMark::from_chain(at, &read, &sent, None));
            }
            reader
                .0
                .is_empty()
                .then_some((count, print, read, sent, marks))
        })();
        let Some((count, print, read, sent, marks)) = parsed else {
            return Ok(None);
        };
        if count == 0 || count > messages.len() {
            return Ok(None);
        }
        if let Some(cached) = body
            && let Some((planted_chunks, sealed_total, seed_count, seed_print)) = cached.planted
            && seed_count == count
            && seed_print == print
            && sealed_total <= count
            && cached.sealed.len() >= planted_chunks
            && cached.sealed_messages >= sealed_total
        {
            let chunks: Option<Vec<Arc<ExternalChunk>>> = cached.sealed[..planted_chunks]
                .iter()
                .map(|chunk| match chunk {
                    SealedChunk::External(ext) => Some(Arc::clone(ext)),
                    SealedChunk::Plain(_, _) => None,
                })
                .collect();
            if let Some(chunks) = chunks {
                let mut tail_checks = Vec::with_capacity(count - sealed_total);
                for message in &messages[sealed_total..count] {
                    tail_checks.push(message.wire_check(encode)?);
                }
                return Ok(Some(Self {
                    hashes_from: count,
                    sent_hashes: Vec::new(),
                    read_overrides: Vec::new(),
                    checks_from: sealed_total,
                    checks: tail_checks,
                    checks_hash: None,
                    planted_chunks: Some((sealed_total, chunks)),
                    ids: messages[..count]
                        .iter()
                        .map(|message| pack_id(message.wire_id()))
                        .collect(),
                    len: count,
                    stamp: None,
                    read,
                    sent,
                    marks,
                }));
            }
        }
        let known = body.map_or(&[][..], |cached| cached.checks.as_slice());
        let known = &known[..known.len().min(count)];
        let mut slices = body.map(|cached| cached.message_slices().skip(known.len()));
        let mut checks = Vec::with_capacity(count);
        checks.extend_from_slice(known);
        for message in &messages[known.len()..count] {
            checks.push(
                match slices.as_mut().and_then(|slices| slices.next().flatten()) {
                    Some(slice) => crate::message_check(slice),
                    None => message.wire_check(encode)?,
                },
            );
        }
        if verify && fingerprint(&checks) != print {
            return Ok(None);
        }
        Ok(Some(Self {
            hashes_from: count,
            sent_hashes: Vec::new(),
            read_overrides: Vec::new(),
            checks_from: 0,
            checks,
            checks_hash: None,
            planted_chunks: None,
            ids: messages[..count]
                .iter()
                .map(|message| pack_id(message.wire_id()))
                .collect(),
            len: count,
            stamp: None,
            read,
            sent,
            marks,
        }))
    }
}

#[derive(Default)]
struct Layouts {
    ids: Vec<usize>,
    len: usize,
    runs: Vec<(usize, MessageLayout)>,
    stamp: Option<WireStamp>,
}

const CHUNK_TARGET: usize = 128 * 1024;
static NEXT_SEALED_ID: AtomicU64 = AtomicU64::new(1);

const WIRE_BODY_VERSION: u8 = 1;
const WIRE_BODY_HEAD: usize = 32;
const WIRE_BODY_CHUNK: usize = 24;
const WIRE_BODY_FRAME_LEVEL: i32 = 1;

pub trait WireChunkStore: Send + Sync {
    fn put(&self, id: u64, bytes: &[u8]) -> bool;

    fn get(&self, id: u64) -> Option<Arc<str>>;

    fn read_range(&self, id: u64, range: Range<usize>) -> Option<String> {
        self.get(id)?.get(range).map(str::to_owned)
    }

    fn drop_chunk(&self, id: u64);
}

struct SectionFrameChecks {
    ends: SealedEnds,
    checks: std::sync::OnceLock<Box<[u64]>>,
    hits: std::sync::atomic::AtomicU32,
    spilled: std::sync::OnceLock<nanocode_sync::ExternalBlob>,
}

enum ExternalChunkSource {
    Wire(Arc<dyn WireChunkStore>),
    Blob(nanocode_sync::ExternalBlob),
    Frame(Arc<nanocode_sync::ExternalBlob>),
    SectionFrame {
        section: nanocode_sync::SectionBytes,
        range: Range<usize>,
        checks: Arc<SectionFrameChecks>,
    },
}

pub struct ExternalChunk {
    id: u64,
    len: usize,
    source: ExternalChunkSource,
}

impl ExternalChunk {
    #[must_use]
    pub fn new(id: u64, len: usize, store: Arc<dyn WireChunkStore>) -> Self {
        Self {
            id,
            len,
            source: ExternalChunkSource::Wire(store),
        }
    }

    #[must_use]
    pub fn from_blob(blob: nanocode_sync::ExternalBlob) -> Self {
        Self {
            id: blob.id(),
            len: blob.len(),
            source: ExternalChunkSource::Blob(blob),
        }
    }

    #[must_use]
    pub fn from_frame(blob: nanocode_sync::ExternalBlob, plain_len: usize) -> Self {
        Self {
            id: blob.id(),
            len: plain_len,
            source: ExternalChunkSource::Frame(Arc::new(blob)),
        }
    }

    fn from_section_frame(
        id: u64,
        section: nanocode_sync::SectionBytes,
        range: Range<usize>,
        plain_len: usize,
        ends: SealedEnds,
    ) -> Self {
        Self {
            id,
            len: plain_len,
            source: ExternalChunkSource::SectionFrame {
                section,
                range,
                checks: Arc::new(SectionFrameChecks {
                    ends,
                    checks: std::sync::OnceLock::new(),
                    hits: std::sync::atomic::AtomicU32::new(0),
                    spilled: std::sync::OnceLock::new(),
                }),
            },
        }
    }

    pub(crate) fn frame_blob(&self) -> Option<Arc<nanocode_sync::ExternalBlob>> {
        match &self.source {
            ExternalChunkSource::Frame(blob) => Some(Arc::clone(blob)),
            _ => None,
        }
    }

    pub(crate) fn section_frame(&self) -> Option<(nanocode_sync::SectionBytes, Range<usize>)> {
        match &self.source {
            ExternalChunkSource::SectionFrame { section, range, .. } => {
                Some((section.clone(), range.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn is_wire_store(&self) -> bool {
        matches!(self.source, ExternalChunkSource::Wire(_))
    }

    pub(crate) fn spilled_blob(&self) -> Option<&nanocode_sync::ExternalBlob> {
        match &self.source {
            ExternalChunkSource::Blob(blob) => Some(blob),
            ExternalChunkSource::SectionFrame { checks, .. } => checks.spilled.get(),
            _ => None,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn record_section_hit(&self, dst: &[u8]) {
        if let ExternalChunkSource::SectionFrame { checks, .. } = &self.source {
            let prev = checks
                .hits
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if prev >= 1
                && spill_wire_chunks()
                && checks.spilled.get().is_none()
                && let Some(blob) = nanocode_sync::external_put_uncompressed_raw(dst)
            {
                let _ = checks.spilled.set(blob);
            }
        }
    }

    pub(crate) fn cached_checks(&self) -> Option<Box<[u64]>> {
        match &self.source {
            ExternalChunkSource::SectionFrame {
                section,
                range,
                checks,
            } => {
                if let Some(existing) = checks.checks.get() {
                    return Some(existing.clone());
                }
                let frame = section.read(range.clone())?;
                let plain = inflate(&frame, self.len)?;
                let computed = compute_chunk_checks(&plain, &checks.ends)?;
                let _ = checks.checks.set(computed.clone());
                Some(computed)
            }
            _ => None,
        }
    }

    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn read(&self) -> Option<Arc<str>> {
        match &self.source {
            ExternalChunkSource::Wire(store) => store.get(self.id),
            ExternalChunkSource::Blob(blob) => {
                let bytes = blob.read()?;
                String::from_utf8(bytes).ok().map(Arc::from)
            }
            ExternalChunkSource::Frame(blob) => {
                let frame = blob.read()?;
                let plain = inflate(&frame, self.len)?;
                String::from_utf8(plain).ok().map(Arc::from)
            }
            ExternalChunkSource::SectionFrame { section, range, .. } => {
                let frame = section.read(range.clone())?;
                let plain = inflate(&frame, self.len)?;
                String::from_utf8(plain).ok().map(Arc::from)
            }
        }
    }

    #[must_use]
    pub fn read_range(&self, range: Range<usize>) -> Option<String> {
        let bytes = match &self.source {
            ExternalChunkSource::Wire(store) => return store.read_range(self.id, range),
            ExternalChunkSource::Blob(blob) => {
                let mut bytes = vec![0; range.end.checked_sub(range.start)?];
                blob.read_at(range.start, &mut bytes).then_some(bytes)?
            }
            ExternalChunkSource::Frame(_) | ExternalChunkSource::SectionFrame { .. } => {
                self.read_bytes()?.get(range)?.to_vec()
            }
        };
        String::from_utf8(bytes).ok()
    }

    #[must_use]
    pub fn read_bytes(&self) -> Option<Vec<u8>> {
        match &self.source {
            ExternalChunkSource::Wire(store) => store.get(self.id).map(|s| s.as_bytes().to_vec()),
            ExternalChunkSource::Blob(blob) => blob.read(),
            ExternalChunkSource::Frame(blob) => {
                let frame = blob.read()?;
                inflate(&frame, self.len)
            }
            ExternalChunkSource::SectionFrame { section, range, .. } => {
                let frame = section.read(range.clone())?;
                inflate(&frame, self.len)
            }
        }
    }

    pub fn read_bytes_into(&self, dst: &mut Vec<u8>) -> bool {
        let mut decoder = nanocode_zstd::StreamingDecoder::default();
        self.read_bytes_into_with(dst, &mut decoder)
    }

    pub(crate) fn read_bytes_into_with(
        &self,
        dst: &mut Vec<u8>,
        decoder: &mut nanocode_zstd::StreamingDecoder,
    ) -> bool {
        match &self.source {
            ExternalChunkSource::Wire(store) => {
                let Some(text) = store.get(self.id) else {
                    return false;
                };
                dst.clear();
                dst.extend_from_slice(text.as_bytes());
                true
            }
            ExternalChunkSource::Blob(blob) => {
                sized(dst, blob.len());
                blob.read_at(0, dst)
            }
            ExternalChunkSource::Frame(blob) => {
                let Some(frame) = blob.read() else {
                    return false;
                };
                inflate_with(&frame, self.len, dst, decoder)
            }
            ExternalChunkSource::SectionFrame {
                section,
                range,
                checks,
            } => {
                if let Some(blob) = checks.spilled.get() {
                    sized(dst, blob.len());
                    return blob.read_at(0, dst);
                }
                let Some(frame) = section.read(range.clone()) else {
                    return false;
                };
                if !inflate_with(&frame, self.len, dst, decoder) {
                    return false;
                }
                let prev = checks
                    .hits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if prev >= 1
                    && spill_wire_chunks()
                    && checks.spilled.get().is_none()
                    && let Some(blob) = nanocode_sync::external_put_uncompressed_raw(dst)
                {
                    let _ = checks.spilled.set(blob);
                }
                true
            }
        }
    }
}

pub(crate) fn sized(dst: &mut Vec<u8>, len: usize) {
    if dst.capacity() < len {
        *dst = vec![0; len];
    } else {
        dst.resize(len, 0);
    }
}

impl std::fmt::Debug for ExternalChunk {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalChunk")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for ExternalChunk {
    fn drop(&mut self) {
        if let ExternalChunkSource::Wire(store) = &self.source {
            store.drop_chunk(self.id);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum SealedChunk {
    Plain(u64, Arc<str>),
    External(Arc<ExternalChunk>),
}

impl SealedChunk {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Plain(_, chunk) => chunk.len(),
            Self::External(chunk) => chunk.len(),
        }
    }

    pub(crate) fn read(&self) -> Option<Arc<str>> {
        match self {
            Self::Plain(_, chunk) => Some(Arc::clone(chunk)),
            Self::External(chunk) => chunk.read(),
        }
    }
}

fn wire_end(end: usize) -> u32 {
    u32::try_from(end).expect("a sealed chunk fits u32")
}

enum WireBodyFrame {
    Inline(Arc<[u8]>),
    External(Arc<nanocode_sync::ExternalBlob>),
    Section(nanocode_sync::SectionBytes, Range<usize>),
}

pub struct WireBodySection {
    head: [u8; WIRE_BODY_HEAD],
    table: Vec<u8>,
    ends: Vec<u8>,
    seed: Vec<u8>,
    frames: Vec<WireBodyFrame>,
    frames_len: u64,
    tail_len: u64,
    checks: Option<Box<[u64]>>,
}

impl WireBodySection {
    #[must_use]
    pub fn message_checks(&self) -> Option<&[u64]> {
        self.checks.as_deref()
    }

    #[must_use]
    pub fn regions(&self) -> Vec<(u64, Option<u64>)> {
        let table_at = self.head.len() as u64;
        let start = table_at + (self.table.len() + self.ends.len() + self.seed.len()) as u64;
        let held = match self.tail_len {
            0 => self.table.len(),
            _ => self.table.len().saturating_sub(WIRE_BODY_CHUNK),
        };
        let cut = (self.tail_len > 0).then(|| start + self.frames_len - self.tail_len);
        vec![(table_at, Some(table_at + held as u64)), (start, cut)]
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        (self.head.len() + self.table.len() + self.ends.len() + self.seed.len()) as u64
            + self.frames_len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.frames_len == 0
    }

    #[must_use]
    pub fn parts(&self) -> [u64; 4] {
        [
            (self.head.len() + self.table.len()) as u64,
            self.ends.len() as u64,
            self.seed.len() as u64,
            self.frames_len,
        ]
    }

    pub fn write_into<E>(&self, write: &mut dyn FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        write(&self.head)?;
        write(&self.table)?;
        write(&self.ends)?;
        write(&self.seed)?;
        for frame in &self.frames {
            match frame {
                WireBodyFrame::Inline(bytes) => write(bytes)?,
                WireBodyFrame::External(blob) => {
                    let bytes = blob.read().expect("external wire frame is readable");
                    write(&bytes)?;
                }
                WireBodyFrame::Section(section, range) => {
                    let bytes = section
                        .read(range.clone())
                        .expect("section wire frame is readable");
                    write(&bytes)?;
                }
            }
        }
        Ok(())
    }
}

fn inflate(frame: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut decoder = nanocode_zstd::StreamingDecoder::new(nanocode_zstd::DecoderOptions {
        max_output_size: Some(size),
        single_frame: true,
        ..nanocode_zstd::DecoderOptions::default()
    });
    decoder.push(frame).ok()?;
    decoder.finish().ok()?;
    let plain = decoder.take_output();
    (plain.len() == size).then_some(plain)
}

pub(crate) fn inflate_with(
    frame: &[u8],
    size: usize,
    dst: &mut Vec<u8>,
    decoder: &mut nanocode_zstd::StreamingDecoder,
) -> bool {
    let options = nanocode_zstd::DecoderOptions {
        max_output_size: Some(size),
        single_frame: true,
        ..nanocode_zstd::DecoderOptions::default()
    };
    if decoder.decompress_into(frame, options, None, dst).is_err() {
        return false;
    }
    dst.len() == size
}

fn compute_chunk_checks(plain: &[u8], ends: &SealedEnds) -> Option<Box<[u64]>> {
    let text = std::str::from_utf8(plain).ok()?;
    let ends = ends.ends()?;
    let mut out = Vec::with_capacity(ends.len());
    let mut start = 0_usize;
    for end in ends {
        let end = end as usize;
        if start > 0 && plain.get(start - 1) != Some(&b',') {
            return None;
        }
        out.push(crate::message_check(text.get(start..end)?));
        start = end + 1;
    }
    (start.saturating_sub(1) == plain.len()).then(|| out.into_boxed_slice())
}

fn parse_seed_head(seed: &[u8]) -> Option<(usize, u64)> {
    let mut reader = SeedReader(seed);
    let [tag] = <[u8; 1]>::try_from(reader.take(1)?).ok()?;
    if tag != SEED_TAG {
        return None;
    }
    let count = usize::try_from(reader.word()?).ok()?;
    let print = reader.word()?;
    Some((count, print))
}

fn next_sealed_id() -> u64 {
    NEXT_SEALED_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
enum SealedEnds {
    Inline(Arc<[u32]>),
    External(Arc<nanocode_sync::ExternalBlob>),
}

impl SealedEnds {
    fn from_ends(ends: &[u32]) -> Self {
        if ends.len() > 128 && nanocode_sync::external_store().is_some() {
            let mut buf = Vec::with_capacity(ends.len() * 4);
            for &end in ends {
                buf.extend_from_slice(&end.to_le_bytes());
            }
            if let Some(blob) = nanocode_sync::external_put(&buf) {
                return Self::External(blob);
            }
        }
        Self::Inline(Arc::from(ends))
    }

    fn ends(&self) -> Option<Vec<u32>> {
        match self {
            Self::Inline(ends) => Some(ends.to_vec()),
            Self::External(blob) => {
                let bytes = blob.read()?;
                let (words, rest) = bytes.as_chunks::<4>();
                rest.is_empty()
                    .then(|| words.iter().map(|word| u32::from_le_bytes(*word)).collect())
            }
        }
    }

    fn write_lengths(&self, out: &mut Vec<u8>) -> Option<()> {
        let mut start = 0_u32;
        match self {
            Self::Inline(ends) => {
                for &end in ends.iter() {
                    out.extend_from_slice(&(end - start).to_le_bytes());
                    start = end + 1;
                }
            }
            Self::External(blob) => {
                let bytes = blob.read()?;
                for chunk in bytes.chunks_exact(4) {
                    let end = u32::from_le_bytes(chunk.try_into().ok()?);
                    out.extend_from_slice(&(end - start).to_le_bytes());
                    start = end + 1;
                }
            }
        }
        Some(())
    }
}

#[derive(Default)]
pub(crate) struct CachedBody {
    sealed: Vec<SealedChunk>,
    frozen: Option<Arc<[SealedChunk]>>,

    sealed_counts: Vec<usize>,
    sealed_ends: Vec<SealedEnds>,
    frames: Vec<Option<Arc<[u8]>>>,
    sealed_bytes: usize,
    sealed_messages: usize,
    tail: Arc<String>,
    tail_ranges: Vec<Range<usize>>,
    ids: Vec<usize>,
    checks: Vec<u64>,
    planted: Option<(usize, usize, usize, u64)>,
    stamp: Option<WireStamp>,
}

impl CachedBody {
    fn total_messages(&self) -> usize {
        self.sealed_messages + self.tail_ranges.len()
    }

    pub(crate) fn known_stamped<M: WireMessage>(
        &self,
        messages: &[M],
        stamp: Option<WireStamp>,
    ) -> usize {
        let len = self.total_messages();
        if let (Some(mine), Some(theirs)) = (self.stamp, stamp)
            && let Some(upto) = theirs.shares(mine)
        {
            return len.min(upto).min(messages.len());
        }
        if self.ids.is_empty() {
            return 0;
        }
        known_packed(&self.ids, messages)
    }

    pub(crate) fn set_stamp(&mut self, stamp: Option<WireStamp>) {
        self.stamp = stamp;
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids.clear();
            self.ids.shrink_to_fit();
        }
    }

    fn owned_tail(&mut self, keep: usize) -> &mut String {
        if Arc::get_mut(&mut self.tail).is_none() {
            self.tail = Arc::new(self.tail[..keep].to_owned());
        }
        Arc::get_mut(&mut self.tail).expect("a cached body owns its tail once copied")
    }

    pub(crate) fn truncate(&mut self, at: usize) -> usize {
        self.checks.truncate(at);
        if self.planted.is_some_and(|(_, total, _, _)| at < total) {
            self.planted = None;
        }
        let len = self.total_messages();
        if at >= len {
            return len;
        }
        if at >= self.sealed_messages {
            let keep_tail = at - self.sealed_messages;
            let keep_bytes = match keep_tail {
                0 => 0,
                kept => self.tail_ranges[kept - 1].end,
            };
            if keep_bytes < self.tail.len() {
                self.owned_tail(keep_bytes).truncate(keep_bytes);
            }
            self.tail_ranges.truncate(keep_tail);
            self.ids.truncate(at);
            return at;
        }
        if let Some(tail) = Arc::get_mut(&mut self.tail) {
            tail.clear();
        } else if !self.tail.is_empty() {
            self.tail = Arc::new(String::new());
        }
        self.tail_ranges.clear();
        while self.sealed_messages > at {
            let chunk = self
                .sealed
                .pop()
                .expect("sealed count matches sealed chunks");
            let count = self
                .sealed_counts
                .pop()
                .expect("sealed counts match sealed chunks");
            self.sealed_messages -= count;
            self.sealed_ends.pop();
            self.frames.pop();
            self.sealed_bytes -= chunk.len() + usize::from(!self.sealed.is_empty());
            self.frozen = None;
        }
        self.ids.truncate(self.sealed_messages);
        self.checks.truncate(self.sealed_messages);
        self.sealed_messages
    }

    fn planted<M: WireMessage>(
        section: &nanocode_sync::SectionBytes,
        seed: &[u8],
        messages: &[M],
        chunk_store: Option<&Arc<dyn WireChunkStore>>,
    ) -> Option<Self> {
        let head = section.read(0..WIRE_BODY_HEAD.min(section.len()))?;
        let head_word = |at: usize| -> Option<usize> {
            usize::try_from(u32::from_le_bytes(head.get(at..at + 4)?.try_into().ok()?)).ok()
        };
        let front_len = WIRE_BODY_HEAD
            .checked_add(head_word(4)?.checked_mul(WIRE_BODY_CHUNK)?)?
            .checked_add(head_word(12)?)?
            .checked_add(head_word(16)?)?;
        let front = section.read(0..front_len.min(section.len()))?;
        let bytes: &[u8] = &front;
        let word = |at: usize| -> Option<usize> {
            usize::try_from(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)).ok()
        };
        let wide = |at: usize| -> Option<usize> {
            usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
        };
        if bytes.first() != Some(&WIRE_BODY_VERSION) {
            return None;
        }
        let chunks = word(4)?;
        let total = word(8)?;
        let lengths_at = WIRE_BODY_HEAD.checked_add(chunks.checked_mul(WIRE_BODY_CHUNK)?)?;
        let seed_at = lengths_at.checked_add(word(12)?)?;
        let frames_at = seed_at.checked_add(word(16)?)?;
        if frames_at.checked_add(wide(20)?)? != section.len()
            || bytes.get(seed_at..frames_at)? != seed
        {
            return None;
        }
        let lengths = inflate(&bytes[lengths_at..seed_at], total.checked_mul(4)?)?;
        let mut body = Self::default();
        if let Some((seed_count, seed_print)) = parse_seed_head(seed)
            && seed_count >= total
            && seed_count <= messages.len()
        {
            for chunk in 0..chunks {
                let entry = WIRE_BODY_HEAD + chunk * WIRE_BODY_CHUNK;
                let first = word(entry + 16)?;
                let count = word(entry + 20)?;
                if first != body.sealed_messages || count == 0 || first + count > messages.len() {
                    return None;
                }
                let frame_at = frames_at.checked_add(wide(entry)?)?;
                let frame_len = word(entry + 8)?;
                if frame_at.checked_add(frame_len)? > section.len() {
                    return None;
                }
                let plain_len = word(entry + 12)?;
                let mut chunk_ends = Vec::with_capacity(count);
                let mut end = 0_usize;
                for (idx, length) in lengths
                    .get(first * 4..(first + count) * 4)?
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                {
                    let start = if idx == 0 { 0 } else { end + 1 };
                    end = start.checked_add(usize::try_from(u32::from_le_bytes(*length)).ok()?)?;
                    chunk_ends.push(u32::try_from(end).ok()?);
                }
                if end != plain_len {
                    return None;
                }
                let ends_for_chunk = SealedEnds::from_ends(&chunk_ends);
                let ends_for_body = ends_for_chunk.clone();
                let id = next_sealed_id();
                let handle = Arc::new(ExternalChunk::from_section_frame(
                    id,
                    section.clone(),
                    frame_at..frame_at + frame_len,
                    plain_len,
                    ends_for_chunk,
                ));
                if !body.sealed.is_empty() {
                    body.sealed_bytes += 1;
                }
                body.sealed_bytes += plain_len;
                body.sealed_messages += count;
                body.sealed_counts.push(count);
                body.sealed_ends.push(ends_for_body);
                body.frames.push(None);
                body.ids.extend(
                    messages[first..first + count]
                        .iter()
                        .map(|message| pack_id(message.wire_id())),
                );
                body.sealed.push(SealedChunk::External(handle));
            }
            if body.sealed_messages == total && !body.sealed.is_empty() {
                body.planted = Some((body.sealed.len(), total, seed_count, seed_print));
                return Some(body);
            }
            return None;
        }
        for chunk in 0..chunks {
            let entry = WIRE_BODY_HEAD + chunk * WIRE_BODY_CHUNK;
            let first = word(entry + 16)?;
            let count = word(entry + 20)?;
            if first != body.sealed_messages || count == 0 {
                return None;
            }
            if first + count > messages.len() {
                break;
            }
            let frame_at = frames_at.checked_add(wide(entry)?)?;
            let frame = section.read(frame_at..frame_at.checked_add(word(entry + 8)?)?)?;
            let plain_len = word(entry + 12)?;
            let plain_bytes = inflate(&frame, plain_len)?;
            let plain_str = std::str::from_utf8(&plain_bytes).ok()?;
            let mut ranges = Vec::with_capacity(count);
            let mut end = 0;
            for length in lengths
                .get(first * 4..(first + count) * 4)?
                .as_chunks::<4>()
                .0
            {
                let start = match ranges.is_empty() {
                    true => 0,
                    false if plain_bytes.get(end) == Some(&b',') => end + 1,
                    false => return None,
                };
                end = start.checked_add(usize::try_from(u32::from_le_bytes(*length)).ok()?)?;
                ranges.push(start..end);
            }
            if end != plain_str.len() {
                return None;
            }
            let mut chunk_ends = Vec::with_capacity(ranges.len());
            for range in &ranges {
                chunk_ends.push(u32::try_from(range.end).ok()?);
                body.checks
                    .push(crate::message_check(plain_str.get(range.clone())?));
            }
            body.sealed_ends.push(SealedEnds::from_ends(&chunk_ends));
            let id = next_sealed_id();
            let sealed = if let Some(store) =
                chunk_store.filter(|store| store.put(id, plain_str.as_bytes()))
            {
                let handle = Arc::new(ExternalChunk::new(id, plain_str.len(), Arc::clone(store)));
                for (offset, range) in ranges.into_iter().enumerate() {
                    messages[first + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        range.clone(),
                        &plain_str[range],
                    );
                }
                SealedChunk::External(handle)
            } else if chunk_store.is_none()
                && spill_wire_chunks()
                && let Some(blob) = nanocode_sync::external_put_uncompressed_raw(&plain_bytes)
            {
                let handle = Arc::new(ExternalChunk::from_blob(blob));
                for (offset, range) in ranges.into_iter().enumerate() {
                    messages[first + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        range.clone(),
                        &plain_str[range],
                    );
                }
                SealedChunk::External(handle)
            } else {
                let plain: Arc<str> = Arc::from(String::from_utf8(plain_bytes).ok()?);
                for (offset, range) in ranges.into_iter().enumerate() {
                    if let Some(slice) = SharedStr::slice(Arc::clone(&plain), range) {
                        messages[first + offset].adopt_wire(slice);
                    }
                }
                SealedChunk::Plain(id, plain)
            };
            if !body.sealed.is_empty() {
                body.sealed_bytes += 1;
            }
            body.sealed_bytes += sealed.len();
            body.sealed_messages += count;
            body.sealed_counts.push(count);
            body.frames.push(match &sealed {
                SealedChunk::Plain(_, _) => Some(Arc::from(frame.as_ref())),
                SealedChunk::External(_) => None,
            });
            body.ids.extend(
                messages[first..first + count]
                    .iter()
                    .map(|message| pack_id(message.wire_id())),
            );
            body.sealed.push(sealed);
        }
        (!body.sealed.is_empty()).then_some(body)
    }

    pub(crate) fn try_adopt_chunk<M: WireMessage>(
        &mut self,
        messages: &[M],
        at: usize,
        chunk_store: Option<&Arc<dyn WireChunkStore>>,
    ) -> usize {
        if !self.tail.is_empty() {
            return 0;
        }
        if let Some((chunk, first_range)) = messages.get(at).and_then(WireMessage::external_wire)
            && first_range.start == 0
            && !chunk.is_empty()
        {
            let mut end = first_range.end;
            let mut count = 1;
            let mut ends = vec![wire_end(end)];
            let chunk_id = chunk.id();
            let chunk_len = chunk.len();
            while end < chunk_len {
                let Some((next_chunk, next_range)) = messages
                    .get(at + count)
                    .and_then(WireMessage::external_wire)
                else {
                    return 0;
                };
                if next_chunk.id() != chunk_id || next_range.start != end + 1 {
                    return 0;
                }
                end = next_range.end;
                ends.push(wire_end(end));
                count += 1;
            }
            if end != chunk_len || (count == 1 && chunk_len < CHUNK_TARGET) {
                return 0;
            }
            if !self.sealed.is_empty() {
                self.sealed_bytes += 1;
            }
            self.sealed_bytes += chunk_len;
            self.sealed_messages += count;
            self.sealed.push(SealedChunk::External(chunk));
            self.frozen = None;
            self.sealed_counts.push(count);
            self.sealed_ends.push(SealedEnds::from_ends(&ends));
            self.frames.push(None);
            if self.stamp.is_none() {
                self.ids.extend(
                    messages[at..at + count]
                        .iter()
                        .map(|m| pack_id(m.wire_id())),
                );
            }
            return count;
        }
        let Some(first) = messages.get(at).and_then(WireMessage::shared_wire) else {
            return 0;
        };
        if first.range().start != 0 {
            return 0;
        }
        let owner = Arc::clone(first.owner());
        if owner.is_empty() {
            return 0;
        }
        let mut end = first.range().end;
        let mut count = 1;
        let mut ends = vec![wire_end(end)];
        while end < owner.len() {
            if owner.as_bytes().get(end) != Some(&b',') {
                return 0;
            }
            let Some(next) = messages.get(at + count).and_then(WireMessage::shared_wire) else {
                return 0;
            };
            if !Arc::ptr_eq(next.owner(), &owner) || next.range().start != end + 1 {
                return 0;
            }
            end = next.range().end;
            ends.push(wire_end(end));
            count += 1;
        }
        if end != owner.len() || (count == 1 && owner.len() < CHUNK_TARGET) {
            return 0;
        }
        if !self.sealed.is_empty() {
            self.sealed_bytes += 1;
        }
        self.sealed_bytes += owner.len();
        self.sealed_messages += count;
        let id = next_sealed_id();
        let sealed =
            if let Some(store) = chunk_store.filter(|store| store.put(id, owner.as_bytes())) {
                let handle = Arc::new(ExternalChunk::new(id, owner.len(), Arc::clone(store)));
                let mut start = 0usize;
                for (offset, &end_u32) in ends.iter().enumerate() {
                    let end = end_u32 as usize;
                    messages[at + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        start..end,
                        &owner[start..end],
                    );
                    start = end + 1;
                }
                SealedChunk::External(handle)
            } else if chunk_store.is_none()
                && spill_wire_chunks()
                && let Some(blob) = nanocode_sync::external_put_uncompressed_raw(owner.as_bytes())
            {
                let handle = Arc::new(ExternalChunk::from_blob(blob));
                let mut start = 0usize;
                for (offset, &end_u32) in ends.iter().enumerate() {
                    let end = end_u32 as usize;
                    messages[at + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        start..end,
                        &owner[start..end],
                    );
                    start = end + 1;
                }
                SealedChunk::External(handle)
            } else {
                SealedChunk::Plain(id, owner)
            };
        self.sealed.push(sealed);
        self.frozen = None;
        self.sealed_counts.push(count);
        self.sealed_ends.push(SealedEnds::from_ends(&ends));
        self.frames.push(None);
        if self.stamp.is_none() {
            self.ids.extend(
                messages[at..at + count]
                    .iter()
                    .map(|m| pack_id(m.wire_id())),
            );
        }
        count
    }

    fn message_slices(&self) -> impl Iterator<Item = Option<&str>> + '_ {
        self.sealed
            .iter()
            .zip(&self.sealed_counts)
            .zip(&self.sealed_ends)
            .flat_map(|((chunk, &count), chunk_ends)| {
                let iter: Box<dyn Iterator<Item = Option<&str>> + '_> = match (chunk, chunk_ends) {
                    (SealedChunk::Plain(_, text), SealedEnds::Inline(ends)) => {
                        let mut start = 0;
                        Box::new(ends.iter().map(move |&end| {
                            let end = end as usize;
                            let slice = text.get(start..end);
                            start = end + 1;
                            slice
                        }))
                    }
                    _ => Box::new(std::iter::repeat_n(None, count)),
                };
                iter
            })
            .chain(
                self.tail_ranges
                    .iter()
                    .map(|range| self.tail.get(range.clone())),
            )
    }

    pub(crate) fn try_adopt_cold_run<M: WireMessage>(
        &mut self,
        messages: &[M],
        at: usize,
        chunk_store: Option<&Arc<dyn WireChunkStore>>,
    ) -> usize {
        let length = self.tail.len();
        let mut ranges = Vec::new();
        let added = {
            let tail = self.owned_tail(length);
            M::append_cold_run(messages, at, tail, &mut ranges)
        };
        if added == 0 {
            return 0;
        }
        if !self.checks.is_empty() && self.checks.len() == self.total_messages() {
            self.checks.extend(
                ranges
                    .iter()
                    .map(|range| crate::message_check(&self.tail[range.clone()])),
            );
        }
        self.tail_ranges.extend(ranges);
        if self.stamp.is_none() {
            self.ids.extend(
                messages[at..at + added]
                    .iter()
                    .map(|m| pack_id(m.wire_id())),
            );
        }
        if self.tail.len() >= CHUNK_TARGET {
            self.seal_tail(messages, chunk_store);
        }
        added
    }

    pub(crate) fn append<M: WireMessage>(
        &mut self,
        json: &str,
        id: Option<u64>,
        messages: &[M],
        chunk_store: Option<&Arc<dyn WireChunkStore>>,
    ) {
        let length = self.tail.len();
        let tail = self.owned_tail(length);
        if !tail.is_empty() {
            tail.push(',');
        }
        let start = tail.len();
        tail.push_str(json);
        let end = tail.len();
        self.tail_ranges.push(start..end);
        if self.stamp.is_none() {
            self.ids.push(pack_id(id));
        }
        if self.tail.len() >= CHUNK_TARGET {
            self.seal_tail(messages, chunk_store);
        }
    }

    fn seal_tail<M: WireMessage>(
        &mut self,
        messages: &[M],
        chunk_store: Option<&Arc<dyn WireChunkStore>>,
    ) {
        let chunk: Arc<str> = if let Some(tail) = Arc::get_mut(&mut self.tail) {
            Arc::from(std::mem::take(tail))
        } else {
            let chunk = Arc::from(self.tail.as_str());
            self.tail = Arc::new(String::new());
            chunk
        };
        let count = self.tail_ranges.len();
        let chunk_start = self.sealed_messages;
        let chunk_ends: Vec<u32> = self
            .tail_ranges
            .iter()
            .map(|range| wire_end(range.end))
            .collect();
        self.sealed_ends.push(SealedEnds::from_ends(&chunk_ends));
        self.frames.push(None);
        let id = next_sealed_id();
        let sealed =
            if let Some(store) = chunk_store.filter(|store| store.put(id, chunk.as_bytes())) {
                let handle = Arc::new(ExternalChunk::new(id, chunk.len(), Arc::clone(store)));
                for (offset, range) in self.tail_ranges.drain(..).enumerate() {
                    messages[chunk_start + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        range.clone(),
                        &chunk[range],
                    );
                }
                SealedChunk::External(handle)
            } else if chunk_store.is_none()
                && spill_wire_chunks()
                && let Some(blob) = nanocode_sync::external_put_uncompressed_raw(chunk.as_bytes())
            {
                let handle = Arc::new(ExternalChunk::from_blob(blob));
                for (offset, range) in self.tail_ranges.drain(..).enumerate() {
                    messages[chunk_start + offset].adopt_wire_external(
                        Arc::clone(&handle),
                        range.clone(),
                        &chunk[range],
                    );
                }
                SealedChunk::External(handle)
            } else {
                for (offset, range) in self.tail_ranges.drain(..).enumerate() {
                    if let Some(slice) = SharedStr::slice(Arc::clone(&chunk), range) {
                        messages[chunk_start + offset].adopt_wire(slice);
                    }
                }
                SealedChunk::Plain(id, chunk)
            };
        if !self.sealed.is_empty() {
            self.sealed_bytes += 1;
        }
        self.sealed_bytes += sealed.len();
        self.sealed_messages += count;
        self.sealed.push(sealed);
        self.frozen = None;
        self.sealed_counts.push(count);
    }

    fn fill_checks(&mut self) -> Option<()> {
        let mut first = 0;
        for ((chunk, &count), ends) in self
            .sealed
            .iter()
            .zip(&self.sealed_counts)
            .zip(&self.sealed_ends)
        {
            if first + count <= self.checks.len() {
                first += count;
                continue;
            }
            if let SealedChunk::External(ext) = chunk
                && let Some(chunk_checks) = ext.cached_checks()
                && chunk_checks.len() == count
            {
                for (at, &check) in chunk_checks.iter().enumerate() {
                    if first + at == self.checks.len() {
                        self.checks.push(check);
                    }
                }
                first += count;
                continue;
            }
            let text = chunk.read()?;
            let mut start = 0;
            for (at, end) in ends.ends()?.into_iter().enumerate() {
                let end = end as usize;
                if first + at == self.checks.len() {
                    self.checks
                        .push(crate::message_check(text.get(start..end)?));
                }
                start = end + 1;
            }
            first += count;
        }
        let known = self.checks.len().checked_sub(self.sealed_messages)?;
        for range in self.tail_ranges.iter().skip(known) {
            self.checks
                .push(crate::message_check(self.tail.get(range.clone())?));
        }
        Some(())
    }

    fn wire_body(&mut self, seed: Vec<u8>, budget: Option<u64>) -> Option<WireBodySection> {
        let has_tail = !self.tail.is_empty() && !self.tail_ranges.is_empty();
        if self.sealed.is_empty() && !has_tail {
            return None;
        }
        let chunk_count = self.sealed.len() + usize::from(has_tail);
        let mut table = Vec::with_capacity(chunk_count * WIRE_BODY_CHUNK);
        let mut frames = Vec::with_capacity(chunk_count);
        let mut frames_len: u64 = 0;
        let mut tail_len: u64 = 0;
        let mut first: u32 = 0;
        let mut read_scratch: Vec<u8> = Vec::new();
        for ((chunk, held), &count) in self
            .sealed
            .iter()
            .zip(self.frames.iter_mut())
            .zip(&self.sealed_counts)
        {
            let (frame_len, wire_frame) = match (held.as_ref(), chunk) {
                (Some(frame), _) => (frame.len(), WireBodyFrame::Inline(Arc::clone(frame))),
                (None, SealedChunk::External(ext)) if ext.section_frame().is_some() => {
                    let (section, range) = ext.section_frame().expect("section frame present");
                    (range.len(), WireBodyFrame::Section(section, range))
                }
                (None, SealedChunk::External(ext)) if ext.frame_blob().is_some() => {
                    let blob = ext.frame_blob().expect("frame blob present");
                    (blob.len(), WireBodyFrame::External(blob))
                }
                (None, SealedChunk::Plain(_, text)) => {
                    let frame: Arc<[u8]> =
                        nanocode_zstd::compress(text.as_bytes(), WIRE_BODY_FRAME_LEVEL)
                            .ok()?
                            .into();
                    let len = frame.len();
                    if chunk_count <= 4 {
                        *held = Some(Arc::clone(&frame));
                        (len, WireBodyFrame::Inline(frame))
                    } else if let Some(blob) = nanocode_sync::external_put_uncompressed_raw(&frame)
                    {
                        (len, WireBodyFrame::External(Arc::new(blob)))
                    } else {
                        (len, WireBodyFrame::Inline(frame))
                    }
                }
                (None, SealedChunk::External(ext)) => {
                    if !ext.read_bytes_into(&mut read_scratch) {
                        return None;
                    }
                    let frame: Arc<[u8]> =
                        nanocode_zstd::compress(&read_scratch, WIRE_BODY_FRAME_LEVEL)
                            .ok()?
                            .into();
                    let len = frame.len();
                    if let Some(blob) = nanocode_sync::external_put_uncompressed_raw(&frame) {
                        (len, WireBodyFrame::External(Arc::new(blob)))
                    } else {
                        (len, WireBodyFrame::Inline(frame))
                    }
                }
            };
            let count = u32::try_from(count).ok()?;
            table.extend_from_slice(&frames_len.to_le_bytes());
            table.extend_from_slice(&u32::try_from(frame_len).ok()?.to_le_bytes());
            table.extend_from_slice(&u32::try_from(chunk.len()).ok()?.to_le_bytes());
            table.extend_from_slice(&first.to_le_bytes());
            table.extend_from_slice(&count.to_le_bytes());
            frames_len += frame_len as u64;
            first += count;
            frames.push(wire_frame);
            if let Some(limit) = budget
                && frames_len >= limit
            {
                return None;
            }
        }
        if has_tail {
            let frame: Arc<[u8]> =
                nanocode_zstd::compress(self.tail.as_bytes(), WIRE_BODY_FRAME_LEVEL)
                    .ok()?
                    .into();
            let count = u32::try_from(self.tail_ranges.len()).ok()?;
            table.extend_from_slice(&frames_len.to_le_bytes());
            table.extend_from_slice(&u32::try_from(frame.len()).ok()?.to_le_bytes());
            table.extend_from_slice(&u32::try_from(self.tail.len()).ok()?.to_le_bytes());
            table.extend_from_slice(&first.to_le_bytes());
            table.extend_from_slice(&count.to_le_bytes());
            frames_len += frame.len() as u64;
            tail_len = frame.len() as u64;
            first += count;
            frames.push(WireBodyFrame::Inline(frame));
        }
        let mut ends = Vec::with_capacity((self.sealed_messages + self.tail_ranges.len()) * 4);
        for chunk_ends in &self.sealed_ends {
            chunk_ends.write_lengths(&mut ends)?;
        }
        if has_tail {
            for range in &self.tail_ranges {
                ends.extend_from_slice(&u32::try_from(range.end - range.start).ok()?.to_le_bytes());
            }
        }
        let ends = nanocode_zstd::compress(&ends, WIRE_BODY_FRAME_LEVEL).ok()?;
        if let Some(limit) = budget {
            let total =
                (WIRE_BODY_HEAD + table.len() + ends.len() + seed.len()) as u64 + frames_len;
            if total >= limit {
                return None;
            }
        }
        if self.checks.len() < first as usize && self.fill_checks().is_none() {
            self.checks.clear();
        }
        let checks =
            (self.checks.len() == first as usize).then(|| std::mem::take(&mut self.checks).into());
        let mut head = [0_u8; WIRE_BODY_HEAD];
        head[0] = WIRE_BODY_VERSION;
        head[4..8].copy_from_slice(&u32::try_from(chunk_count).ok()?.to_le_bytes());
        head[8..12].copy_from_slice(&first.to_le_bytes());
        head[12..16].copy_from_slice(&u32::try_from(ends.len()).ok()?.to_le_bytes());
        head[16..20].copy_from_slice(&u32::try_from(seed.len()).ok()?.to_le_bytes());
        head[20..28].copy_from_slice(&frames_len.to_le_bytes());
        Some(WireBodySection {
            head,
            table,
            ends,
            seed,
            frames,
            frames_len,
            tail_len,
            checks,
        })
    }

    pub(crate) fn len(&self) -> usize {
        match (self.sealed.is_empty(), self.tail.is_empty()) {
            (true, _) => self.tail.len(),
            (false, true) => self.sealed_bytes,
            (false, false) => self.sealed_bytes + 1 + self.tail.len(),
        }
    }

    pub(crate) fn snapshot(&mut self) -> (Arc<[SealedChunk]>, Arc<String>, usize) {
        let sealed = self
            .frozen
            .get_or_insert_with(|| Arc::from(self.sealed.as_slice()))
            .clone();
        (sealed, Arc::clone(&self.tail), self.len())
    }
}

#[derive(Default)]
pub struct ImageCache {
    ids: Vec<usize>,
    len: usize,
    non_zero: Vec<(usize, u32)>,
    sizes: Vec<usize>,
    total: usize,
    stamp: Option<WireStamp>,
}

impl ImageCache {
    pub fn known<M: WireMessage>(&self, messages: &[M]) -> usize {
        self.known_stamped(messages, None)
    }

    pub fn known_stamped<M: WireMessage>(&self, messages: &[M], stamp: Option<WireStamp>) -> usize {
        if let (Some(mine), Some(theirs)) = (self.stamp, stamp)
            && let Some(upto) = theirs.shares(mine)
        {
            return self.len.min(upto).min(messages.len());
        }
        if self.ids.is_empty() {
            return 0;
        }
        known_packed(&self.ids, messages)
    }

    pub fn set_stamp(&mut self, stamp: Option<WireStamp>) {
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids = Vec::new();
        }
        self.stamp = stamp;
    }

    pub fn truncate(&mut self, at: usize) {
        let kept = self.non_zero.partition_point(|&(message, _)| message < at);
        let removed: usize = self.non_zero[kept..]
            .iter()
            .map(|&(_, count)| count as usize)
            .sum();
        self.total -= removed;
        self.sizes.truncate(self.total);
        self.ids.truncate(at);
        self.len = self.len.min(at);
        self.non_zero.truncate(kept);
    }

    pub fn push(&mut self, id: Option<u64>, count: usize) {
        let index = self.len;
        if self.stamp.is_none() {
            self.ids.push(pack_id(id));
        }
        self.len += 1;
        if count > 0 {
            self.non_zero
                .push((index, u32::try_from(count).unwrap_or(u32::MAX)));
            self.sizes.resize(self.sizes.len() + count, 0);
            self.total += count;
        }
    }

    pub fn push_sizes(&mut self, id: Option<u64>, sizes: &[usize]) {
        let index = self.len;
        if self.stamp.is_none() {
            self.ids.push(pack_id(id));
        }
        self.len += 1;
        let count = sizes.len();
        if count > 0 {
            self.non_zero
                .push((index, u32::try_from(count).unwrap_or(u32::MAX)));
            self.sizes.extend_from_slice(sizes);
            self.total += count;
        }
    }

    pub fn sizes(&self) -> &[usize] {
        &self.sizes
    }

    pub fn stamp(&self) -> Option<WireStamp> {
        self.stamp
    }

    pub fn last_non_zero(&self) -> usize {
        self.non_zero.last().map_or(0, |&(_, count)| count as usize)
    }

    pub fn holder(&self, skipped: usize) -> Option<usize> {
        let mut seen = 0;
        self.non_zero.iter().find_map(|&(message, count)| {
            seen += count as usize;
            (seen > skipped).then_some(message)
        })
    }

    pub fn count_at(&self, index: usize) -> usize {
        self.non_zero
            .binary_search_by_key(&index, |&(message, _)| message)
            .map_or(0, |at| self.non_zero[at].1 as usize)
    }

    pub fn total(&self) -> usize {
        self.total
    }
}

#[derive(Default)]
pub struct WireCache {
    tools: Atom<Option<Arc<Encoded<Vec<ClaudeToolSpec>>>>>,
    system: Atom<Option<Arc<Encoded<Arc<Value>>>>>,
    hashed: Slot<Hashed>,
    seed: Slot<(Arc<[u8]>, bool)>,
    planted: Slot<nanocode_sync::SectionBytes>,
    seeded: Slot<(Arc<[u8]>, usize)>,
    layouts: Slot<Layouts>,
    planning: std::sync::OnceLock<Option<Arc<dyn RecordSource>>>,
    chunk_store: std::sync::OnceLock<Arc<dyn WireChunkStore>>,
    body: Slot<CachedBody>,
    images: Slot<ImageCache>,
}

impl std::fmt::Debug for WireCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WireCache").finish_non_exhaustive()
    }
}

impl WireCache {
    #[doc(hidden)]
    pub fn plan_bodies(&self, source: Option<Arc<dyn RecordSource>>) {
        let set = self.planning.set(source).is_ok();
        assert!(set, "a wire cache starts planning bodies once");
        assert!(self.plans(), "a planning wire cache plans");
    }

    pub fn set_chunk_store(&self, store: Arc<dyn WireChunkStore>) {
        let _ = self.chunk_store.set(store);
    }

    pub(crate) fn chunk_store(&self) -> Option<&Arc<dyn WireChunkStore>> {
        self.chunk_store.get()
    }

    pub fn fresh_empty(&self) -> Self {
        let fresh = Self::default();
        if let Some(source) = self.planning.get() {
            fresh.plan_bodies(source.clone());
        }
        if let Some(store) = self.chunk_store.get() {
            fresh.set_chunk_store(Arc::clone(store));
        }
        fresh
    }

    pub(crate) fn plans(&self) -> bool {
        self.planning.get().is_some()
    }

    pub(crate) fn record_source(&self) -> Option<Arc<dyn RecordSource>> {
        self.planning.get().cloned().flatten()
    }

    pub fn layout<M: WireMessage>(&self, messages: &[M]) -> MessageLayout {
        self.layout_stamped(messages, None)
    }

    pub fn layout_stamped<M: WireMessage>(
        &self,
        messages: &[M],
        stamp: Option<WireStamp>,
    ) -> MessageLayout {
        let mut layouts = self.layouts.take().unwrap_or_default();
        let known = if let (Some(mine), Some(theirs)) = (layouts.stamp, stamp)
            && let Some(upto) = theirs.shares(mine)
        {
            layouts.len.min(upto).min(messages.len())
        } else if layouts.ids.is_empty() {
            0
        } else {
            known_packed(&layouts.ids, messages)
        };
        layouts.ids.truncate(known);
        let keep_runs = layouts.runs.partition_point(|&(at, _)| at < known);
        layouts.runs.truncate(keep_runs);
        layouts.len = layouts.len.min(known);
        let mut layout = layouts
            .runs
            .last()
            .map_or_else(MessageLayout::default, |&(_, l)| l);
        for (offset, message) in messages[known..].iter().enumerate() {
            layout = layout.then(message.layout());
            if stamp.is_none() {
                layouts.ids.push(pack_id(message.wire_id()));
            }
            if layouts.runs.last().is_none_or(|&(_, prev)| prev != layout) {
                layouts.runs.push((known + offset, layout));
            }
            layouts.len += 1;
        }
        if stamp.is_some() && !layouts.ids.is_empty() {
            layouts.ids = Vec::new();
        }
        layouts.stamp = stamp;
        self.layouts.put(layouts);
        layout
    }

    /// A digest chain a restored session's last request left, which the first request adopts
    /// once the messages it covers fingerprint the same.
    pub fn plant_seed(&self, seed: Arc<[u8]>, verify: bool) {
        self.seed.put((seed, verify));
    }

    pub fn plant_wire_body(&self, body: nanocode_sync::SectionBytes) {
        self.planted.put(body);
    }

    pub fn harvest_wire_body(&self, claims_short: bool) -> Option<WireBodySection> {
        self.harvest_wire_body_within(claims_short, None)
    }

    pub fn harvest_wire_body_within(
        &self,
        claims_short: bool,
        budget: Option<u64>,
    ) -> Option<WireBodySection> {
        if budget == Some(0) {
            return None;
        }
        let seed = self.harvest_seed(claims_short)?;
        let mut body = self.body.take()?;
        let section = body.wire_body(seed, budget);
        self.body.put(body);
        section
    }

    pub fn harvest_seed(&self, claims_short: bool) -> Option<Vec<u8>> {
        let hashed = self.hashed.take()?;
        let seed = hashed.seed(claims_short);
        self.hashed.put(hashed);
        seed
    }

    pub(crate) fn planted_body_for_seed<M: WireMessage>(
        &self,
        messages: &[M],
    ) -> Option<CachedBody> {
        let bytes = self.planted.take()?;
        let (seed, verify) = self.seed.take()?;
        let body = if verify {
            CachedBody::planted(&bytes, &seed, messages, self.chunk_store())
        } else {
            None
        };
        self.seed.put((seed, verify));
        body
    }

    pub(crate) fn seeded_hashed<M: WireMessage>(
        &self,
        messages: &[M],
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Hashed, ClaudeError> {
        self.seeded_hashed_with_body(messages, None, encode)
    }

    pub(crate) fn seeded_hashed_with_body<M: WireMessage>(
        &self,
        messages: &[M],
        body: Option<&CachedBody>,
        encode: &dyn Fn(&crate::Message) -> Result<String, ClaudeError>,
    ) -> Result<Hashed, ClaudeError> {
        let previous = self.hashed.take().unwrap_or_default();
        let Some((seed, verify)) = self.seed.take() else {
            return Ok(previous);
        };
        if !previous.is_empty() {
            return Ok(previous);
        }
        let Some(seeded) = Hashed::seeded(&seed, verify, messages, body, encode)? else {
            return Ok(previous);
        };
        if verify {
            self.seeded.put((seed, seeded.len));
        }
        Ok(seeded)
    }

    pub(crate) fn keep_hashed(&self, hashed: Hashed) {
        self.hashed.put(hashed);
    }

    pub(crate) fn tools(
        &self,
        tools: &[ClaudeToolSpec],
    ) -> Result<Arc<Encoded<Vec<ClaudeToolSpec>>>, ClaudeError> {
        static LIVE: LazyLock<Entries<Vec<ClaudeToolSpec>>> = LazyLock::new(Atom::default);
        remembered(
            &self.tools,
            &LIVE,
            tools,
            |value| value.as_slice() == tools,
            || tools.to_vec(),
        )
    }

    pub(crate) fn system(
        &self,
        system: &Arc<Value>,
    ) -> Result<Arc<Encoded<Arc<Value>>>, ClaudeError> {
        static LIVE: LazyLock<Entries<Arc<Value>>> = LazyLock::new(Atom::default);
        remembered(
            &self.system,
            &LIVE,
            &**system,
            |value| Arc::ptr_eq(value, system) || value == system,
            || Arc::clone(system),
        )
    }

    pub(crate) fn body(&self) -> Option<CachedBody> {
        self.body.take()
    }

    pub(crate) fn keep_body(&self, body: CachedBody) {
        self.body.put(body);
    }

    pub fn images_cache(&self) -> Option<ImageCache> {
        self.images.take()
    }

    pub fn keep_images(&self, cache: ImageCache) {
        self.images.put(cache);
    }

    pub fn tools_fingerprint(&self, tools: &[ClaudeToolSpec]) -> Result<String, ClaudeError> {
        Ok(self.tools(tools)?.fingerprint.clone())
    }

    pub fn system_fingerprint(&self, system: Option<&Arc<Value>>) -> Result<String, ClaudeError> {
        match system {
            Some(system) => Ok(self.system(system)?.fingerprint.clone()),
            None => Ok(crate::fingerprint(&None::<&Value>)),
        }
    }
}

fn remembered<T, Q: Serialize + ?Sized>(
    last: &Atom<Option<Arc<Encoded<T>>>>,
    live: &Entries<T>,
    value: &Q,
    equal: impl Fn(&T) -> bool,
    owned: impl FnOnce() -> T,
) -> Result<Arc<Encoded<T>>, ClaudeError> {
    if let Some(entry) = last.read(|last| {
        last.as_ref()
            .filter(|entry| equal(&entry.value))
            .map(Arc::clone)
    }) {
        return Ok(entry);
    }
    let found = live.read(|entries| {
        entries
            .iter()
            .filter_map(Weak::upgrade)
            .find(|entry| equal(&entry.value))
    });
    let entry = match found {
        Some(entry) => entry,
        None => {
            let raw = serde_json::value::to_raw_value(value)?;
            let entry = Arc::new(Encoded {
                digest: nanocode_digest::blake3(raw.get().as_bytes()),
                fingerprint: crate::fingerprint_bytes(raw.get().as_bytes()),
                raw,
                value: owned(),
            });
            let weak = Arc::downgrade(&entry);
            live.update(|entries| {
                entries.retain(|entry| entry.strong_count() > 0);
                entries.push(Weak::clone(&weak));
            });
            entry
        }
    };
    last.update(|last| *last = Some(Arc::clone(&entry)));
    Ok(entry)
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    #[test]
    fn wire_chunk_spilling_is_always_on_for_native() {
        assert!(
            spill_wire_chunks(),
            "wire chunk spilling must be unconditionally enabled on native targets"
        );
    }
}
