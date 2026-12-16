use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use nanocode_durability_core::StoreError;

use crate::content::{At, ContentIndex};
use crate::dictionary::{self, Dictionary, Level};
use crate::store::{ChunkKey, Head, LiveSink};
use crate::wire::{
    Block, ClientId, Content, Decoded, Entry, Hash, Header, ID_BYTES, Kind, Outcome,
    SnapshotReader, WireError, decode, decode_entries, id_slots, kept_gates_each,
    kept_gates_streamed, put_entry, put_kept_gate, put_kept_gate_body, put_kept_header,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEntry {
    pub at: At,
    pub turn: u64,
    pub entry: Entry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateMeta {
    pub seq: u64,
    pub kind: Kind,
    pub epoch: u64,
    pub turn: u64,
    pub compressed: Option<u64>,
}

const GATE_TURN_PAGE: usize = 2048;

#[derive(Clone, Debug, Default)]
struct GateTurns {
    pages: Vec<(usize, std::sync::Arc<nanocode_sync::ExternalBlob>)>,
    tail: Vec<(usize, u64)>,
}

impl PartialEq for GateTurns {
    fn eq(&self, other: &Self) -> bool {
        self.to_runs(usize::MAX) == other.to_runs(usize::MAX)
    }
}

impl Eq for GateTurns {}

impl GateTurns {
    fn from_runs(runs: Vec<(usize, u64)>) -> Self {
        let mut out = Self::default();
        if nanocode_sync::external_store().is_none() || runs.len() < GATE_TURN_PAGE {
            out.tail = runs;
            return out;
        }
        for chunk in runs.chunks(GATE_TURN_PAGE) {
            if chunk.len() == GATE_TURN_PAGE {
                let mut buf = Vec::with_capacity(chunk.len() * 16);
                for &(at, turn) in chunk {
                    buf.extend_from_slice(&(at as u64).to_le_bytes());
                    buf.extend_from_slice(&turn.to_le_bytes());
                }
                if let Some(blob) = nanocode_sync::external_put(&buf) {
                    out.pages.push((chunk[0].0, blob));
                    continue;
                }
            }
            out.tail.extend_from_slice(chunk);
        }
        out
    }

    fn extend(&mut self, at: usize, value: u64) {
        let same = match self.tail.last() {
            Some(&(_, last)) => last == value,
            None => self
                .pages
                .last()
                .and_then(|(_, blob)| blob.read())
                .and_then(|bytes| {
                    let start = bytes.len().checked_sub(8)?;
                    let raw: [u8; 8] = bytes.get(start..)?.try_into().ok()?;
                    Some(u64::from_le_bytes(raw))
                })
                .is_some_and(|last| last == value),
        };
        if same {
            return;
        }
        self.tail.push((at, value));
        if self.tail.len() >= GATE_TURN_PAGE && nanocode_sync::external_store().is_some() {
            let mut buf = Vec::with_capacity(self.tail.len() * 16);
            for &(pos, turn) in &self.tail {
                buf.extend_from_slice(&(pos as u64).to_le_bytes());
                buf.extend_from_slice(&turn.to_le_bytes());
            }
            if let Some(blob) = nanocode_sync::external_put(&buf) {
                self.pages.push((self.tail[0].0, blob));
                self.tail.clear();
            }
        }
    }

    fn get(&self, at: usize) -> u64 {
        if let Some(&(first, _)) = self.tail.first()
            && at >= first
        {
            return run_at(&self.tail, at);
        }
        let idx = self.pages.partition_point(|&(start, _)| start <= at) - 1;
        let bytes = self.pages[idx]
            .1
            .read()
            .expect("external gate turns page is readable");
        let count = bytes.len() / 16;
        let mut lo = 0;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let off = mid * 16;
            let start =
                u64::from_le_bytes(bytes[off..off + 8].try_into().expect("turn start")) as usize;
            if start <= at {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let off = (lo - 1) * 16;
        u64::from_le_bytes(bytes[off + 8..off + 16].try_into().expect("turn value"))
    }

    fn to_runs(&self, limit: usize) -> Vec<(usize, u64)> {
        let mut out = Vec::with_capacity(self.pages.len() * GATE_TURN_PAGE + self.tail.len());
        for &(first, ref blob) in &self.pages {
            if first >= limit {
                break;
            }
            if let Some(bytes) = blob.read() {
                for chunk in bytes.chunks_exact(16) {
                    let at = u64::from_le_bytes(chunk[0..8].try_into().expect("turn at")) as usize;
                    if at >= limit {
                        return out;
                    }
                    let turn = u64::from_le_bytes(chunk[8..16].try_into().expect("turn val"));
                    out.push((at, turn));
                }
            }
        }
        for &(at, turn) in &self.tail {
            if at >= limit {
                break;
            }
            out.push((at, turn));
        }
        out
    }

    fn shrink_to_fit(&mut self) {
        self.tail.shrink_to_fit();
    }
}

const GATE_KIND_PAGE: usize = 4096;

#[derive(Clone, Debug, Default)]
struct GateKinds {
    pages: Vec<std::sync::Arc<nanocode_sync::ExternalBlob>>,
    tail: Vec<Kind>,
}

impl PartialEq for GateKinds {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|i| self.get(i) == other.get(i))
    }
}

impl Eq for GateKinds {}

impl GateKinds {
    fn from_vec(kinds: Vec<Kind>) -> Self {
        let mut out = Self::default();
        if nanocode_sync::external_store().is_none() || kinds.len() < GATE_KIND_PAGE {
            out.tail = kinds;
            return out;
        }
        for chunk in kinds.chunks(GATE_KIND_PAGE) {
            if chunk.len() == GATE_KIND_PAGE {
                let buf: Vec<u8> = chunk.iter().map(|k| k.byte()).collect();
                if let Some(blob) = nanocode_sync::external_put(&buf) {
                    out.pages.push(blob);
                    continue;
                }
            }
            out.tail.extend_from_slice(chunk);
        }
        out
    }

    fn len(&self) -> usize {
        self.pages.len() * GATE_KIND_PAGE + self.tail.len()
    }

    fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.tail.is_empty()
    }

    fn get(&self, at: usize) -> Option<Kind> {
        let sealed = self.pages.len() * GATE_KIND_PAGE;
        if at >= sealed {
            return self.tail.get(at - sealed).copied();
        }
        let page = at / GATE_KIND_PAGE;
        let offset = at % GATE_KIND_PAGE;
        let bytes = self.pages[page].read()?;
        Kind::from_byte(*bytes.get(offset)?)
    }

    fn push(&mut self, kind: Kind) {
        self.tail.push(kind);
        if self.tail.len() >= GATE_KIND_PAGE && nanocode_sync::external_store().is_some() {
            let buf: Vec<u8> = self.tail[..GATE_KIND_PAGE]
                .iter()
                .map(|k| k.byte())
                .collect();
            if let Some(blob) = nanocode_sync::external_put(&buf) {
                self.pages.push(blob);
                self.tail.drain(..GATE_KIND_PAGE);
            }
        }
    }

    fn write_bytes(&self, limit: usize, out: &mut Vec<u8>) {
        let mut rem = limit;
        for blob in &self.pages {
            if rem == 0 {
                return;
            }
            if let Some(bytes) = blob.read() {
                let take = rem.min(bytes.len());
                out.extend_from_slice(&bytes[..take]);
                rem -= take;
            }
        }
        let take = rem.min(self.tail.len());
        out.extend(self.tail[..take].iter().map(|k| k.byte()));
    }

    fn shrink_to_fit(&mut self) {
        self.tail.shrink_to_fit();
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gates {
    first: u64,
    kinds: GateKinds,
    epochs: Vec<(usize, u64)>,
    turns: GateTurns,
    compressed: Vec<(usize, Option<u64>)>,
    compaction: Option<u64>,
}

fn run_at<T: Copy>(runs: &[(usize, T)], at: usize) -> T {
    runs[runs.partition_point(|(start, _)| *start <= at) - 1].1
}

fn extend_run<T: Copy + PartialEq>(runs: &mut Vec<(usize, T)>, at: usize, value: T) {
    if runs.last().is_none_or(|(_, last)| *last != value) {
        runs.push((at, value));
    }
}

impl Gates {
    #[must_use]
    pub fn len(&self) -> usize {
        self.kinds.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    #[must_use]
    pub fn get(&self, at: usize) -> Option<GateMeta> {
        let kind = self.kinds.get(at)?;
        Some(GateMeta {
            seq: self.first + at as u64,
            kind,
            epoch: run_at(&self.epochs, at),
            turn: self.turns.get(at),
            compressed: run_at(&self.compressed, at),
        })
    }

    #[must_use]
    pub fn last(&self) -> Option<GateMeta> {
        self.get(self.len().checked_sub(1)?)
    }

    #[must_use]
    pub fn position(&self, seq: u64) -> Option<usize> {
        let at = usize::try_from(seq.checked_sub(self.first)?).ok()?;
        (at < self.len()).then_some(at)
    }

    #[must_use]
    pub fn find(&self, seq: u64) -> Option<GateMeta> {
        self.get(self.position(seq)?)
    }

    #[must_use]
    pub fn partition_point(&self, seq: u64) -> usize {
        usize::try_from(seq.saturating_sub(self.first)).map_or(self.len(), |at| at.min(self.len()))
    }

    #[must_use]
    pub fn iter(&self) -> GatesIter<'_> {
        GatesIter {
            gates: self,
            front: 0,
            back: self.len(),
            kind_page: None,
            turn_page: None,
        }
    }

    fn push(&mut self, gate: GateMeta) {
        let at = self.len();
        if at == 0 {
            self.first = gate.seq;
        }
        assert_eq!(
            gate.seq,
            self.first + at as u64,
            "a live context's gates have consecutive seqs"
        );
        self.kinds.push(gate.kind);
        extend_run(&mut self.epochs, at, gate.epoch);
        self.turns.extend(at, gate.turn);
        extend_run(&mut self.compressed, at, gate.compressed);
        if gate.kind == Kind::Compaction {
            self.compaction = Some(gate.seq);
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn shrink(&mut self) {
        self.kinds.shrink_to_fit();
        self.epochs.shrink_to_fit();
        self.turns.shrink_to_fit();
        self.compressed.shrink_to_fit();
    }
}

/// Iterates gates by index, so skip and nth jump instead of stepping.
#[derive(Clone, Debug)]
pub struct GatesIter<'a> {
    gates: &'a Gates,
    front: usize,
    back: usize,
    kind_page: Option<(usize, Vec<u8>)>,
    turn_page: Option<(usize, Vec<(usize, u64)>)>,
}

impl GatesIter<'_> {
    fn kind_at(&mut self, at: usize) -> Kind {
        let sealed = self.gates.kinds.pages.len() * GATE_KIND_PAGE;
        if at >= sealed {
            return self.gates.kinds.tail[at - sealed];
        }
        let page = at / GATE_KIND_PAGE;
        let offset = at % GATE_KIND_PAGE;
        if self.kind_page.as_ref().is_none_or(|(p, _)| *p != page) {
            let bytes = self.gates.kinds.pages[page]
                .read()
                .expect("external gate kinds page is readable");
            self.kind_page = Some((page, bytes));
        }
        let byte = self.kind_page.as_ref().expect("kind page cached").1[offset];
        Kind::from_byte(byte).expect("valid cached gate kind")
    }

    fn turn_at(&mut self, at: usize) -> u64 {
        if let Some(&(first, _)) = self.gates.turns.tail.first()
            && at >= first
        {
            return run_at(&self.gates.turns.tail, at);
        }
        let idx = self
            .gates
            .turns
            .pages
            .partition_point(|&(start, _)| start <= at)
            - 1;
        if self.turn_page.as_ref().is_none_or(|(p, _)| *p != idx) {
            let bytes = self.gates.turns.pages[idx]
                .1
                .read()
                .expect("external gate turns page is readable");
            let mut runs = Vec::with_capacity(bytes.len() / 16);
            for chunk in bytes.chunks_exact(16) {
                let start =
                    u64::from_le_bytes(chunk[0..8].try_into().expect("turn start")) as usize;
                let value = u64::from_le_bytes(chunk[8..16].try_into().expect("turn value"));
                runs.push((start, value));
            }
            self.turn_page = Some((idx, runs));
        }
        run_at(&self.turn_page.as_ref().expect("turn page cached").1, at)
    }

    fn at(&mut self, at: usize) -> GateMeta {
        let kind = self.kind_at(at);
        GateMeta {
            seq: self.gates.first + at as u64,
            kind,
            epoch: run_at(&self.gates.epochs, at),
            turn: self.turn_at(at),
            compressed: run_at(&self.gates.compressed, at),
        }
    }
}

impl Iterator for GatesIter<'_> {
    type Item = GateMeta;

    fn next(&mut self) -> Option<GateMeta> {
        (self.front < self.back).then(|| {
            self.front += 1;
            self.at(self.front - 1)
        })
    }

    fn nth(&mut self, n: usize) -> Option<GateMeta> {
        self.front = self.front.saturating_add(n).min(self.back);
        self.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.back - self.front;
        (len, Some(len))
    }
}

impl DoubleEndedIterator for GatesIter<'_> {
    fn next_back(&mut self) -> Option<GateMeta> {
        (self.front < self.back).then(|| {
            self.back -= 1;
            self.at(self.back)
        })
    }

    fn nth_back(&mut self, n: usize) -> Option<GateMeta> {
        self.back = self.back.saturating_sub(n).max(self.front);
        self.next_back()
    }
}

impl ExactSizeIterator for GatesIter<'_> {}

impl std::iter::FusedIterator for GatesIter<'_> {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveError {
    Wire(WireError),
    Gap {
        expected: u64,
        got: u64,
    },
    Dangling {
        seq: u64,
        entry: u64,
    },
    Unplaced(Hash),
    Head {
        head: Head,
        last: u64,
    },
    Untabled {
        seq: u64,
        tool: u64,
    },
    Unlisted(String),
    Version {
        section: &'static str,
        found: u8,
        reads: u8,
    },
}

impl fmt::Display for LiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(error) => write!(f, "{error}"),
            Self::Gap { expected, got } => {
                write!(f, "gate {got} arrived where {expected} was next")
            }
            Self::Dangling { seq, entry } => {
                write!(
                    f,
                    "a reference names entry {entry} of gate {seq}, outside the live context"
                )
            }
            Self::Unplaced(_) => {
                f.write_str("a chunk reference has no chunk row in the live context")
            }
            Self::Head { head, last } => {
                write!(
                    f,
                    "the head ends at {} but the live gates end at {last}",
                    head.last
                )
            }
            Self::Untabled { seq, tool } => {
                write!(
                    f,
                    "a tool use in gate {seq} names tool {tool}, outside the tool table in force"
                )
            }
            Self::Unlisted(reason) => f.write_str(reason),
            Self::Version {
                section,
                found,
                reads,
            } => write!(f, "the {section} section is version {found}, not {reads}"),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<WireError> for LiveError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

const KEPT_CHUNK: usize = 64 * 1024;

mod sections;

pub use sections::{LiveColdSource, LiveSections, StreamingLiveSections};

const SEEN_HOT_MAX: usize = 512;
const SEEN_BLOOM_WORDS: usize = 1024;
const SEEN_BLOOM_MASK: usize = SEEN_BLOOM_WORDS * 64 - 1;

#[derive(Clone, Debug, Default)]
struct SeenSet {
    hot: HashSet<ClientId>,
    cold: Vec<ClientId>,
    external: Option<std::sync::Arc<nanocode_sync::ExternalBlob>>,
    external_len: usize,
    bloom: Option<Box<[u64; SEEN_BLOOM_WORDS]>>,
}

impl PartialEq for SeenSet {
    fn eq(&self, other: &Self) -> bool {
        self.sorted() == other.sorted()
    }
}

impl Eq for SeenSet {}

impl SeenSet {
    fn bloom_bits(id: &ClientId) -> (usize, usize) {
        let a = u64::from_le_bytes(id[0..8].try_into().expect("client id low")) as usize
            & SEEN_BLOOM_MASK;
        let b = u64::from_le_bytes(id[8..16].try_into().expect("client id high")) as usize
            & SEEN_BLOOM_MASK;
        (a, b)
    }

    fn bloom_set(bloom: &mut Option<Box<[u64; SEEN_BLOOM_WORDS]>>, id: &ClientId) {
        let words = bloom.get_or_insert_with(|| Box::new([0; SEEN_BLOOM_WORDS]));
        let (a, b) = Self::bloom_bits(id);
        words[a >> 6] |= 1_u64 << (a & 63);
        words[b >> 6] |= 1_u64 << (b & 63);
    }

    fn bloom_may_contain(&self, id: &ClientId) -> bool {
        let Some(words) = self.bloom.as_deref() else {
            return false;
        };
        let (a, b) = Self::bloom_bits(id);
        (words[a >> 6] & (1_u64 << (a & 63)) != 0) && (words[b >> 6] & (1_u64 << (b & 63)) != 0)
    }

    fn external_contains(&self, id: &ClientId) -> bool {
        let Some(blob) = &self.external else {
            return false;
        };
        if !self.bloom_may_contain(id) {
            return false;
        }
        let Some(bytes) = blob.read() else {
            return false;
        };
        let mut lo = 0;
        let mut hi = self.external_len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = mid * crate::ID_BYTES;
            match bytes[at..at + crate::ID_BYTES].cmp(id) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    fn contains(&self, id: &ClientId) -> bool {
        self.hot.contains(id) || self.cold.binary_search(id).is_ok() || self.external_contains(id)
    }

    fn insert(&mut self, id: ClientId) {
        if self.cold.binary_search(&id).is_ok() || self.external_contains(&id) {
            return;
        }
        self.hot.insert(id);
        if self.hot.len() >= SEEN_HOT_MAX {
            self.compact();
        }
    }

    fn extend_ids(&mut self, ids: impl IntoIterator<Item = ClientId>) {
        let mut incoming = Vec::new();
        for id in ids {
            incoming.push(id);
        }
        if incoming.is_empty() {
            return;
        }
        if self.cold.is_empty() && self.external.is_none() && self.hot.is_empty() {
            *self = Self::from_unsorted(incoming);
            return;
        }
        if self.hot.len() + incoming.len() < SEEN_HOT_MAX {
            for id in incoming {
                if self.cold.binary_search(&id).is_err() && !self.external_contains(&id) {
                    self.hot.insert(id);
                }
            }
            return;
        }
        let mut all = Vec::with_capacity(
            self.external_len + self.cold.len() + self.hot.len() + incoming.len(),
        );
        self.read_external(&mut all);
        all.append(&mut self.cold);
        all.extend(self.hot.drain());
        all.extend(incoming);
        all.sort_unstable();
        all.dedup();
        *self = Self::from_sorted(all);
    }

    fn read_external(&self, out: &mut Vec<ClientId>) {
        if let Some(blob) = &self.external
            && let Some(bytes) = blob.read()
        {
            out.reserve(self.external_len);
            for chunk in bytes.chunks_exact(crate::ID_BYTES) {
                let mut id = [0_u8; crate::ID_BYTES];
                id.copy_from_slice(chunk);
                out.push(id);
            }
        }
    }

    fn compact(&mut self) {
        if self.hot.is_empty()
            && (self.cold.is_empty() || nanocode_sync::external_store().is_none())
        {
            return;
        }
        if nanocode_sync::external_store().is_some() {
            let mut all = Vec::with_capacity(self.external_len + self.cold.len() + self.hot.len());
            self.read_external(&mut all);
            all.append(&mut self.cold);
            for id in self.hot.drain() {
                all.push(id);
            }
            all.sort_unstable();
            all.dedup();
            let mut raw = Vec::with_capacity(all.len() * crate::ID_BYTES);
            for id in &all {
                raw.extend_from_slice(id);
                Self::bloom_set(&mut self.bloom, id);
            }
            if let Some(blob) = nanocode_sync::external_put_uncompressed(&raw) {
                self.external_len = all.len();
                self.external = Some(blob);
                self.cold = Vec::new();
                if self.hot.capacity() > SEEN_HOT_MAX * 2 {
                    self.hot = HashSet::new();
                }
                return;
            }
            self.cold = all;
            self.cold.shrink_to_fit();
            return;
        }
        self.cold.reserve(self.hot.len());
        for id in self.hot.drain() {
            self.cold.push(id);
        }
        self.cold.sort_unstable();
        self.cold.dedup();
        self.cold.shrink_to_fit();
        if self.hot.capacity() > SEEN_HOT_MAX * 2 {
            self.hot = HashSet::new();
        }
    }

    fn from_sorted(ids: Vec<ClientId>) -> Self {
        if nanocode_sync::external_store().is_some() && ids.len() >= SEEN_HOT_MAX {
            let mut bloom = None;
            let mut raw = Vec::with_capacity(ids.len() * crate::ID_BYTES);
            for id in &ids {
                raw.extend_from_slice(id);
                Self::bloom_set(&mut bloom, id);
            }
            if let Some(blob) = nanocode_sync::external_put_uncompressed(&raw) {
                return Self {
                    hot: HashSet::new(),
                    cold: Vec::new(),
                    external: Some(blob),
                    external_len: ids.len(),
                    bloom,
                };
            }
        }
        Self {
            hot: HashSet::new(),
            cold: ids,
            external: None,
            external_len: 0,
            bloom: None,
        }
    }

    fn sorted(&self) -> Vec<ClientId> {
        if self.hot.is_empty() && self.external.is_none() {
            return self.cold.clone();
        }
        let mut ids = Vec::with_capacity(self.external_len + self.cold.len() + self.hot.len());
        self.read_external(&mut ids);
        ids.extend_from_slice(&self.cold);
        ids.extend(self.hot.iter().copied());
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn from_unsorted(mut ids: Vec<ClientId>) -> Self {
        ids.sort_unstable();
        ids.dedup();
        Self::from_sorted(ids)
    }

    fn filtered_sorted(&self, held: &HashSet<ClientId>) -> Vec<ClientId> {
        let mut ids = self.sorted();
        ids.retain(|id| !held.contains(id));
        ids
    }

    fn clear(&mut self) {
        self.hot.clear();
        self.cold.clear();
        self.external = None;
        self.external_len = 0;
        self.bloom = None;
    }

    fn shrink(&mut self) {
        self.compact();
    }
}

#[derive(Clone, Debug, Default)]
pub struct LiveContext {
    head: Head,
    gates: Gates,
    cold: Cold,
    entries: Vec<LiveEntry>,
    tally: Tally,
    index: ContentIndex,
    chunks: crate::content::DigestMap<ChunkKey>,
    seen: SeenSet,
    template: Option<Hash>,
    resident: usize,
    stored: u64,
    tools: Option<Vec<String>>,
    indexed: Option<Vec<String>>,
    raw: sections::RawKinds,
    runs: sections::IndexRuns,
}

#[derive(Clone, Debug, Default)]
struct Cold {
    segments: Vec<Segment>,
    gates: Vec<ColdGate>,
    external_gates: usize,
    entries: usize,
    bytes: usize,
    last: LastRead,
}

#[derive(Default)]
struct LastRead(nanocode_sync::Slot<Cursor>);

impl std::fmt::Debug for LastRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("LastRead").finish_non_exhaustive()
    }
}

impl Clone for LastRead {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Clone, Debug)]
enum Segment {
    Open(Vec<u8>),
    Sealed {
        frame: Box<[u8]>,
        plain: usize,
        ids: Box<[ClientId]>,
    },
    External {
        blob: std::sync::Arc<nanocode_sync::ExternalBlob>,
        first_gate: u32,
        gate_count: u32,
        first_entry: u32,
        id_count: u32,
        frame_len: u32,
        plain: usize,
        compressed: bool,
    },
    Paged {
        section: nanocode_sync::SectionBytes,
        gates: std::sync::Arc<nanocode_sync::ExternalBlob>,
        frame_at: usize,
        frame_len: u32,
        ids_at: usize,
        id_count: u32,
        first_gate: u32,
        gate_count: u32,
        first_entry: u32,
        plain: usize,
        compressed: bool,
    },
}

fn lift_ids(bytes: &mut [u8]) -> Vec<ClientId> {
    let mut slots = Vec::new();
    id_slots(bytes, |at| slots.push(at)).expect("a cold segment holds whole entries");
    slots
        .into_iter()
        .map(|at| {
            let slot = &mut bytes[at..at + ID_BYTES];
            let id: ClientId = slot.try_into().expect("an id slot holds an id");
            slot.fill(0);
            id
        })
        .collect()
}

fn place_ids(bytes: &mut [u8], ids: &[ClientId]) -> Result<(), WireError> {
    let mut slots = Vec::with_capacity(ids.len());
    id_slots(bytes, |at| slots.push(at))?;
    if slots.len() != ids.len() {
        return Err(WireError::Length {
            declared: ids.len() as u64,
            actual: slots.len() as u64,
        });
    }
    for (at, id) in slots.into_iter().zip(ids) {
        bytes[at..at + ID_BYTES].copy_from_slice(id);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct ColdGate {
    first: u32,
    segment: u32,
    start: u32,
    end: u32,
    inline: u64,
}

#[derive(Debug, Default)]
struct Plain {
    segment: Option<u32>,
    bytes: Vec<u8>,
    gates: Vec<ColdGate>,
}

const EXTERNAL_COLD_GATE_BYTES: usize = 24;

fn pack_external_segment(gates: &[ColdGate], ids: &[ClientId], frame: &[u8]) -> Vec<u8> {
    let mut packed = Vec::with_capacity(
        gates.len() * EXTERNAL_COLD_GATE_BYTES + ids.len() * ID_BYTES + frame.len(),
    );
    for gate in gates {
        packed.extend_from_slice(&gate.first.to_le_bytes());
        packed.extend_from_slice(&gate.segment.to_le_bytes());
        packed.extend_from_slice(&gate.start.to_le_bytes());
        packed.extend_from_slice(&gate.end.to_le_bytes());
        packed.extend_from_slice(&gate.inline.to_le_bytes());
    }
    for id in ids {
        packed.extend_from_slice(id);
    }
    packed.extend_from_slice(frame);
    packed
}

fn unpack_external_gates(raw: &[u8], count: usize) -> Vec<ColdGate> {
    let mut gates = Vec::with_capacity(count);
    for i in 0..count {
        let at = i * EXTERNAL_COLD_GATE_BYTES;
        gates.push(ColdGate {
            first: u32::from_le_bytes(raw[at..at + 4].try_into().expect("four bytes")),
            segment: u32::from_le_bytes(raw[at + 4..at + 8].try_into().expect("four bytes")),
            start: u32::from_le_bytes(raw[at + 8..at + 12].try_into().expect("four bytes")),
            end: u32::from_le_bytes(raw[at + 12..at + 16].try_into().expect("four bytes")),
            inline: u64::from_le_bytes(raw[at + 16..at + 24].try_into().expect("eight bytes")),
        });
    }
    gates
}

const SEGMENT: usize = 64 * 1024;
const SIM_SEGMENT: usize = 1024;

fn segment_bytes() -> usize {
    match crate::sim::sections_verified() && nanocode_sync::external_store().is_some() {
        true => SIM_SEGMENT,
        false => SEGMENT,
    }
}
const SEGMENT_DICTIONARY: Dictionary = Dictionary::GATELOG_V1;

const fn holds_inline(entry: &Entry) -> bool {
    matches!(entry.content(), Some(Content::Inline(_)))
}

impl Cold {
    fn gate_count(&self) -> usize {
        self.external_gates + self.gates.len()
    }

    fn push(&mut self, entries: &[LiveEntry], body: &mut Vec<u8>) {
        body.clear();
        let mut scratch = Vec::new();
        let mut inline = 0_u64;
        for (index, live) in entries.iter().enumerate() {
            put_entry(body, &mut scratch, &live.entry);
            if index < 64 && holds_inline(&live.entry) {
                inline |= 1 << index;
            }
        }
        let fits = matches!(
            self.segments.last(),
            Some(Segment::Open(bytes)) if bytes.capacity() - bytes.len() >= body.len()
        );
        if !fits {
            self.seal_last();
            self.segments.push(Segment::Open(Vec::with_capacity(
                segment_bytes().max(body.len()),
            )));
        }
        let segment = self.segments.len() - 1;
        let Some(Segment::Open(bytes)) = self.segments.last_mut() else {
            unreachable!("the last segment was just opened")
        };
        let start = bytes.len();
        bytes.extend_from_slice(body);
        self.gates.push(ColdGate {
            first: u32::try_from(self.entries).expect("a session holds fewer than 2^32 entries"),
            segment: u32::try_from(segment).expect("a session holds fewer than 2^32 segments"),
            start: u32::try_from(start).expect("a segment holds less than 4 GiB"),
            end: u32::try_from(bytes.len()).expect("a segment holds less than 4 GiB"),
            inline,
        });
        self.entries += entries.len();
        self.bytes += body.len();
    }

    fn seal_last(&mut self) {
        let sealing = self.segments.len().saturating_sub(1);
        let own = crate::sim::mutated(crate::sim::Mutation::ColdSealTakesAll)
            || self
                .gates
                .first()
                .is_none_or(|gate| gate.segment as usize == sealing);
        let Some(last) = self.segments.last_mut() else {
            return;
        };
        let Segment::Open(bytes) = last else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        let can_externalize = own && nanocode_sync::external_store().is_some();
        let first_gate = u32::try_from(self.external_gates).expect("gates fit u32");
        let gate_count = u32::try_from(self.gates.len()).expect("segment gates fit u32");
        let first_entry = self.gates.first().map_or(0, |g| g.first);
        let ids = lift_ids(bytes);
        match dictionary::compress(bytes, SEGMENT_DICTIONARY, Level::MIN) {
            Ok(frame) if frame.len() < bytes.len() - bytes.len() / 8 => {
                let external = can_externalize
                    .then(|| pack_external_segment(&self.gates, &ids, &frame))
                    .and_then(|packed| nanocode_sync::external_put_uncompressed(&packed));
                if let Some(blob) = external {
                    *last = Segment::External {
                        blob,
                        first_gate,
                        gate_count,
                        first_entry,
                        id_count: u32::try_from(ids.len()).expect("segment ids fit u32"),
                        frame_len: u32::try_from(frame.len()).expect("frame fits u32"),
                        plain: bytes.len(),
                        compressed: true,
                    };
                    self.external_gates += self.gates.len();
                    self.gates.clear();
                } else {
                    *last = Segment::Sealed {
                        frame: frame.into_boxed_slice(),
                        plain: bytes.len(),
                        ids: ids.into_boxed_slice(),
                    };
                }
            }
            _ => {
                place_ids(bytes, &ids).expect("a lifted segment takes its ids back");
                let external = can_externalize
                    .then(|| pack_external_segment(&self.gates, &[], bytes))
                    .and_then(|packed| nanocode_sync::external_put_uncompressed(&packed));
                if let Some(blob) = external {
                    *last = Segment::External {
                        blob,
                        first_gate,
                        gate_count,
                        first_entry,
                        id_count: 0,
                        frame_len: u32::try_from(bytes.len()).expect("frame fits u32"),
                        plain: bytes.len(),
                        compressed: false,
                    };
                    self.external_gates += self.gates.len();
                    self.gates.clear();
                } else {
                    bytes.shrink_to_fit();
                }
            }
        }
    }

    fn external_segment_for(&self, gate: usize) -> usize {
        let target = u32::try_from(gate).expect("gate fits u32");
        self.segments.partition_point(|segment| match segment {
            Segment::External {
                first_gate,
                gate_count,
                ..
            }
            | Segment::Paged {
                first_gate,
                gate_count,
                ..
            } => *first_gate + *gate_count <= target,
            _ => false,
        })
    }

    fn load_external(&self, segment: u32, plain: &mut Plain) {
        if plain.segment == Some(segment) {
            return;
        }
        match &self.segments[segment as usize] {
            Segment::External {
                blob,
                gate_count,
                id_count,
                plain: len,
                compressed,
                ..
            } => {
                let raw = blob.read().expect("an external cold segment is readable");
                let count = *gate_count as usize;
                let header_len = count * EXTERNAL_COLD_GATE_BYTES;
                let ids_len = *id_count as usize * ID_BYTES;
                plain.gates = unpack_external_gates(&raw[..header_len], count);
                let frame = &raw[header_len + ids_len..];
                plain.bytes = if *compressed {
                    let mut decoded = dictionary::decompress(
                        frame,
                        SEGMENT_DICTIONARY,
                        Some(*len as u64),
                    )
                    .unwrap_or_else(|error| {
                        panic!(
                            "an external sealed segment decompresses as it was compressed: {error}"
                        )
                    });
                    if *id_count > 0 {
                        let ids = raw[header_len..header_len + ids_len]
                            .as_chunks::<ID_BYTES>()
                            .0;
                        place_ids(&mut decoded, ids).unwrap_or_else(|error| {
                            panic!("an external sealed segment's ids fill its id slots: {error}")
                        });
                    }
                    decoded
                } else {
                    frame.to_vec()
                };
            }
            Segment::Paged {
                section,
                gates,
                frame_at,
                frame_len,
                ids_at,
                id_count,
                first_gate,
                gate_count,
                plain: len,
                compressed,
                ..
            } => {
                let count = *gate_count as usize;
                let header_len = count * EXTERNAL_COLD_GATE_BYTES;
                let mut gate_buf = vec![0_u8; header_len];
                assert!(
                    gates.read_at(
                        *first_gate as usize * EXTERNAL_COLD_GATE_BYTES,
                        &mut gate_buf
                    ),
                    "paged cold segment gates are readable"
                );
                plain.gates = unpack_external_gates(&gate_buf, count);
                let frame = section
                    .read(*frame_at..*frame_at + *frame_len as usize)
                    .expect("a paged cold segment frame is readable");
                plain.bytes = if *compressed {
                    let mut decoded = dictionary::decompress(
                        &frame,
                        SEGMENT_DICTIONARY,
                        Some(*len as u64),
                    )
                    .unwrap_or_else(|error| {
                        panic!("a paged sealed segment decompresses as it was compressed: {error}")
                    });
                    if *id_count > 0 {
                        let ids_len = *id_count as usize * ID_BYTES;
                        let ids_raw = section
                            .read(*ids_at..*ids_at + ids_len)
                            .expect("a paged cold segment's ids are readable");
                        let ids = ids_raw.as_chunks::<ID_BYTES>().0;
                        place_ids(&mut decoded, ids).unwrap_or_else(|error| {
                            panic!("a paged sealed segment's ids fill its id slots: {error}")
                        });
                    }
                    decoded
                } else {
                    frame.into_owned()
                };
            }
            _ => unreachable!("external segment index points to an external or paged segment"),
        }
        plain.segment = Some(segment);
    }

    fn locate_entry(&self, index: usize, plain: &mut Plain) -> (usize, usize) {
        if let Some(first_open) = self.gates.first()
            && index >= first_open.first as usize
        {
            let local = self
                .gates
                .partition_point(|gate| gate.first as usize <= index)
                - 1;
            return (
                self.external_gates + local,
                self.gates[local].first as usize,
            );
        }
        let ext_count = self
            .segments
            .iter()
            .take_while(|segment| {
                matches!(segment, Segment::External { .. } | Segment::Paged { .. })
            })
            .count();
        let seg = self.segments[..ext_count].partition_point(|segment| match segment {
            Segment::External { first_entry, .. } | Segment::Paged { first_entry, .. } => {
                *first_entry as usize <= index
            }
            _ => false,
        }) - 1;
        let (Segment::External { first_gate, .. } | Segment::Paged { first_gate, .. }) =
            &self.segments[seg]
        else {
            unreachable!("external entry belongs to an external segment");
        };
        self.load_external(seg as u32, plain);
        let local = plain
            .gates
            .partition_point(|gate| gate.first as usize <= index)
            - 1;
        (
            *first_gate as usize + local,
            plain.gates[local].first as usize,
        )
    }

    fn body<'a>(&'a self, gate: usize, plain: &'a mut Plain) -> &'a [u8] {
        if gate < self.external_gates {
            let seg = self.external_segment_for(gate);
            let (Segment::External { first_gate, .. } | Segment::Paged { first_gate, .. }) =
                &self.segments[seg]
            else {
                unreachable!("external gate belongs to an external segment");
            };
            let local = gate - *first_gate as usize;
            self.load_external(seg as u32, plain);
            let ColdGate { start, end, .. } = plain.gates[local];
            return &plain.bytes[start as usize..end as usize];
        }
        let ColdGate {
            segment,
            start,
            end,
            ..
        } = self.gates[gate - self.external_gates];
        let bytes = match &self.segments[segment as usize] {
            Segment::Open(bytes) => bytes.as_slice(),
            Segment::Sealed {
                frame,
                plain: len,
                ids,
            } => {
                if plain.segment != Some(segment) {
                    plain.bytes =
                        dictionary::decompress(frame, SEGMENT_DICTIONARY, Some(*len as u64))
                            .unwrap_or_else(|error| {
                                panic!(
                                    "a sealed segment decompresses as it was compressed: {error}"
                                )
                            });
                    place_ids(&mut plain.bytes, ids).unwrap_or_else(|error| {
                        panic!("a sealed segment's ids fill its id slots: {error}")
                    });
                    plain.segment = Some(segment);
                }
                plain.bytes.as_slice()
            }
            Segment::External { .. } | Segment::Paged { .. } => {
                unreachable!("non-external gate does not reference an external segment")
            }
        };
        &bytes[start as usize..end as usize]
    }

    fn inline(&self, gate: usize, entry: u64) -> Option<bool> {
        if entry >= 64 {
            return None;
        }
        if gate < self.external_gates {
            let seg = self.external_segment_for(gate);
            let mut buf = [0_u8; 8];
            let ok = match &self.segments[seg] {
                Segment::External {
                    blob, first_gate, ..
                } => {
                    let local = gate - *first_gate as usize;
                    let at = local * EXTERNAL_COLD_GATE_BYTES + 16;
                    blob.read_at(at, &mut buf)
                }
                Segment::Paged { gates, .. } => {
                    let at = gate * EXTERNAL_COLD_GATE_BYTES + 16;
                    gates.read_at(at, &mut buf)
                }
                _ => return None,
            };
            if !ok {
                return None;
            }
            let inline = u64::from_le_bytes(buf);
            return Some((inline >> entry) & 1 == 1);
        }
        Some((self.gates[gate - self.external_gates].inline >> entry) & 1 == 1)
    }

    fn for_each_sealed_id(&self, mut visit: impl FnMut(ClientId)) {
        let mut i = 0;
        while i < self.segments.len() {
            let segment = &self.segments[i];
            match segment {
                Segment::Sealed { ids, .. } => {
                    for id in ids.iter() {
                        visit(*id);
                    }
                }
                Segment::External {
                    blob,
                    gate_count,
                    id_count,
                    ..
                } if *id_count > 0 => {
                    let start = *gate_count as usize * EXTERNAL_COLD_GATE_BYTES;
                    let mut buf = vec![0_u8; *id_count as usize * ID_BYTES];
                    assert!(
                        blob.read_at(start, &mut buf),
                        "an external cold segment's ids are readable"
                    );
                    for id in buf.as_chunks::<ID_BYTES>().0 {
                        visit(*id);
                    }
                }
                Segment::Paged {
                    section,
                    ids_at,
                    id_count,
                    ..
                } if *id_count > 0 => {
                    let mut ranges = vec![*ids_at..(*ids_at + *id_count as usize * ID_BYTES)];
                    while let Some(Segment::Paged {
                        section: next_sec,
                        ids_at: next_at,
                        id_count: next_count,
                        ..
                    }) = self.segments.get(i + 1)
                    {
                        let same = match (section, next_sec) {
                            (
                                nanocode_sync::SectionBytes::Paged(a),
                                nanocode_sync::SectionBytes::Paged(b),
                            ) => std::sync::Arc::ptr_eq(a, b),
                            (
                                nanocode_sync::SectionBytes::Whole(a),
                                nanocode_sync::SectionBytes::Whole(b),
                            ) => std::sync::Arc::ptr_eq(a, b),
                            _ => false,
                        };
                        if !same {
                            break;
                        }
                        i += 1;
                        if *next_count == 0 {
                            continue;
                        }
                        let next_end = *next_at + *next_count as usize * ID_BYTES;
                        if let Some(last) = ranges.last_mut()
                            && last.end == *next_at
                        {
                            last.end = next_end;
                        } else {
                            ranges.push(*next_at..next_end);
                        }
                    }
                    let slices = section
                        .read_ranges(&ranges)
                        .expect("a paged cold segment's ids are readable");
                    for slice in slices {
                        for id in slice.as_slice().as_chunks::<ID_BYTES>().0 {
                            visit(*id);
                        }
                    }
                }
                Segment::External { .. } | Segment::Paged { .. } | Segment::Open(_) => {}
            }
            i += 1;
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Tally {
    turn_entries: usize,
    summaries: usize,
    last_close: Option<(usize, Outcome)>,
    templates: Vec<Hash>,
    logged: Vec<Vec<String>>,
    unordered: bool,
    /// One past the largest tool index an applied `ToolUse` names, so a
    /// restored context checks its table without reading cold gates back.
    tool_bound: u64,
}

pub struct Entries<'a> {
    live: &'a LiveContext,
    gate: usize,
    plain: Plain,
    decoded: std::vec::IntoIter<LiveEntry>,
    hot: std::slice::Iter<'a, LiveEntry>,
}

impl<'a> Iterator for Entries<'a> {
    type Item = Cow<'a, LiveEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(live) = self.decoded.next() {
                return Some(Cow::Owned(live));
            }
            if self.gate < self.live.cold.gate_count() {
                self.decoded = self.live.cold_gate(self.gate, &mut self.plain).into_iter();
                self.gate += 1;
                continue;
            }
            return self.hot.next().map(Cow::Borrowed);
        }
    }
}

#[derive(Debug, Default)]
pub struct Cursor {
    gate: Option<usize>,
    plain: Plain,
    held: Vec<LiveEntry>,
}

fn into_content(entry: Entry) -> Option<Content> {
    match entry {
        Entry::Input { content, .. } | Entry::Result { content, .. } | Entry::Summary(content) => {
            Some(content)
        }
        _ => None,
    }
}

enum Retabled {
    Index(u64),
    Block(Block),
}

impl LiveContext {
    #[must_use]
    pub fn new(head: Head) -> Self {
        Self {
            head,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn head(&self) -> Head {
        self.head
    }

    #[must_use]
    pub fn kept_reserve(&self) -> usize {
        let table = self.indexed.as_deref().map_or(1, |names| {
            16 + names.iter().map(|name| name.len() + 8).sum::<usize>()
        });
        let mut total = table
            .saturating_add(self.gates.len().saturating_mul(48))
            .saturating_add(self.cold.bytes);
        for live in &self.entries {
            let entry_bytes = match &live.entry {
                Entry::Input { content, .. } => 32 + content_reserve(content),
                Entry::Output { blocks, .. } => {
                    24 + blocks
                        .iter()
                        .map(|block| match block {
                            Block::Text(text) => 12 + text.len(),
                            Block::ToolUse { id, input, .. } => 32 + id.len() + input.len(),
                            Block::Thinking { text, signature } => {
                                24 + text.len() + signature.len()
                            }
                            Block::Redacted(bytes)
                            | Block::Native(bytes)
                            | Block::Retrieve(bytes) => 12 + bytes.len(),
                        })
                        .sum::<usize>()
                }
                Entry::Result { content, .. } => 36 + content_reserve(content),
                Entry::Template(_) => 40,
                Entry::Value { bytes, .. } => 20 + bytes.len(),
                Entry::Summary(content) => 16 + content_reserve(content),
                Entry::Seen(ids) => 16 + ids.len().saturating_mul(28),
                Entry::Close(_) => 4,
                Entry::Tools(names) => 16 + names.iter().map(|name| name.len() + 10).sum::<usize>(),
            };
            total = total.saturating_add(entry_bytes);
        }
        total
    }

    pub fn kept_into(&self, out: &mut Vec<u8>) -> bool {
        if !self.kept_fits() {
            return false;
        }
        self.kept_to(out, |_| Ok::<(), std::convert::Infallible>(()))
            .unwrap_or_else(|never| match never {});
        true
    }

    pub fn kept_each<E>(&self, mut write: impl FnMut(&[u8]) -> Result<(), E>) -> Result<bool, E> {
        if !self.kept_fits() {
            return Ok(false);
        }
        let mut out = Vec::with_capacity(KEPT_CHUNK * 2);
        self.kept_to(&mut out, |out| {
            if out.len() >= KEPT_CHUNK {
                write(out)?;
                out.clear();
            }
            Ok(())
        })?;
        if !out.is_empty() {
            write(&out)?;
        }
        Ok(true)
    }

    pub fn kept_fits(&self) -> bool {
        if let Some(names) = self.indexed.as_deref()
            && self
                .tally
                .logged
                .iter()
                .any(|logged| logged.as_slice() != names)
        {
            return false;
        }
        let mut rest = self.entries.as_slice();
        for gate in self.gates.iter().skip(self.cold.gate_count()) {
            let count = rest
                .iter()
                .take_while(|live| live.at.seq == gate.seq)
                .count();
            rest = &rest[count..];
        }
        rest.is_empty()
    }

    fn kept_to<E>(
        &self,
        out: &mut Vec<u8>,
        mut spill: impl FnMut(&mut Vec<u8>) -> Result<(), E>,
    ) -> Result<(), E> {
        put_kept_header(out, self.indexed.as_deref());
        let mut body = Vec::new();
        let mut scratch = Vec::new();
        let mut rest = self.entries.as_slice();
        let mut plain = Plain::default();
        for (at, gate) in self.gates.iter().enumerate() {
            spill(out)?;
            let header = Header {
                kind: gate.kind,
                epoch: gate.epoch,
                seq: gate.seq,
                turn: gate.turn,
            };
            if at < self.cold.gate_count() {
                put_kept_gate_body(
                    out,
                    &header,
                    gate.compressed,
                    self.cold.body(at, &mut plain),
                );
                continue;
            }
            let count = rest
                .iter()
                .take_while(|live| live.at.seq == gate.seq)
                .count();
            let (entries, after) = rest.split_at(count);
            rest = after;
            put_kept_gate(
                out,
                &mut body,
                &mut scratch,
                &header,
                gate.compressed,
                entries.iter().map(|live| &live.entry),
            );
        }
        assert!(rest.is_empty(), "a kept live context writes every entry");
        spill(out)
    }

    pub fn from_kept(head: Head, bytes: &[u8]) -> Result<Self, LiveError> {
        let mut live = Self::new(head);
        let indexed = kept_gates_each(bytes, |decoded| live.apply(decoded))?;
        live.stored = live.stored.saturating_add(bytes.len() as u64);
        live.kept_from(head, indexed)
    }

    pub fn from_kept_reader(
        head: Head,
        reader: &mut SnapshotReader<'_>,
    ) -> Result<Self, LiveError> {
        let mut live = Self::new(head);
        let stored = reader.remaining();
        let indexed = kept_gates_streamed(reader, |decoded| live.apply(decoded))?;
        live.stored = live.stored.saturating_add(stored);
        live.kept_from(head, indexed)
    }

    fn kept_from(mut self, head: Head, indexed: Option<Vec<String>>) -> Result<Self, LiveError> {
        let live = &mut self;
        let last = live.gates.last().map_or(0, |gate| gate.seq);
        if last != head.last {
            return Err(LiveError::Head { head, last });
        }
        live.head = head.deferring(live.compacted());
        if let Some(names) = indexed {
            let matches_logged = live
                .tally
                .logged
                .iter()
                .all(|logged| logged.as_slice() == names.as_slice());
            let tabled = u64::try_from(names.len()).is_ok_and(|len| live.tally.tool_bound <= len);
            if matches_logged {
                if !tabled {
                    for entry in live.iter() {
                        if let Entry::Output { blocks, .. } = &entry.entry {
                            for block in blocks {
                                if let Block::ToolUse { tool, .. } = block
                                    && usize::try_from(*tool)
                                        .ok()
                                        .is_none_or(|at| at >= names.len())
                                {
                                    return Err(LiveError::Untabled {
                                        seq: entry.at.seq,
                                        tool: *tool,
                                    });
                                }
                            }
                        }
                    }
                }
                live.indexed = Some(names);
            } else {
                live.retable(&names, |_, name, _| {
                    Err(format!("a kept live context's table lists no tool {name}"))
                })?;
            }
        }
        assert_eq!(
            live.head.last, head.last,
            "a kept live context ends at its head"
        );
        live.gates.shrink();
        live.entries
            .shrink_to(live.entries.len().saturating_add(256));
        live.seen.shrink();
        Ok(self)
    }

    pub fn claimed(&mut self, head: Head) {
        self.head = head.deferring(self.compacted());
    }

    fn compacted(&self) -> u64 {
        self.gates.compaction.unwrap_or(0)
    }

    #[must_use]
    pub fn iter(&self) -> Entries<'_> {
        Entries {
            live: self,
            gate: 0,
            plain: Plain::default(),
            decoded: Vec::new().into_iter(),
            hot: self.entries.iter(),
        }
    }

    pub fn get<'a>(&'a self, index: usize, cursor: &mut Cursor) -> Option<Cow<'a, LiveEntry>> {
        let Some(hot) = index.checked_sub(self.cold.entries) else {
            let (gate, first) = self.cold.locate_entry(index, &mut cursor.plain);
            if cursor.gate != Some(gate) {
                cursor.held = self.cold_gate(gate, &mut cursor.plain);
                cursor.gate = Some(gate);
            }
            return cursor.held.get(index - first).cloned().map(Cow::Owned);
        };
        self.entries.get(hot).map(Cow::Borrowed)
    }

    pub fn turn_entries(&self, turn: u64) -> impl Iterator<Item = Cow<'_, LiveEntry>> {
        let packed = self.cold.gate_count();
        let before = packed
            .checked_sub(1)
            .and_then(|gate| self.gates.get(gate))
            .is_some_and(|gate| gate.turn < turn);
        Entries {
            live: self,
            gate: if before { packed } else { 0 },
            plain: Plain::default(),
            decoded: Vec::new().into_iter(),
            hot: self.entries.iter(),
        }
        .filter(move |live| live.turn == turn)
    }

    #[must_use]
    pub fn entries(&self) -> Vec<LiveEntry> {
        self.iter().map(Cow::into_owned).collect()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.cold.entries + self.entries.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn recent(&self) -> &[LiveEntry] {
        &self.entries
    }

    #[must_use]
    pub fn last(&self) -> Option<Cow<'_, LiveEntry>> {
        if let Some(live) = self.entries.last() {
            return Some(Cow::Borrowed(live));
        }
        let gate = self.cold.gate_count().checked_sub(1)?;
        self.cold_gate(gate, &mut Plain::default())
            .pop()
            .map(Cow::Owned)
    }

    #[must_use]
    pub const fn holds_turn(&self) -> bool {
        self.tally.turn_entries > 0
    }

    #[must_use]
    pub const fn last_close(&self) -> Option<(usize, Outcome)> {
        self.tally.last_close
    }

    #[must_use]
    pub fn templates(&self) -> &[Hash] {
        &self.tally.templates
    }

    pub fn chunk_keys(&self) -> impl Iterator<Item = ChunkKey> + '_ {
        self.chunks.values().copied()
    }

    fn cold_gate(&self, gate: usize, plain: &mut Plain) -> Vec<LiveEntry> {
        let meta = self.gates.get(gate).expect("a packed gate has its meta");
        let entries = decode_entries(self.cold.body(gate, plain))
            .unwrap_or_else(|error| panic!("a packed gate decodes as it was encoded: {error}"));
        entries
            .into_iter()
            .enumerate()
            .map(|(index, entry)| LiveEntry {
                at: At {
                    seq: meta.seq,
                    entry: index as u64,
                },
                turn: meta.turn,
                entry,
            })
            .collect()
    }

    fn freeze(&mut self, end: usize) {
        let start = self.cold.gate_count();
        if end <= start {
            return;
        }
        let mut body = Vec::new();
        let mut from = 0;
        for gate in self.gates.iter().take(end).skip(start) {
            let count = self.entries[from..]
                .iter()
                .take_while(|live| live.at.seq == gate.seq)
                .count();
            self.cold.push(&self.entries[from..from + count], &mut body);
            from += count;
        }
        self.entries.drain(..from);
        if self.entries.capacity() > 4 * self.entries.len() + 256 {
            self.entries.shrink_to(2 * self.entries.len() + 64);
        }
    }

    fn settle(&mut self) {
        if self.tally.unordered {
            return;
        }
        let Some(last) = self.gates.last() else {
            return;
        };
        let turn = last.turn;
        let end = self.gates.len()
            - self
                .gates
                .iter()
                .rev()
                .take_while(|gate| gate.turn == turn)
                .count();
        self.freeze(end);
    }

    fn thaw(&mut self) {
        if self.cold.gate_count() == 0 {
            return;
        }
        let mut all = Vec::with_capacity(self.len());
        let mut plain = Plain::default();
        for gate in 0..self.cold.gate_count() {
            all.extend(self.cold_gate(gate, &mut plain));
        }
        all.append(&mut self.entries);
        self.entries = all;
        self.cold = Cold::default();
    }

    #[must_use]
    pub fn gates(&self) -> &Gates {
        &self.gates
    }

    #[must_use]
    pub fn seen(&self, id: &ClientId) -> bool {
        self.seen.contains(id)
    }

    #[must_use]
    pub fn seen_ids(&self) -> Vec<ClientId> {
        self.seen.sorted()
    }

    #[must_use]
    pub const fn template(&self) -> Option<Hash> {
        self.template
    }

    #[must_use]
    pub fn tools(&self) -> Option<&[String]> {
        self.tools.as_deref()
    }

    #[must_use]
    pub fn indexed(&self) -> Option<&[String]> {
        self.indexed.as_deref()
    }

    pub fn retable(
        &mut self,
        names: &[String],
        unlisted: impl Fn(&str, &str, &[u8]) -> Result<Block, String>,
    ) -> Result<(), LiveError> {
        if self.indexed.as_deref() == Some(names) {
            return Ok(());
        }
        self.thaw();
        let mut retabled = Vec::new();
        let mut table = self.indexed.as_deref();
        let fixed = table.is_some();
        for (at, live) in self.entries.iter().enumerate() {
            match &live.entry {
                Entry::Tools(logged) if !fixed => table = Some(logged),
                Entry::Output { blocks, .. } => {
                    let Some(table) = table else {
                        continue;
                    };
                    for (index, block) in blocks.iter().enumerate() {
                        let Block::ToolUse { id, tool, input } = block else {
                            continue;
                        };
                        let name = usize::try_from(*tool)
                            .ok()
                            .and_then(|tool| table.get(tool))
                            .ok_or(LiveError::Untabled {
                                seq: live.at.seq,
                                tool: *tool,
                            })?;
                        let moved = match names.iter().position(|known| known == name) {
                            Some(known) => Retabled::Index(known as u64),
                            None => Retabled::Block(
                                unlisted(id, name, input).map_err(LiveError::Unlisted)?,
                            ),
                        };
                        retabled.push((at, index, moved));
                    }
                }
                _ => {}
            }
        }
        for (at, index, moved) in retabled {
            let Some(LiveEntry {
                entry: Entry::Output { blocks, .. },
                ..
            }) = self.entries.get_mut(at)
            else {
                continue;
            };
            let Some(block) = blocks.get_mut(index) else {
                continue;
            };
            match (moved, block) {
                (Retabled::Index(known), Block::ToolUse { tool, .. }) => *tool = known,
                (Retabled::Block(native), block) => *block = native,
                (Retabled::Index(_), _) => {}
            }
        }
        self.indexed = Some(names.to_vec());
        self.tally.tool_bound = self
            .entries
            .iter()
            .filter_map(|live| match &live.entry {
                Entry::Output { blocks, .. } => Some(blocks),
                _ => None,
            })
            .flatten()
            .filter_map(|block| match block {
                Block::ToolUse { tool, .. } => Some(tool.saturating_add(1)),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        self.settle();
        assert_eq!(
            self.indexed.as_deref(),
            Some(names),
            "the live context indexes the new table"
        );
        Ok(())
    }

    #[must_use]
    pub fn chunk(&self, hash: &Hash) -> Option<ChunkKey> {
        self.chunks.get(hash).copied()
    }

    #[must_use]
    pub fn compressed(&self, seq: u64) -> Option<u64> {
        self.gates.find(seq).and_then(|gate| gate.compressed)
    }

    pub const fn index(&mut self) -> &mut ContentIndex {
        &mut self.index
    }

    #[must_use]
    pub const fn stored(&self) -> u64 {
        self.stored
    }

    pub fn apply_stored(&mut self, decoded: Decoded, stored: u64) -> Result<(), LiveError> {
        self.apply_stored_inner(decoded, stored, true)
    }

    pub(crate) fn apply_stored_inner(
        &mut self,
        decoded: Decoded,
        stored: u64,
        record_index: bool,
    ) -> Result<(), LiveError> {
        let before = self.gates.len();
        self.apply_inner(decoded, record_index)?;
        assert!(self.gates.len() <= before + 1, "one gate applies at a time");
        self.stored += stored;
        Ok(())
    }

    pub(crate) fn set_index(&mut self, index: ContentIndex) {
        self.index = index;
    }

    #[must_use]
    pub fn resident(&self) -> usize {
        self.resident + self.index.index_bytes()
    }

    #[must_use]
    pub fn entry(&self, seq: u64, entry: u64) -> Option<Cow<'_, LiveEntry>> {
        if let Ok(at) = self
            .entries
            .binary_search_by_key(&(seq, entry), |live| (live.at.seq, live.at.entry))
        {
            return Some(Cow::Borrowed(&self.entries[at]));
        }
        let gate = self
            .gates
            .position(seq)
            .filter(|gate| *gate < self.cold.gate_count())?;
        let index = usize::try_from(entry).ok()?;
        let mut last = self.cold.last.0.take().unwrap_or_default();
        if last.gate != Some(gate) {
            last.held = self.cold_gate(gate, &mut last.plain);
            last.gate = Some(gate);
        }
        let found = last.held.get(index).cloned().map(Cow::Owned);
        drop(self.cold.last.0.put(last));
        found
    }

    fn names_inline(&self, seq: u64, entry: u64) -> bool {
        if let Ok(at) = self
            .entries
            .binary_search_by_key(&(seq, entry), |live| (live.at.seq, live.at.entry))
        {
            return holds_inline(&self.entries[at].entry);
        }
        let Some(gate) = self
            .gates
            .position(seq)
            .filter(|gate| *gate < self.cold.gate_count())
        else {
            return false;
        };
        self.cold.inline(gate, entry).unwrap_or_else(|| {
            self.entry(seq, entry)
                .is_some_and(|live| holds_inline(&live.entry))
        })
    }

    #[must_use]
    pub fn resolve<'a>(&'a self, content: &'a Content) -> Cow<'a, Content> {
        let Content::Same { seq, entry } = content else {
            return Cow::Borrowed(content);
        };
        match self.entry(*seq, *entry) {
            Some(Cow::Borrowed(live)) => Cow::Borrowed(live.entry.content().unwrap_or(content)),
            Some(Cow::Owned(live)) => {
                into_content(live.entry).map_or(Cow::Borrowed(content), Cow::Owned)
            }
            None => Cow::Borrowed(content),
        }
    }

    #[must_use]
    pub fn open_calls(&self) -> Vec<(u64, u64, u64)> {
        self.open_calls_with(|blocks, at| matches!(blocks.get(at), Some(Block::ToolUse { .. })))
    }

    #[must_use]
    pub fn open_calls_with(&self, uses: impl Fn(&[Block], usize) -> bool) -> Vec<(u64, u64, u64)> {
        let Some(open) = self.gates.last().filter(|gate| gate.kind != Kind::Reply) else {
            return Vec::new();
        };
        let turn = open.turn;
        let mut effect = None;
        let mut first_seq = open.seq;
        for gate in self.gates.iter().rev().take_while(|gate| gate.turn == turn) {
            first_seq = gate.seq;
            if effect.is_none() && gate.kind == Kind::Effect {
                effect = Some(gate.seq);
            }
        }
        let Some(effect) = effect else {
            return Vec::new();
        };
        let mut calls = Vec::new();
        let mut done = HashSet::new();
        debug_assert!(
            self.cold.gate_count() <= self.gates.partition_point(first_seq),
            "the open turn's entries are held decoded"
        );
        let start = self.entries.partition_point(|live| live.at.seq < first_seq);
        for live in &self.entries[start..] {
            if live.turn != turn {
                continue;
            }
            match &live.entry {
                Entry::Output { call, blocks } => {
                    // A new model output proves every earlier round's tool calls already settled
                    // (even if settled via a rendered decision without an Entry::Result).
                    calls.clear();
                    if live.at.seq <= effect {
                        for block in 0..blocks.len() {
                            if uses(blocks, block) {
                                calls.push((effect, *call, block as u64));
                            }
                        }
                    }
                }
                Entry::Result { call, block, .. } => {
                    done.insert((*call, *block));
                }
                _ => {}
            }
        }
        calls.retain(|(_, call, block)| !done.contains(&(*call, *block)));
        calls
    }

    fn reset(&mut self) {
        self.gates.clear();
        self.cold = Cold::default();
        self.entries.clear();
        self.tally = Tally::default();
        self.index = ContentIndex::default();
        self.chunks.clear();
        self.seen.clear();
        self.template = None;
        self.resident = 0;
        self.stored = 0;
        self.tools = None;
        self.runs = sections::IndexRuns::default();
    }

    pub fn apply(&mut self, decoded: Decoded) -> Result<(), LiveError> {
        self.apply_inner(decoded, true)
    }

    fn apply_inner(&mut self, decoded: Decoded, record_index: bool) -> Result<(), LiveError> {
        let Decoded {
            header,
            entries,
            compressed,
            ..
        } = decoded;
        let Header {
            kind,
            epoch,
            seq,
            turn,
        } = header;
        let expected = match self.gates.last() {
            Some(gate) => gate.seq + 1,
            None if self.head.last == 0 => 1,
            None => self.head.first(),
        };
        if seq != expected {
            return Err(LiveError::Gap { expected, got: seq });
        }
        if kind == Kind::Compaction {
            self.reset();
        } else if let Some(last) = self.gates.last() {
            if turn > last.turn {
                self.settle();
            } else if turn < last.turn && !self.tally.unordered {
                self.thaw();
                self.tally.unordered = true;
            }
        }
        let mut ord = 0_u32;
        for (index, entry) in entries.into_iter().enumerate() {
            let at = At {
                seq,
                entry: index as u64,
            };
            for content in contents(&entry) {
                self.check(content, at, &mut ord)?;
                if record_index {
                    self.index.record(content, at);
                }
                if let Content::Inline(bytes) = content {
                    self.resident += bytes.len();
                }
            }
            match &entry {
                Entry::Input { id, .. } => {
                    self.seen.insert(*id);
                }
                Entry::Seen(ids) => self.seen.extend_ids(ids.iter().map(|(_, id)| *id)),
                Entry::Template(digest) => {
                    self.template = Some(*digest);
                    if !self.tally.templates.contains(digest) {
                        self.tally.templates.push(*digest);
                    }
                }
                Entry::Tools(names) => {
                    self.tools = Some(names.clone());
                    if !self.tally.logged.contains(names) {
                        self.tally.logged.push(names.clone());
                    }
                }
                Entry::Summary(_) => self.tally.summaries += 1,
                Entry::Close(outcome) => self.tally.last_close = Some((self.len(), *outcome)),
                Entry::Output { blocks, .. } => {
                    for block in blocks {
                        if let Block::ToolUse { tool, .. } = block {
                            self.tally.tool_bound =
                                self.tally.tool_bound.max(tool.saturating_add(1));
                        }
                    }
                }
                Entry::Result { .. } | Entry::Value { .. } => {}
            }
            if matches!(
                entry,
                Entry::Input { .. }
                    | Entry::Output { .. }
                    | Entry::Result { .. }
                    | Entry::Value { .. }
            ) {
                self.tally.turn_entries += 1;
            }
            self.entries.push(LiveEntry { at, turn, entry });
        }
        self.gates.push(GateMeta {
            seq,
            kind,
            epoch,
            turn,
            compressed,
        });
        self.head = Head {
            epoch: self.head.epoch.max(epoch),
            last: seq,
            root: if kind == Kind::Compaction {
                seq
            } else {
                self.head.root
            },
            deferred_base: 0,
        };
        Ok(())
    }

    fn check(&mut self, content: &Content, at: At, ord: &mut u32) -> Result<(), LiveError> {
        match content {
            Content::Same { seq, entry } => {
                let earlier = At {
                    seq: *seq,
                    entry: *entry,
                };
                if earlier.seq > at.seq || (earlier.seq == at.seq && earlier.entry >= at.entry) {
                    return Err(LiveError::Dangling {
                        seq: *seq,
                        entry: *entry,
                    });
                }
                if !self.names_inline(*seq, *entry) {
                    return Err(LiveError::Dangling {
                        seq: *seq,
                        entry: *entry,
                    });
                }
            }
            Content::Chunks { chunks, .. } => {
                for chunk in chunks {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        self.chunks.entry(chunk.hash)
                    {
                        slot.insert(ChunkKey {
                            seq: at.seq,
                            ord: *ord,
                            hash: chunk.hash,
                        });
                        self.stored = self.stored.saturating_add(chunk.len);
                        *ord += 1;
                    }
                }
            }
            Content::Inline(_) | Content::Workspace { .. } => {}
        }
        Ok(())
    }
}

const fn content_reserve(content: &Content) -> usize {
    match content {
        Content::Inline(bytes) => 12 + bytes.len(),
        Content::Chunks { chunks, .. } => 24 + chunks.len().saturating_mul(44),
        Content::Same { .. } => 24,
        Content::Workspace { path, .. } => 80 + path.len(),
    }
}

fn contents(entry: &Entry) -> impl Iterator<Item = &Content> {
    entry.content().into_iter()
}

pub struct Resume {
    session_key: u64,
    live: Option<LiveContext>,
    failed: Option<LiveError>,
    read: u64,
    templates: Vec<(Hash, Vec<u8>)>,
    chunks: Vec<(ChunkKey, Vec<u8>)>,
    prefetch_chunks: bool,
}

impl Resume {
    #[must_use]
    pub const fn new(session_key: u64) -> Self {
        Self {
            session_key,
            live: None,
            failed: None,
            read: 0,
            templates: Vec::new(),
            chunks: Vec::new(),
            prefetch_chunks: false,
        }
    }

    #[must_use]
    pub const fn with_chunks(session_key: u64) -> Self {
        Self {
            session_key,
            live: None,
            failed: None,
            read: 0,
            templates: Vec::new(),
            chunks: Vec::new(),
            prefetch_chunks: true,
        }
    }

    pub fn take_templates(&mut self) -> Vec<(Hash, Vec<u8>)> {
        std::mem::take(&mut self.templates)
    }

    pub fn take_chunks(&mut self) -> Vec<(ChunkKey, Vec<u8>)> {
        std::mem::take(&mut self.chunks)
    }

    #[must_use]
    pub const fn read(&self) -> u64 {
        self.read
    }

    pub fn finish(self, head: Head) -> Result<LiveContext, LiveError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        let mut live = self.live.unwrap_or_else(|| LiveContext::new(head));
        let last = live.gates.last().map_or(0, |gate| gate.seq);
        if last != head.last {
            return Err(LiveError::Head { head, last });
        }
        live.head = head.deferring(live.compacted());
        Ok(live)
    }
}

impl LiveSink for Resume {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.live = Some(LiveContext::new(head));
        Ok(())
    }

    fn gate(&mut self, _seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.read += record.len() as u64;
        let Some(live) = self.live.as_mut() else {
            return Err(StoreError::Backend(
                "a gate arrived before the head".to_owned(),
            ));
        };
        let applied = decode(self.session_key, record)
            .map_err(LiveError::from)
            .and_then(|decoded| live.apply_stored(decoded, record.len() as u64));
        if let Err(error) = applied {
            let text = error.to_string();
            self.failed = Some(error);
            return Err(StoreError::Backend(text));
        }
        Ok(())
    }

    fn gate_plain(&mut self, _seq: u64, gate: &crate::delta::PlainGate) -> Result<(), StoreError> {
        self.read += gate.len();
        let Some(live) = self.live.as_mut() else {
            return Err(StoreError::Backend(
                "a gate arrived before the head".to_owned(),
            ));
        };
        let applied = gate
            .decoded()
            .map_err(LiveError::from)
            .and_then(|decoded| live.apply_stored(decoded, gate.len()));
        if let Err(error) = applied {
            let text = error.to_string();
            self.failed = Some(error);
            return Err(StoreError::Backend(text));
        }
        Ok(())
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.templates.push((digest, body.to_vec()));
        Ok(())
    }

    fn wants_chunks(&self) -> bool {
        self.prefetch_chunks
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.push((key, body.to_vec()));
        Ok(())
    }

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        self.chunks.push((key, body));
        Ok(())
    }
}

#[cfg(test)]
mod open_calls_tests {
    use super::*;
    use crate::wire::{Block, Content, Decoded, Entry, Header, Kind, Status};

    fn tool_use(id: &str) -> Block {
        Block::ToolUse {
            id: id.to_owned(),
            tool: 0,
            input: b"{}".to_vec(),
        }
    }

    fn gate(seq: u64, kind: Kind, turn: u64, entries: Vec<Entry>) -> Decoded {
        Decoded {
            header: Header {
                kind,
                epoch: 1,
                seq,
                turn,
            },
            entries,
            compressed: None,
            chunked: false,
        }
    }

    #[test]
    fn open_calls_only_reports_latest_round_not_earlier_rendered_rounds() {
        let mut live = LiveContext::default();
        // Round 0: tool_use settled via ClaudeDecision::Rendered (no Entry::Result written)
        live.apply(gate(
            1,
            Kind::AtRisk,
            1,
            vec![Entry::Output {
                call: 0,
                blocks: vec![tool_use("toolu_round0")],
            }],
        ))
        .unwrap();
        // Round 1: gated effect tool_use still in flight when session reopens
        live.apply(gate(
            2,
            Kind::Effect,
            1,
            vec![Entry::Output {
                call: 1,
                blocks: vec![tool_use("toolu_round1_a"), tool_use("toolu_round1_b")],
            }],
        ))
        .unwrap();
        live.apply(gate(
            3,
            Kind::AtRisk,
            1,
            vec![Entry::Result {
                call: 1,
                block: 0,
                status: Status::Ok,
                content: Content::Inline(b"ok".to_vec()),
            }],
        ))
        .unwrap();

        let open = live.open_calls_with(|blocks, idx| matches!(blocks.get(idx), Some(Block::ToolUse { .. })));
        assert_eq!(
            open,
            vec![(2, 1, 1)],
            "must report only unfinished block 1 of latest round (call=1), never earlier round call=0"
        );

        // Round 2 arrives after the earlier Effect gate -> zero open calls
        live.apply(gate(
            4,
            Kind::AtRisk,
            1,
            vec![Entry::Output {
                call: 2,
                blocks: vec![tool_use("toolu_round2")],
            }],
        ))
        .unwrap();
        let open_after = live.open_calls_with(|blocks, idx| matches!(blocks.get(idx), Some(Block::ToolUse { .. })));
        assert!(open_after.is_empty());
    }
}
