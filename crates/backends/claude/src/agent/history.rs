use crate::durability_rt::EncodedPayload;
use crate::{
    ClaudeError, ContentBlock, Encoded, Message, MessageDigests, MessageLayout, MessageView,
    OutputConfig, PlannedMessage, Role, Splice, ToolResultContent, WireMessage, WireStamp,
};
use memchr::memmem::Finder;
use nanocode_sync::{SharedStr, SwapOption};
use nanocode_sys::TipVec;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    collections::HashSet,
    ops::{Deref, DerefMut},
    sync::{
        Arc, LazyLock, OnceLock, Weak,
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
};

pub(super) struct HistoryMessage(Arc<Entry>, usize);

impl Clone for HistoryMessage {
    #[inline]
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0), self.1)
    }

    #[inline]
    fn clone_from(&mut self, source: &Self) {
        if !Arc::ptr_eq(&self.0, &source.0) {
            self.0 = Arc::clone(&source.0);
        }
        self.1 = source.1;
    }
}

static HISTORY_LISTS: AtomicU64 = AtomicU64::new(0);

fn fresh_stamp() -> WireStamp {
    WireStamp::new(HISTORY_LISTS.fetch_add(1, Ordering::Relaxed), 0)
}

pub(super) fn fresh_list_id() -> u64 {
    HISTORY_LISTS.fetch_add(1, Ordering::Relaxed)
}

pub(super) struct History {
    messages: Messages,
    stamp: WireStamp,
    mirrors: Option<(WireStamp, usize)>,
}

#[derive(Clone)]
enum Messages {
    Owned(Vec<HistoryMessage>),
    Shared(TipVec<HistoryMessage>),
}

impl Messages {
    fn as_slice(&self) -> &[HistoryMessage] {
        match self {
            Self::Owned(messages) => messages,
            Self::Shared(messages) => messages.as_slice(),
        }
    }

    fn tip(&mut self) -> &mut TipVec<HistoryMessage> {
        if let Self::Owned(messages) = self {
            *self = Self::Shared(TipVec::from_vec(std::mem::take(messages)));
        }
        match self {
            Self::Shared(messages) => messages,
            Self::Owned(_) => unreachable!("an owned history list became shared"),
        }
    }

    fn vec(&mut self) -> &mut Vec<HistoryMessage> {
        if let Self::Shared(messages) = self {
            *self = Self::Owned(std::mem::take(messages).into_vec());
        }
        match self {
            Self::Owned(messages) => messages,
            Self::Shared(_) => unreachable!("a shared history list became owned"),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [HistoryMessage] {
        match self {
            Self::Owned(messages) => messages,
            Self::Shared(messages) => messages.as_mut_slice(),
        }
    }

    fn into_vec(self) -> Vec<HistoryMessage> {
        match self {
            Self::Owned(messages) => messages,
            Self::Shared(messages) => messages.into_vec(),
        }
    }
}

impl History {
    fn bump_edits(&mut self) {
        self.stamp.edits += 1;
    }

    pub(super) const fn wire_stamp(&self) -> WireStamp {
        self.stamp
    }

    pub(super) const fn mirrors(&self) -> Option<(WireStamp, usize)> {
        self.mirrors
    }

    pub(super) fn shares(&self, stamp: WireStamp, len: usize) -> Option<usize> {
        let shared = match self.mirrors {
            _ if stamp == self.stamp => len,
            Some((mirrored, upto))
                if mirrored == stamp
                    || crate::sim::mutated(crate::sim::Mutation::HistoryMirrorShared) =>
            {
                upto.min(len)
            }
            _ => return None,
        };
        Some(shared.min(self.len()))
    }

    pub(super) fn set_stamp(&mut self, stamp: WireStamp) {
        self.stamp = stamp;
        self.mirrors = None;
    }

    pub(super) fn begin_edit_batch(&mut self) {
        self.stamp.prev_edits = self.stamp.edits;
        self.stamp.edit_floor = usize::MAX;
    }

    fn record_edit_at(&mut self, index: usize) {
        if self.stamp.edit_floor == usize::MAX {
            self.stamp.prev_edits = self.stamp.edits;
            self.stamp.edit_floor = index;
        } else {
            self.stamp.edit_floor = self.stamp.edit_floor.min(index);
        }
        self.bump_edits();
        self.mirrors = None;
    }

    pub(super) fn refill(&mut self, source: &Self) {
        let stale = crate::sim::mutated(crate::sim::Mutation::HistoryMirrorStale);
        let mirrored = crate::sim::mutated(crate::sim::Mutation::HistoryMirrorShared);
        let shared = match (self.mirrors, source.mirrors) {
            (Some((stamp, upto)), _) if stamp == source.stamp || stale => Some(upto),
            (_, Some((stamp, upto))) if stamp == self.stamp => Some(upto),
            (Some((mine, upto)), Some((theirs, through))) if mine == theirs || mirrored => {
                Some(upto.min(through))
            }
            _ => None,
        }
        .filter(|upto| *upto <= self.len() && *upto <= source.len());
        match shared {
            Some(upto) => {
                let tail = self.get(upto..).unwrap_or_default();
                let fresh = source.get(upto..).unwrap_or_default();
                let same = upto
                    + tail
                        .iter()
                        .zip(fresh)
                        .take_while(|(kept, message)| kept.same(message))
                        .count();
                if same < self.len() {
                    self.bump_edits();
                }
                match &source.messages {
                    Messages::Shared(messages) if !stale && !mirrored => {
                        self.messages = Messages::Shared(messages.clone());
                    }
                    _ => {
                        let messages = self.messages.tip();
                        messages.truncate(same);
                        for message in source.get(same..).unwrap_or_default() {
                            messages.push_with(message.clone(), HistoryMessage::same);
                        }
                    }
                }
            }
            None => {
                self.messages = match &source.messages {
                    Messages::Shared(messages) => Messages::Shared(messages.clone()),
                    Messages::Owned(messages) => {
                        Messages::Shared(TipVec::from_vec(messages.clone()))
                    }
                };
                self.bump_edits();
            }
        }
        self.mirrors = Some((source.stamp, source.len()));
        assert_eq!(
            self.len(),
            source.len(),
            "a refilled history holds its source's messages"
        );
        assert!(
            self.last().map(|last| last.1) == source.last().map(|last| last.1),
            "a refilled history ends where its source ends"
        );
    }

    pub(super) fn push(&mut self, message: HistoryMessage) {
        self.messages.tip().push_with(message, HistoryMessage::same);
    }

    pub(super) fn pop(&mut self) -> Option<HistoryMessage> {
        let popped = match &mut self.messages {
            Messages::Owned(messages) => messages.pop(),
            Messages::Shared(messages) => messages.pop(),
        };
        if popped.is_some() {
            self.bump_edits();
            let len = self.len();
            if let Some((_, upto)) = &mut self.mirrors {
                *upto = (*upto).min(len);
            }
        }
        popped
    }

    pub(super) fn into_vec(self) -> Vec<HistoryMessage> {
        self.messages.into_vec()
    }

    pub(super) fn vec_mut(&mut self) -> &mut Vec<HistoryMessage> {
        self.bump_edits();
        self.mirrors = None;
        self.messages.vec()
    }

    pub(super) fn push_before_tail(&mut self, run: usize, message: HistoryMessage) {
        self.push(message);
        if run == 0 {
            return;
        }
        let at = self.len() - 1 - run;
        self.messages.as_mut_slice()[at..].rotate_right(1);
        self.record_edit_at(at);
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn replace_at(&mut self, index: usize, message: HistoryMessage) {
        self.messages.as_mut_slice()[index] = message;
        self.record_edit_at(index);
    }

    pub(super) fn edit_in_place_tracked<R>(
        &mut self,
        edit: impl FnOnce(&mut [HistoryMessage], &mut bool) -> (R, usize),
    ) -> R {
        let mut changed = false;
        let (result, floor) = edit(self.messages.as_mut_slice(), &mut changed);
        if changed {
            self.record_edit_at(floor);
        }
        result
    }
}

impl Default for History {
    fn default() -> Self {
        Self::from(Vec::new())
    }
}

impl From<Vec<HistoryMessage>> for History {
    fn from(mut messages: Vec<HistoryMessage>) -> Self {
        let len = messages.len();
        if messages.capacity() > len + (len >> 3) + 1024 {
            messages.shrink_to_fit();
        }
        Self {
            messages: Messages::Shared(TipVec::from_vec(messages)),
            stamp: fresh_stamp(),
            mirrors: None,
        }
    }
}

impl From<&[HistoryMessage]> for History {
    fn from(messages: &[HistoryMessage]) -> Self {
        Self::from(messages.to_vec())
    }
}

impl Clone for History {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            stamp: fresh_stamp(),
            mirrors: Some((self.stamp, self.len())),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.refill(source);
    }
}

impl Deref for History {
    type Target = [HistoryMessage];

    fn deref(&self) -> &[HistoryMessage] {
        self.messages.as_slice()
    }
}

impl DerefMut for History {
    fn deref_mut(&mut self) -> &mut [HistoryMessage] {
        self.bump_edits();
        self.mirrors = None;
        self.messages.as_mut_slice()
    }
}

impl Extend<HistoryMessage> for History {
    fn extend<I: IntoIterator<Item = HistoryMessage>>(&mut self, messages: I) {
        for message in messages {
            self.push(message);
        }
    }
}

impl IntoIterator for History {
    type Item = HistoryMessage;
    type IntoIter = std::vec::IntoIter<HistoryMessage>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl FromIterator<HistoryMessage> for History {
    fn from_iter<I: IntoIterator<Item = HistoryMessage>>(messages: I) -> Self {
        Self::from(messages.into_iter().collect::<Vec<_>>())
    }
}

impl<'a> IntoIterator for &'a History {
    type Item = &'a HistoryMessage;
    type IntoIter = std::slice::Iter<'a, HistoryMessage>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for History {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Serialize for History {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (**self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for History {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::from)
    }
}

static WIRE_IDS: AtomicUsize = AtomicUsize::new(0);

static PAGINGS: AtomicU64 = AtomicU64::new(0);

const CLEARED_WIRE: usize = 1 << (usize::BITS - 1);

fn wire_id() -> usize {
    WIRE_IDS.fetch_add(1, Ordering::Relaxed)
}

const SAME_WIRE_KNOWN: u32 = 1 << 0;
const SAME_WIRE: u32 = 1 << 1;
const COMPANIONS_KNOWN: u32 = 1 << 2;
const COMPANIONS: u32 = 1 << 3;
const STORED: u32 = 1 << 4;
const WIRE_CLEARED: u32 = 1 << 5;
const INDEXED_AT_RECORD: u32 = 1 << 6;
const HOLD_SETTLED: u32 = 1 << 7;
const LAYOUT_PLAIN: u32 = 1 << 8;
const TURN_START_KNOWN: u32 = 1 << 9;
const TURN_START: u32 = 1 << 10;
const COMPACTED_KNOWN: u32 = 1 << 11;
const COMPACTED: u32 = 1 << 12;
const OWNER_ENCODED: u32 = 1 << 13;
const ROLE_SHIFT: u32 = 14;
const ROLE_MASK: u32 = 3 << ROLE_SHIFT;
const IMAGES_SHIFT: u32 = 16;
const IMAGES_MASK: u32 = 3 << IMAGES_SHIFT;
const IMAGES_TAG_ZERO: u32 = 1 << IMAGES_SHIFT;
const IMAGES_TAG_HOT: u32 = 2 << IMAGES_SHIFT;
const RESULTS_SHIFT: u32 = 18;
const RESULTS_MASK: u32 = 3 << RESULTS_SHIFT;
const RESULTS_TAG_EMPTY: u32 = 1 << RESULTS_SHIFT;
const RESULTS_TAG_SINGLE: u32 = 2 << RESULTS_SHIFT;
const RESULTS_TAG_HOT: u32 = 3 << RESULTS_SHIFT;
const SINGLE_BLOCK_SHIFT: u32 = 20;
const SINGLE_BLOCK_MASK: u32 = 0xfff << SINGLE_BLOCK_SHIFT;
const IMAGES_UNKNOWN: u32 = u32::MAX;

const fn encode_role(role: Role) -> u32 {
    match role {
        Role::User => 0 << ROLE_SHIFT,
        Role::Assistant => 1 << ROLE_SHIFT,
        Role::System => 2 << ROLE_SHIFT,
    }
}

const fn decode_role(flags: u32) -> Role {
    match (flags & ROLE_MASK) >> ROLE_SHIFT {
        0 => Role::User,
        1 => Role::Assistant,
        _ => Role::System,
    }
}

enum Content {
    Wire(SharedStr),
    Zstd(Arc<[u8]>),
    Full(Box<(EncodedPayload, Option<Box<Stored>>)>),
    Paged(Box<(Arc<str>, EncodedPayload)>),
    Stored(Box<Stored>),
}

fn read_external(chunk: &crate::ExternalChunk, start: u32, end: u32) -> String {
    chunk
        .read_range(start as usize..end as usize)
        .expect("an external wire chunk is readable")
}

fn compress_wire(bytes: &[u8]) -> Arc<[u8]> {
    Arc::from(
        nanocode_zstd::compress(bytes, nanocode_gatelog::LEVEL_MIN)
            .expect("a wire message compresses"),
    )
}

fn decompress_wire(bytes: &[u8]) -> String {
    crate::sim::record_zstd_decompress();
    let size = match nanocode_zstd::parse_frame_header(bytes) {
        Ok(nanocode_zstd::FrameHeader::Zstandard(header)) => header.content_size,
        _ => None,
    }
    .expect("a compressed wire frame records its size");
    let mut decoder = nanocode_zstd::StreamingDecoder::new(nanocode_zstd::DecoderOptions {
        max_output_size: Some(usize::try_from(size).expect("a wire message fits memory")),
        single_frame: true,
        ..nanocode_zstd::DecoderOptions::default()
    });
    decoder.push(bytes).expect("a compressed wire decompresses");
    decoder.finish().expect("a compressed wire frame finishes");
    String::from_utf8(decoder.take_output()).expect("a compressed wire holds UTF-8 JSON")
}

const WORDS: [&str; 14] = [
    super::DEVELOPER_NOTICE_OPEN,
    "image",
    "document",
    "thinking",
    "compaction",
    "tool_",
    "tool_use",
    "server_tool_use",
    "tool_search_tool_result",
    "mcp_tool_",
    "_tool_result",
    "ToolSearch",
    "tool_reference",
    super::COMPACT_CONTINUED,
];

const NOTICE_AT: usize = 0;

fn word_at(text: &str) -> Option<usize> {
    match text {
        super::DEVELOPER_NOTICE_OPEN => Some(NOTICE_AT),
        "image" => Some(1),
        "document" => Some(2),
        "thinking" => Some(3),
        "compaction" => Some(4),
        "tool_" => Some(5),
        "tool_use" => Some(6),
        "server_tool_use" => Some(7),
        "tool_search_tool_result" => Some(8),
        "mcp_tool_" => Some(9),
        "_tool_result" => Some(10),
        "ToolSearch" => Some(11),
        "tool_reference" => Some(12),
        super::COMPACT_CONTINUED => Some(13),
        _ => None,
    }
}

const WORDS_KNOWN: u32 = 1 << 16;
const PAGED_MARK: u32 = 1 << 17;
const STORED_MARK: u32 = 1 << 18;
const HAS_OUTPUT_MARK: u32 = 1 << 19;

const RESIDENT_BITS: u32 =
    (1 << 0) | (1 << 4) | (1 << 7) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 13);

const fn scan_hash2(a: u8, b: u8) -> usize {
    (((a as usize) << 6) ^ (b as usize)) & 2047
}

const fn build_scan_shift() -> [u8; 2048] {
    let prefixes: [&[u8; 5]; 8] = [
        b"<syst", b"image", b"docum", b"think", b"compa", b"tool_", b"ToolS", b"This ",
    ];
    let mut table = [4_u8; 2048];
    let mut p = 0;
    while p < prefixes.len() {
        let pat = prefixes[p];
        let mut j = 0;
        while j < 4 {
            let h = scan_hash2(pat[j], pat[j + 1]);
            let shift = (3 - j) as u8;
            if shift < table[h] {
                table[h] = shift;
            }
            j += 1;
        }
        p += 1;
    }
    table
}

const SCAN_SHIFT: [u8; 2048] = build_scan_shift();

#[derive(Clone, Copy)]
pub(crate) struct Scan {
    raw: u32,
    escaped: u32,
    resident: bool,
}

impl Scan {
    pub(crate) const fn json_words(self) -> u32 {
        self.escaped | WORDS_KNOWN
    }

    pub(crate) const fn resident(self) -> bool {
        self.resident
    }
}

#[inline(always)]
fn scan_check_at(
    bytes: &[u8],
    i: usize,
    raw: &mut u32,
    escaped: &mut u32,
    resident_doc: &mut bool,
) {
    let at = i - 4;
    match (bytes[i - 1], bytes[i]) {
        (b's', b't') => {
            if bytes[at..].starts_with(b"<system-reminder>") {
                if bytes.get(at + 17) == Some(&b'\n') {
                    *raw |= 1 << 0;
                } else if bytes[at + 17..].starts_with(br"\n") {
                    *escaped |= 1 << 0;
                }
            }
        }
        (b'g', b'e') => {
            if *raw & (1 << 1) == 0 && bytes[at..].starts_with(b"image") {
                *raw |= 1 << 1;
                *escaped |= 1 << 1;
            }
        }
        (b'u', b'm') => {
            if bytes[at..].starts_with(b"document") {
                *raw |= 1 << 2;
                *escaped |= 1 << 2;
                if !*resident_doc
                    && at >= 1
                    && bytes[at - 1] == b'"'
                    && bytes.get(at + 8) == Some(&b'"')
                {
                    *resident_doc = true;
                }
            }
        }
        (b'n', b'k') => {
            if *raw & (1 << 3) == 0 && bytes[at..].starts_with(b"thinking") {
                *raw |= 1 << 3;
                *escaped |= 1 << 3;
            }
        }
        (b'p', b'a') => {
            if *raw & (1 << 4) == 0 && bytes[at..].starts_with(b"compaction") {
                *raw |= 1 << 4;
                *escaped |= 1 << 4;
            }
        }
        (b'l', b'_') => {
            if bytes[at..].starts_with(b"tool_") {
                let mut found = 1 << 5;
                let tail = &bytes[at + 5..];
                if tail.starts_with(b"use") {
                    found |= 1 << 6;
                    if at >= 7 && bytes[at - 7..at] == *b"server_" {
                        found |= 1 << 7;
                    }
                } else if tail.starts_with(b"search_tool_result") {
                    found |= 1 << 8;
                } else if tail.starts_with(b"reference") {
                    found |= 1 << 12;
                } else if tail.starts_with(b"result") && at >= 1 && bytes[at - 1] == b'_' {
                    found |= 1 << 10;
                }
                if at >= 4 && bytes[at - 4..at] == *b"mcp_" {
                    found |= 1 << 9;
                }
                *raw |= found;
                *escaped |= found;
            }
        }
        (b'l', b'S') => {
            if *raw & (1 << 11) == 0 && bytes[at..].starts_with(b"ToolSearch") {
                *raw |= 1 << 11;
                *escaped |= 1 << 11;
            }
        }
        (b's', b' ') => {
            if *raw & (1 << 13) == 0 && bytes[at..].starts_with(super::COMPACT_CONTINUED.as_bytes())
            {
                *raw |= 1 << 13;
                *escaped |= 1 << 13;
            }
        }
        _ => {}
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
const fn teddy_luts() -> ([[u8; 16]; 3], [[u8; 16]; 3]) {
    let suffixes: [&[u8; 3]; 8] = [
        b"yst", b"age", b"cum", b"ink", b"mpa", b"ol_", b"olS", b"is ",
    ];
    let mut lo = [[0_u8; 16]; 3];
    let mut hi = [[0_u8; 16]; 3];
    let mut p = 0;
    while p < 8 {
        let bit = 1_u8 << p;
        let mut k = 0;
        while k < 3 {
            let c = suffixes[p][k];
            lo[k][(c & 0x0f) as usize] |= bit;
            hi[k][(c >> 4) as usize] |= bit;
            k += 1;
        }
        p += 1;
    }
    (lo, hi)
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
const TEDDY_LUTS: ([[u8; 16]; 3], [[u8; 16]; 3]) = teddy_luts();

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn load_v128(c: &[u8; 16]) -> core::arch::wasm32::v128 {
    core::arch::wasm32::u64x2(
        u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]),
        u64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]),
    )
}

pub(crate) fn scan(json: &str) -> Scan {
    let bytes = json.as_bytes();
    let len = bytes.len();
    let mut raw = 0_u32;
    let mut escaped = 0_u32;
    let mut resident_doc = false;
    let mut i = 4_usize;

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    if len >= 20 {
        use core::arch::wasm32::*;
        let lo0 = load_v128(&TEDDY_LUTS.0[0]);
        let hi0 = load_v128(&TEDDY_LUTS.1[0]);
        let lo1 = load_v128(&TEDDY_LUTS.0[1]);
        let hi1 = load_v128(&TEDDY_LUTS.1[1]);
        let lo2 = load_v128(&TEDDY_LUTS.0[2]);
        let hi2 = load_v128(&TEDDY_LUTS.1[2]);
        let mask0f = u8x16_splat(0x0f);
        let zero = u8x16_splat(0);

        let mut prev_buf = [0_u8; 16];
        prev_buf[14] = bytes[2];
        prev_buf[15] = bytes[3];
        let mut prev = load_v128(&prev_buf);

        let (chunks, _) = bytes[4..].as_chunks::<16>();
        for (idx, chunk) in chunks.iter().enumerate() {
            let v2 = load_v128(chunk);
            let v1 = i8x16_shuffle::<15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30>(
                prev, v2,
            );
            let v0 = i8x16_shuffle::<14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29>(
                prev, v2,
            );
            prev = v2;

            let m2 = v128_and(
                i8x16_swizzle(lo2, v128_and(v2, mask0f)),
                i8x16_swizzle(hi2, u8x16_shr(v2, 4)),
            );
            let m1 = v128_and(
                i8x16_swizzle(lo1, v128_and(v1, mask0f)),
                i8x16_swizzle(hi1, u8x16_shr(v1, 4)),
            );
            let hit12 = v128_and(m1, m2);
            if v128_any_true(hit12) {
                let m0 = v128_and(
                    i8x16_swizzle(lo0, v128_and(v0, mask0f)),
                    i8x16_swizzle(hi0, u8x16_shr(v0, 4)),
                );
                let hit = v128_and(hit12, m0);
                if v128_any_true(hit) {
                    let base = 4 + idx * 16;
                    let mut mask = u8x16_bitmask(u8x16_ne(hit, zero));
                    while mask != 0 {
                        let lane = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        scan_check_at(
                            bytes,
                            base + lane,
                            &mut raw,
                            &mut escaped,
                            &mut resident_doc,
                        );
                    }
                }
            }
        }
        i = 4 + chunks.len() * 16;
    }

    while i < len {
        let a = bytes[i - 1];
        let b = bytes[i];
        let shift = SCAN_SHIFT[scan_hash2(a, b)];
        if shift != 0 {
            i += usize::from(shift);
            continue;
        }
        scan_check_at(bytes, i, &mut raw, &mut escaped, &mut resident_doc);
        i += 1;
    }
    let resident = (raw & RESIDENT_BITS) != 0 || resident_doc;
    Scan {
        raw,
        escaped,
        resident,
    }
}

pub(crate) fn json_words(json: &str) -> u32 {
    scan(json).json_words()
}

fn escaped_words(json: &str) -> u32 {
    scan(json).escaped
}

const ALL_WORDS: u32 = (1 << WORDS.len()) - 1;

pub(super) fn word_bits(words: &[&str]) -> u32 {
    let bits = words.iter().fold(0, |bits, word| {
        let at = word_at(word).expect("a summarized word is one of the indexed words");
        bits | 1 << at
    });
    assert_ne!(bits, 0, "a summary query names a word");
    bits
}

#[derive(Default)]
pub(super) struct Words {
    ids: Vec<usize>,
    len: usize,
    seen_runs: Vec<(usize, u32)>,
    configured_runs: Vec<usize>,
    stamp: Option<WireStamp>,
}

impl Words {
    pub(super) fn mentioned_history(&mut self, messages: &History) -> u32 {
        let shared = self
            .stamp
            .and_then(|stamp| messages.shares(stamp, self.len));
        self.mentioned_shared(messages, Some(messages.wire_stamp()), shared)
    }

    fn mentioned_stamped(&mut self, messages: &[HistoryMessage], stamp: Option<WireStamp>) -> u32 {
        let shared = (stamp.is_some() && self.stamp == stamp && self.len <= messages.len())
            .then_some(self.len);
        self.mentioned_shared(messages, stamp, shared)
    }

    fn read_stamped(&mut self, messages: &[HistoryMessage], shared: Option<usize>) -> usize {
        let known = if let Some(shared) = shared {
            assert!(
                shared <= self.len && shared <= messages.len(),
                "a shared prefix lies inside both lists"
            );
            shared
        } else if self.ids.is_empty() {
            0
        } else {
            self.ids
                .iter()
                .zip(messages)
                .take_while(|(id, message)| **id == message.1)
                .count()
        };
        self.ids.truncate(known);
        self.len = known;
        let kept_seen = self.seen_runs.partition_point(|&(at, _)| at < known);
        self.seen_runs.truncate(kept_seen);
        let kept_conf = self.configured_runs.partition_point(|&at| at < known);
        self.configured_runs.truncate(kept_conf);
        known
    }

    fn mentioned_shared(
        &mut self,
        messages: &[HistoryMessage],
        stamp: Option<WireStamp>,
        shared: Option<usize>,
    ) -> u32 {
        let known = self.read_stamped(messages, shared);
        let mut seen = self.seen_runs.last().map_or(0, |&(_, bits)| bits);
        let unread = known > 0 && crate::sim::mutated(crate::sim::Mutation::WordSummaryTailUnread);
        for (at, message) in messages.iter().enumerate().skip(known) {
            if !unread {
                let next = seen | message.word_mask();
                if next != seen {
                    seen = next;
                    self.seen_runs.push((at, seen));
                }
            }
            if message.output_config().is_some() {
                self.configured_runs.push(at);
            }
            if stamp.is_none() {
                self.ids.push(message.1);
            }
        }
        if stamp.is_some() && !self.ids.is_empty() {
            self.ids = Vec::new();
        }
        self.len = messages.len();
        self.stamp = stamp;
        seen
    }

    pub(super) fn mentioned(&mut self, messages: &[HistoryMessage]) -> u32 {
        self.mentioned_stamped(messages, None)
    }

    pub(super) fn configured(&mut self, messages: &[HistoryMessage]) -> Option<usize> {
        self.mentioned(messages);
        self.configured_runs.last().copied()
    }

    pub(super) fn configured_history(&mut self, messages: &History) -> Option<usize> {
        self.mentioned_history(messages);
        self.configured_runs.last().copied()
    }
}

#[derive(Default)]
pub(super) struct WireChecks {
    stamp: Option<WireStamp>,
    len: usize,
    pagings: u64,
}

impl WireChecks {
    pub(super) fn known_stamped(&mut self, sent: &History) -> usize {
        let pagings = PAGINGS.load(Ordering::Acquire);
        if pagings != self.pagings {
            self.stamp = None;
            self.len = 0;
            self.pagings = pagings;
        }
        let stamp = sent.wire_stamp();
        let known = self
            .stamp
            .and_then(|mine| stamp.shares(mine))
            .map_or(0, |upto| self.len.min(upto).min(sent.len()));
        self.len = known;
        known
    }

    pub(super) fn checked_stamped(&mut self, sent: &History, clean: usize) {
        let known = self.len;
        assert!(known <= clean, "checked messages extend the known ones");
        self.stamp = Some(sent.wire_stamp());
        self.len = clean;
    }
}

#[derive(Clone)]
struct Stored {
    key: OnceLock<Arc<str>>,
    length: OnceLock<u32>,
    digests: OnceLock<Box<MessageDigests>>,
    layout: MessageLayout,
    words: u16,
    turn_start: bool,
    compacted: bool,
    splices: Arc<[Splice]>,
    cleared: OnceLock<Option<Box<MessageDigests>>>,
    is_paged: bool,
    paged: OnceLock<Arc<str>>,
    tool_uses: Arc<[String]>,
    loaded: Option<Arc<str>>,
    cold: Option<ColdSlot>,
    check: OnceLock<u64>,
}

#[derive(Clone)]
pub(crate) struct ColdSlot {
    block: Arc<crate::durability::ColdBlock>,
    slot: u16,
}

impl ColdSlot {
    pub(crate) const fn new(block: Arc<crate::durability::ColdBlock>, slot: u16) -> Self {
        Self { block, slot }
    }

    fn json(&self) -> Arc<str> {
        self.block.json_at(self.slot)
    }

    fn with_json<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        self.block.with_json_at(self.slot, read)
    }

    fn may_hold(&self) -> bool {
        self.block.may_hold_bash()
    }
}

fn resident(json: &str) -> bool {
    scan(json).resident
}

static UNLOADED: LazyLock<Weak<str>> = LazyLock::new(|| Arc::downgrade(&Arc::from("")));

impl Stored {
    fn length(&self) -> u32 {
        *self.length.get_or_init(|| {
            if let Some(loaded) = &self.loaded {
                u32::try_from(loaded.len()).expect("a loaded record fits u32")
            } else if let Some(cold) = &self.cold {
                u32::try_from(cold.block.len_at(cold.slot)).expect("a cold record fits u32")
            } else {
                0
            }
        })
    }

    fn digests(&self) -> MessageDigests {
        **self
            .digests
            .get_or_init(|| Box::new(self.with_owner(MessageDigests::of)))
    }

    fn cleared(&self) -> Option<MessageDigests> {
        self.cleared
            .get_or_init(|| {
                (!self.splices.is_empty()).then(|| {
                    Box::new(self.with_owner(|owner| {
                        MessageDigests::of(&crate::spliced(owner, &self.splices))
                    }))
                })
            })
            .as_deref()
            .copied()
    }

    fn key(&self) -> Arc<str> {
        Arc::clone(
            self.key
                .get_or_init(|| Arc::from(derived_key(&self.digests()))),
        )
    }

    fn settle(&self) {
        self.digests();
        self.cleared();
        self.key();
    }

    fn mentions(&self, text: &str) -> bool {
        if let Some(at) = WORDS.iter().position(|word| *word == text) {
            return self.words & 1 << at != 0;
        }
        let Some(owner) = self.resident() else {
            return true;
        };
        match serde_json::to_string(text) {
            Ok(escaped) => {
                memchr::memmem::find(owner.as_bytes(), &escaped.as_bytes()[1..escaped.len() - 1])
                    .is_some()
            }
            Err(_) => true,
        }
    }

    fn paged_str(&self) -> Option<Arc<str>> {
        if !self.is_paged {
            return None;
        }
        Some(Arc::clone(self.paged.get_or_init(|| {
            self.with_owner(|owner| Arc::<str>::from(crate::spliced(owner, &self.splices)))
        })))
    }

    fn resident(&self) -> Option<Arc<str>> {
        match (&self.loaded, &self.cold) {
            (Some(loaded), _) => Some(Arc::clone(loaded)),
            (None, Some(cold)) => Some(cold.json()),
            (None, None) => None,
        }
    }

    const fn is_resident(&self) -> bool {
        self.loaded.is_some() || self.cold.is_some()
    }

    fn with_owner<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        match (&self.loaded, &self.cold) {
            (Some(loaded), _) => read(loaded),
            (None, Some(cold)) => cold.with_json(read),
            (None, None) => read(&self.owner()),
        }
    }

    fn owner(&self) -> Arc<str> {
        let owner = self
            .resident()
            .expect("a stored message is read only while its record is loaded");
        assert_eq!(
            owner.len(),
            self.length() as usize,
            "a loaded record has its indexed length"
        );
        owner
    }
}

impl Content {
    fn payload(&self) -> Option<&EncodedPayload> {
        match self {
            Self::Full(full) => Some(&full.0),
            Self::Paged(paged) => Some(&paged.1),
            Self::Wire(_) | Self::Zstd(_) | Self::Stored(_) => None,
        }
    }

    fn json(&self) -> Option<&str> {
        match self {
            Self::Wire(slice) => Some(slice.as_str()),
            Self::Full(full) => full.0.json().ok(),
            Self::Paged(paged) => paged.1.json().ok(),
            Self::Zstd(_) | Self::Stored(_) => None,
        }
    }

    fn original(&self) -> Option<&Arc<str>> {
        match self {
            Self::Wire(_) | Self::Zstd(_) | Self::Full(_) | Self::Stored(_) => None,
            Self::Paged(paged) => Some(&paged.0),
        }
    }

    fn stored(&self) -> Option<&Stored> {
        match self {
            Self::Stored(stored) => Some(stored),
            Self::Wire(_) | Self::Zstd(_) | Self::Full(_) | Self::Paged(_) => None,
        }
    }
}

struct ClearedForm {
    written: Arc<str>,
    digests: MessageDigests,
    planned: Option<Box<(EncodedPayload, SharedStr, Arc<[Splice]>)>>,
}

fn fast_result_tokens(json: &str) -> Option<Box<[(usize, u64)]>> {
    #[derive(Deserialize)]
    struct FastMsg<'a> {
        #[serde(borrow)]
        content: Vec<FastBlock<'a>>,
    }
    #[derive(Deserialize)]
    struct FastBlock<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        #[serde(default, borrow)]
        content: Option<&'a serde_json::value::RawValue>,
    }
    let parsed = serde_json::from_str::<FastMsg<'_>>(json).ok()?;
    let mut results = Vec::new();
    for (block, item) in parsed.content.into_iter().enumerate() {
        if item.kind != "tool_result" {
            continue;
        }
        let raw = item.content?.get();
        if !raw.starts_with('"') {
            return None;
        }
        let text = serde_json::from_str::<std::borrow::Cow<'_, str>>(raw).ok()?;
        if let Some(tokens) = super::clearing::text_result_tokens(&text) {
            results.push((block, tokens));
        }
    }
    Some(results.into_boxed_slice())
}

const CLEARED_JSON: &str = "\"[Old tool result content cleared]\"";

#[derive(Deserialize)]
struct Blocks<'a> {
    #[serde(borrow)]
    content: Vec<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct ResultBlock<'a> {
    #[serde(borrow)]
    content: &'a serde_json::value::RawValue,
}

fn result_splices(json: &str, blocks_list: &[usize]) -> Option<Arc<[Splice]>> {
    assert_eq!(
        serde_json::to_string(super::clearing::CLEARED)
            .ok()
            .as_deref(),
        Some(CLEARED_JSON),
        "a cleared result's JSON is its marker text"
    );
    let blocks = serde_json::from_str::<Blocks<'_>>(json).ok()?;
    let origin = json.as_ptr().addr();
    let mut splices = Vec::with_capacity(blocks_list.len());
    for &block in blocks_list {
        let raw = blocks.content.get(block)?;
        let content = serde_json::from_str::<ResultBlock<'_>>(raw.get())
            .ok()?
            .content
            .get();
        let start = content.as_ptr().addr().checked_sub(origin)?;
        let end = start + content.len();
        assert!(end <= json.len(), "a tool result lies inside its message");
        splices.push(Splice {
            start: u32::try_from(start).ok()?,
            end: u32::try_from(end).ok()?,
            with: CLEARED_JSON,
        });
    }
    nanocode_sync::sort::insertion_by(&mut splices, |a, b| a.start.cmp(&b.start));
    Some(splices.into())
}

struct HotEntry {
    typed: SwapOption<Message>,
    content: SwapOption<Content>,
    cleared: SwapOption<ClearedForm>,
    results: OnceLock<Box<[(usize, u64)]>>,
    images: AtomicU32,
    output: Option<Box<OutputConfig>>,
}

impl HotEntry {
    fn empty() -> Self {
        Self {
            typed: SwapOption::empty(),
            content: SwapOption::empty(),
            cleared: SwapOption::empty(),
            results: OnceLock::new(),
            images: AtomicU32::new(IMAGES_UNKNOWN),
            output: None,
        }
    }
}

struct Entry {
    hot: SwapOption<HotEntry>,
    external_chunk: SwapOption<crate::ExternalChunk>,
    external_start: AtomicU32,
    external_end: AtomicU32,
    flags: AtomicU32,
    marks: AtomicU32,
}

impl Entry {
    fn new(message: &Message, typed: Option<Arc<Message>>, record: Option<EncodedPayload>) -> Self {
        let output = message.output_config.clone().map(Box::new);
        let has_output = output.is_some();
        let hot = Arc::new(HotEntry {
            typed: SwapOption::new(typed),
            content: SwapOption::new(
                record.map(|record| Arc::new(Content::Full(Box::new((record, None))))),
            ),
            cleared: SwapOption::empty(),
            results: OnceLock::new(),
            images: AtomicU32::new(IMAGES_UNKNOWN),
            output,
        });
        Self {
            hot: SwapOption::new(Some(hot)),
            external_chunk: SwapOption::empty(),
            external_start: AtomicU32::new(0),
            external_end: AtomicU32::new(0),
            flags: AtomicU32::new(encode_role(message.role)),
            marks: AtomicU32::new(if has_output { HAS_OUTPUT_MARK } else { 0 }),
        }
    }

    fn role(&self) -> Role {
        decode_role(self.flags.load(Ordering::Relaxed))
    }

    fn hot(&self) -> Option<Arc<HotEntry>> {
        self.hot.load_full()
    }

    fn ensure_hot(&self) -> Arc<HotEntry> {
        if let Some(hot) = self.hot.load_full() {
            return hot;
        }
        let fresh = Arc::new(HotEntry::empty());
        let prev = self.hot.compare_and_swap(&None, Some(Arc::clone(&fresh)));
        prev.as_ref().map(Arc::clone).unwrap_or(fresh)
    }

    fn typed_loaded(&self) -> Option<Arc<Message>> {
        self.hot()?.typed.load_full()
    }

    fn has_typed(&self) -> bool {
        self.hot().is_some_and(|hot| hot.typed.load().is_some())
    }

    fn clear_typed(&self) {
        if let Some(hot) = self.hot() {
            hot.typed.store(None);
        }
    }

    fn clear_cleared(&self) {
        if let Some(hot) = self.hot() {
            hot.cleared.store(None);
        }
    }

    fn record_results_meta(&self, results: &[(usize, u64)]) {
        let bits = match results {
            [] => RESULTS_TAG_EMPTY,
            [(block, _)] if *block < 4096 => {
                RESULTS_TAG_SINGLE | ((*block as u32) << SINGLE_BLOCK_SHIFT)
            }
            _ => RESULTS_TAG_HOT,
        };
        let _ = self
            .flags
            .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                if f & RESULTS_MASK != 0 {
                    return None;
                }
                Some(f | bits)
            });
    }

    fn record_images_meta(&self, count: u32) {
        if count == 0 {
            let _ = self
                .flags
                .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                    if f & IMAGES_MASK != 0 {
                        return None;
                    }
                    Some(f | IMAGES_TAG_ZERO)
                });
        } else {
            let hot = self.ensure_hot();
            hot.images.store(count, Ordering::Release);
            let _ = self
                .flags
                .try_update(Ordering::AcqRel, Ordering::Acquire, |f| {
                    if f & IMAGES_MASK != 0 {
                        return None;
                    }
                    Some(f | IMAGES_TAG_HOT)
                });
        }
    }

    fn result_blocks(&self) -> Option<Vec<usize>> {
        let f = self.flags.load(Ordering::Acquire);
        match f & RESULTS_MASK {
            RESULTS_TAG_EMPTY => Some(Vec::new()),
            RESULTS_TAG_SINGLE => Some(vec![
                ((f & SINGLE_BLOCK_MASK) >> SINGLE_BLOCK_SHIFT) as usize,
            ]),
            _ => self
                .hot()?
                .results
                .get()
                .map(|r| r.iter().map(|&(block, _)| block).collect()),
        }
    }

    fn try_drop_hot(&self) {
        if self.marks.load(Ordering::Acquire) & HAS_OUTPUT_MARK != 0 {
            return;
        }
        let f = self.flags.load(Ordering::Acquire);
        if (f & IMAGES_MASK) == IMAGES_TAG_HOT || (f & RESULTS_MASK) == RESULTS_TAG_HOT {
            return;
        }
        let Some(hot) = self.hot() else {
            return;
        };
        if hot.output.is_none()
            && hot.typed.load().is_none()
            && hot.content.load().is_none()
            && hot.cleared.load().is_none()
        {
            let _ = self.hot.compare_and_swap(&hot, None);
        }
    }

    fn external_json(&self) -> Option<String> {
        let chunk = self.external_chunk.load_full()?;
        let start = self.external_start.load(Ordering::Acquire);
        let end = self.external_end.load(Ordering::Acquire);
        Some(read_external(&chunk, start, end))
    }

    fn capture_metadata(&self, typed: &Message, json: &str) {
        self.flag(COMPANIONS_KNOWN, COMPANIONS, || {
            super::has_result_companions(typed)
        });
        self.flag(TURN_START_KNOWN, TURN_START, || {
            crate::is_user_turn_start(typed)
        });
        self.flag(COMPACTED_KNOWN, COMPACTED, || {
            <Message as WireMessage>::compacted(typed)
        });
        if MessageLayout::from_json(self.role(), json).is_some() {
            self.flags.fetch_or(LAYOUT_PLAIN, Ordering::AcqRel);
        }
        let computed: Box<[(usize, u64)]> = typed
            .content
            .iter()
            .enumerate()
            .filter_map(|(block, content)| {
                super::clearing::result_tokens(content).map(|tokens| (block, tokens))
            })
            .collect();
        self.record_results_meta(&computed);
        if (self.flags.load(Ordering::Acquire) & RESULTS_MASK) == RESULTS_TAG_HOT {
            let _ = self.ensure_hot().results.set(computed);
        }
        if (self.flags.load(Ordering::Acquire) & IMAGES_MASK) == 0
            && let Ok(images) = u32::try_from(super::images::message_images(typed))
            && images != IMAGES_UNKNOWN
        {
            self.record_images_meta(images);
        }
    }

    fn indexed(&self, record: &EncodedPayload, typed: &Message) -> Option<Stored> {
        self.indexed_for(record, typed, true, scan, |json| {
            Some(MessageDigests::of(json))
        })
    }

    fn indexed_for(
        &self,
        record: &EncodedPayload,
        typed: &Message,
        require_bulk: bool,
        scanned: impl FnOnce(&str) -> Scan,
        digest: impl Fn(&str) -> Option<MessageDigests>,
    ) -> Option<Stored> {
        let owner = record.shared_json().ok()?;
        let length = u32::try_from(owner.len()).ok()?;
        let bulk = !require_bulk
            || typed.role == Role::Assistant
            || typed
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        if !bulk || super::images::message_images(typed) > 0 {
            return None;
        }
        self.flag(COMPANIONS_KNOWN, COMPANIONS, || {
            super::has_result_companions(typed)
        });
        let hot = self.ensure_hot();
        let results = hot.results.get_or_init(|| {
            typed
                .content
                .iter()
                .enumerate()
                .filter_map(|(block, content)| {
                    super::clearing::result_tokens(content).map(|tokens| (block, tokens))
                })
                .collect()
        });
        self.record_results_meta(results);
        let blocks: Vec<usize> = results.iter().map(|&(block, _)| block).collect();
        let splices = result_splices(&owner, &blocks)?;
        assert_eq!(
            splices.len(),
            results.len(),
            "an index splices every tool result"
        );
        if (self.flags.load(Ordering::Acquire) & IMAGES_MASK) == 0
            && let Ok(images) = u32::try_from(super::images::message_images(typed))
            && images != IMAGES_UNKNOWN
        {
            self.record_images_meta(images);
        }
        let (cleared, paged) = match results.is_empty() {
            true => (None, None),
            false => {
                let written = crate::spliced(&owner, &splices);
                let pages = typed.role == Role::User
                    && results.len() == typed.content.len()
                    && typed
                        .content
                        .iter()
                        .all(|block| matches!(block, ContentBlock::ToolResult { .. }));
                (Some(digest(&written)), pages.then(|| Arc::from(written)))
            }
        };
        let digests = digest(&owner);
        let key = match &digests {
            None if record.keyed_by_whole_hash() => OnceLock::new(),
            _ => OnceLock::from(Arc::from(record.key())),
        };
        let cleared = match &digests {
            Some(_) => OnceLock::from(cleared.map(|cleared| {
                Box::new(cleared.expect("a digested message digests its cleared form"))
            })),
            None => OnceLock::new(),
        };
        Some(Stored {
            key,
            length: OnceLock::from(length),
            digests: digests
                .map_or_else(OnceLock::new, |digests| OnceLock::from(Box::new(digests))),
            layout: <Message as WireMessage>::layout(typed),
            words: u16::try_from(scanned(&owner).raw).expect("the words fit a u16 mask"),
            turn_start: crate::is_user_turn_start(typed),
            compacted: <Message as WireMessage>::compacted(typed),
            splices,
            cleared,
            is_paged: paged.is_some(),
            paged: paged.map_or_else(OnceLock::new, OnceLock::from),
            tool_uses: typed
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            loaded: None,
            cold: None,
            check: OnceLock::new(),
        })
    }

    fn content(&self) -> Option<Arc<Content>> {
        self.hot()?.content.load_full()
    }

    fn words(&self) -> Option<u32> {
        let known = self.marks.load(Ordering::Acquire);
        if known & WORDS_KNOWN != 0 {
            return Some(known);
        }
        let words = match self.content().as_deref() {
            Some(Content::Stored(stored)) => u32::from(stored.words),
            Some(Content::Zstd(bytes)) => escaped_words(&decompress_wire(bytes)),
            Some(content) => escaped_words(content.json()?),
            None => match self.external_json() {
                Some(json) => escaped_words(&json),
                None => escaped_words(&serde_json::to_string(&*self.typed_loaded()?).ok()?),
            },
        };
        self.marks.fetch_or(words | WORDS_KNOWN, Ordering::AcqRel);
        Some(words)
    }

    fn mark(&self, mark: u32) {
        self.marks.fetch_or(mark, Ordering::AcqRel);
    }

    fn swap_stored(&self, content: &Arc<Content>, stored: Stored) -> bool {
        self.mark(STORED_MARK);
        let hot = self.ensure_hot();
        let previous = hot
            .content
            .compare_and_swap(content, Some(Arc::new(Content::Stored(Box::new(stored)))));
        let swapped = previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, content));
        if !swapped
            && self
                .content()
                .as_deref()
                .and_then(Content::stored)
                .is_none()
        {
            self.marks.fetch_and(!STORED_MARK, Ordering::AcqRel);
        }
        swapped
    }

    fn typed(&self) -> Arc<Message> {
        if let Some(message) = self.typed_loaded() {
            return message;
        }
        if let Some(json) = self.external_json() {
            return Arc::new(serde_json::from_str(&json).expect("an external message parses"));
        }
        let content = self
            .content()
            .expect("a message keeps its typed form or its bytes");
        if let Some(stored) = content.stored() {
            return Arc::new(
                serde_json::from_str(&stored.owner()).expect("a stored message parses"),
            );
        }
        if let Content::Zstd(bytes) = &*content {
            return Arc::new(
                serde_json::from_str(&decompress_wire(bytes)).expect("a zstd message parses"),
            );
        }
        let json = content.json().expect("a message's bytes are resolved");
        Arc::new(serde_json::from_str(json).expect("a recorded message parses"))
    }

    fn stored<R>(&self, read: impl FnOnce(&Stored) -> R) -> Option<R> {
        let content = self.content()?;
        content.stored().map(read)
    }

    fn original(&self) -> Option<Arc<str>> {
        if self.marks.load(Ordering::Acquire) & PAGED_MARK == 0 {
            return None;
        }
        self.content()
            .and_then(|content| content.original().map(Arc::clone))
    }

    fn has_original(&self) -> bool {
        self.marks.load(Ordering::Acquire) & PAGED_MARK != 0
    }

    fn flag(&self, known: u32, set: u32, check: impl FnOnce() -> bool) -> bool {
        let flags = self.flags.load(Ordering::Acquire);
        if flags & known != 0 {
            return flags & set != 0;
        }
        let value = check();
        self.flags
            .fetch_or(known | if value { set } else { 0 }, Ordering::AcqRel);
        value
    }

    fn page(&self) {
        let Some(content) = self.content() else {
            return;
        };
        if let Some(stored) = content.stored() {
            if let Some(cleared) = stored.paged_str() {
                let paged =
                    Content::Paged(Box::new((stored.key(), EncodedPayload::from_json(cleared))));
                self.paged(&content, paged);
            }
            return;
        }
        let key: Arc<str> = match &*content {
            Content::Full(full) => Arc::from(full.0.key()),
            Content::Wire(slice) => Arc::from(EncodedPayload::from_slice(slice.clone()).key()),
            Content::Zstd(bytes) => {
                Arc::from(EncodedPayload::from_json(Arc::from(decompress_wire(bytes))).key())
            }
            Content::Paged(_) | Content::Stored(_) => return,
        };
        let Some(hot) = self.hot() else {
            return;
        };
        let Some(results) = hot.results.get() else {
            return;
        };
        if self.role() != Role::User || results.is_empty() {
            return;
        }
        let mut cleared = Message::clone(&self.typed());
        if results.len() != cleared.content.len() {
            return;
        }
        for block in &mut cleared.content {
            match block {
                ContentBlock::ToolResult { content, .. } => {
                    *content = ToolResultContent::Text(super::clearing::CLEARED.to_owned());
                }
                _ => return,
            }
        }
        let json = serde_json::to_string(&cleared).expect("a cleared message serializes");
        let paged = Content::Paged(Box::new((key, EncodedPayload::from_json(json.into()))));
        self.paged(&content, paged);
        hot.typed.store(None);
        hot.cleared.store(None);
    }

    fn paged(&self, content: &Arc<Content>, paged: Content) {
        let hot = self.ensure_hot();
        let previous = hot.content.compare_and_swap(content, Some(Arc::new(paged)));
        if previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, content))
        {
            self.mark(PAGED_MARK);
            PAGINGS.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Clone for Entry {
    fn clone(&self) -> Self {
        let typed = self.typed();
        Self::new(&typed, Some(Arc::clone(&typed)), None)
    }
}

pub(super) struct MessageMut<'a> {
    entry: &'a mut Entry,
    message: Option<Message>,
}

impl Deref for MessageMut<'_> {
    type Target = Message;

    fn deref(&self) -> &Message {
        self.message.as_ref().expect("a message being changed")
    }
}

impl DerefMut for MessageMut<'_> {
    fn deref_mut(&mut self) -> &mut Message {
        self.message.as_mut().expect("a message being changed")
    }
}

impl Drop for MessageMut<'_> {
    fn drop(&mut self) {
        if let Some(message) = self.message.take() {
            *self.entry = Entry::new(&message, None, None);
            self.entry.ensure_hot().typed.store(Some(Arc::new(message)));
        }
    }
}

#[derive(Deserialize)]
struct ResultsOnly<'a> {
    #[serde(borrow)]
    content: Vec<ResultOnly<'a>>,
}

#[derive(Deserialize)]
struct ResultOnly<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    is_error: Option<&'a RawValue>,
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    tool_use_id: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct TextOnly<'a> {
    #[serde(borrow)]
    text: Option<&'a RawValue>,
}

const ESCAPED_CHAR_MAX: usize = r"\u0000".len();

fn intact_results(json: &str) -> Option<Vec<String>> {
    let message: ResultsOnly<'_> = serde_json::from_str(json).ok()?;
    let mut ids = Vec::new();
    for block in message.content {
        if block.kind != "tool_result" {
            continue;
        }
        let id: String = serde_json::from_str(block.tool_use_id?.get()).ok()?;
        let failed = match block.is_error {
            Some(raw) => serde_json::from_str::<Option<bool>>(raw.get()).ok()? == Some(true),
            None => false,
        };
        if !failed && !cleared_result(block.content?)? {
            ids.push(id);
        }
    }
    Some(ids)
}

fn cleared_result(content: &RawValue) -> Option<bool> {
    let json = content.get();
    if json.starts_with('"') {
        return Some(cleared_text(json));
    }
    if !json.starts_with('[') {
        return None;
    }
    let blocks: Vec<&RawValue> = serde_json::from_str(json).ok()?;
    let [block] = blocks.as_slice() else {
        return Some(false);
    };
    if !block.get().starts_with('{') {
        return Some(false);
    }
    let block: TextOnly<'_> = serde_json::from_str(block.get()).ok()?;
    Some(block.text.is_some_and(|text| cleared_text(text.get())))
}

fn cleared_text(json: &str) -> bool {
    let cleared = super::clearing::CLEARED;
    if !json.starts_with('"') || json.len() > cleared.len() * ESCAPED_CHAR_MAX + 2 {
        return false;
    }
    serde_json::from_str::<Cow<'_, str>>(json).is_ok_and(|text| text == cleared)
}

#[derive(Serialize)]
struct PagedOut<'a> {
    role: Role,
    content: &'a [ContentBlock],
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<&'a OutputConfig>,
    paged: &'a str,
    results: &'a [(usize, u64)],
}

#[derive(Deserialize)]
struct StoredMessage {
    role: Role,
    content: Vec<ContentBlock>,
    #[serde(default)]
    output_config: Option<OutputConfig>,
    #[serde(default)]
    paged: Option<Arc<str>>,
    #[serde(default)]
    results: Option<Box<[(usize, u64)]>>,
}

impl HistoryMessage {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.1 == other.1
    }

    pub(super) const fn wire(&self) -> u64 {
        self.1 as u64
    }

    pub(super) fn make_mut(&mut self) -> MessageMut<'_> {
        let message = Arc::unwrap_or_clone(self.typed());
        self.1 = wire_id();
        let entry = Arc::make_mut(&mut self.0);
        *entry = Entry::new(&message, None, None);
        MessageMut {
            entry,
            message: Some(message),
        }
    }

    pub(super) fn role(&self) -> Role {
        self.0.role()
    }

    pub(super) const fn has_cleared_bit(&self) -> bool {
        self.1 & CLEARED_WIRE != 0
    }

    pub(super) fn is_cleared(&self) -> bool {
        self.has_cleared_bit() && !self.0.has_original()
    }

    pub(super) fn paged_original(&self) -> Option<Arc<str>> {
        self.0.original()
    }

    pub(super) fn paged_parts(&self) -> Option<(Box<[(usize, u64)]>, Arc<str>)> {
        let content = self.0.content()?;
        let Content::Paged(paged) = &*content else {
            return None;
        };
        let results = self.0.hot()?.results.get()?.clone();
        Some((results, paged.1.shared_json().ok()?))
    }

    pub(super) fn reaches_wire_uncleared(&self) -> bool {
        !self.has_cleared_bit() && self.0.has_original()
    }

    fn typed(&self) -> Arc<Message> {
        let typed = self.0.typed();
        if !self.is_cleared() {
            return typed;
        }
        let mut message = Message::clone(&typed);
        for block in self.0.result_blocks().unwrap_or_default() {
            if let Some(ContentBlock::ToolResult { content, .. }) = message.content.get_mut(block) {
                *content = ToolResultContent::Text(super::clearing::CLEARED.to_owned());
            }
        }
        Arc::new(message)
    }

    pub(super) fn view(&self) -> MessageView<'static> {
        MessageView::Shared(self.typed())
    }

    pub(super) fn intact_results(&self) -> Option<Vec<String>> {
        if self.is_cleared() || self.0.has_typed() {
            return None;
        }
        self.with_json(intact_results).ok().flatten()
    }

    pub(super) fn any_block(&self, check: impl FnMut(&ContentBlock) -> bool) -> bool {
        self.typed().content.iter().any(check)
    }

    pub(super) fn is_effort_update(&self) -> bool {
        self.0.role() == Role::System && self.0.marks.load(Ordering::Acquire) & HAS_OUTPUT_MARK != 0
    }

    pub(super) fn output_config(&self) -> Option<OutputConfig> {
        if self.0.marks.load(Ordering::Acquire) & HAS_OUTPUT_MARK == 0 {
            return None;
        }
        self.0.hot()?.output.as_deref().cloned()
    }

    fn word_mask(&self) -> u32 {
        let words = self.0.words().map_or(ALL_WORDS, |words| words & ALL_WORDS);
        if self.has_cleared_bit() {
            words | 1 << NOTICE_AT
        } else {
            words
        }
    }

    pub(super) fn mentions(&self, text: &str) -> bool {
        if let Some(at) = word_at(text) {
            if at == NOTICE_AT {
                if self.0.marks.load(Ordering::Acquire) & STORED_MARK != 0 {
                    return false;
                }
                if self.is_cleared() {
                    return true;
                }
            }
            return self.0.words().is_none_or(|words| words & 1 << at != 0);
        }
        if let Some(mentions) = self.0.stored(|stored| stored.mentions(text)) {
            return mentions;
        }
        if self.is_cleared() || self.0.has_typed() {
            return true;
        }
        let Some(content) = self.0.content() else {
            return true;
        };
        let Some(json) = content.json() else {
            return true;
        };
        match serde_json::to_string(text) {
            Ok(escaped) => json.contains(&escaped[1..escaped.len() - 1]),
            Err(_) => true,
        }
    }

    fn settled(message: Message) -> Self {
        match serde_json::to_string(&message) {
            Ok(json) => Self(
                Arc::new(Entry::new(
                    &message,
                    None,
                    Some(EncodedPayload::from_json(json.into())),
                )),
                wire_id(),
            ),
            Err(_) => Self::from(message),
        }
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn loaded(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str::<Message>(json).map(Self::settled)
    }

    fn stored(stored: StoredMessage) -> std::result::Result<Self, String> {
        let message = Message {
            role: stored.role,
            content: stored.content,
            output_config: stored.output_config,
        };
        let Some(original) = stored.paged else {
            return Ok(Self::settled(message));
        };
        let results = stored
            .results
            .ok_or("a paged message lists its cleared results")?;
        if !EncodedPayload::is_key(&original) {
            return Err(format!(
                "a paged message names {original:?}, which is not a record key"
            ));
        }
        let json = serde_json::to_string(&message).map_err(|error| error.to_string())?;
        let entry = Entry::new(&message, None, None);
        entry.mark(PAGED_MARK);
        let hot = entry.ensure_hot();
        hot.content.store(Some(Arc::new(Content::Paged(Box::new((
            original,
            EncodedPayload::from_json(json.into()),
        ))))));
        entry.record_results_meta(&results);
        hot.results
            .set(results)
            .expect("a new entry has no results yet");
        entry
            .flags
            .fetch_or(STORED | WIRE_CLEARED, Ordering::AcqRel);
        Ok(Self(Arc::new(entry), wire_id()))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn cleared(&self) -> Self {
        Self(Arc::clone(&self.0), self.1 | CLEARED_WIRE)
    }

    fn cleared_form(&self) -> Option<Arc<ClearedForm>> {
        if !self.is_cleared() {
            return None;
        }
        if let Some(hot) = self.0.hot()
            && let Some(form) = hot.cleared.load_full()
        {
            return Some(form);
        }
        let blocks = self.0.result_blocks()?;
        let Some(content) = self.0.content() else {
            let json = self.0.external_json()?;
            let splices = result_splices(&json, &blocks)?;
            let written = crate::spliced(&json, &splices);
            let digests = MessageDigests::of(&written);
            let form = Arc::new(ClearedForm {
                written: Arc::from(written),
                digests,
                planned: None,
            });
            self.0.ensure_hot().cleared.store(Some(Arc::clone(&form)));
            return Some(form);
        };
        let form = match &*content {
            Content::Full(full) => {
                let owner = full.0.shared().ok()?;
                let splices = result_splices(&owner, &blocks)?;
                let written = crate::spliced(&owner, &splices);
                let digests = MessageDigests::of(&written);
                Arc::new(ClearedForm {
                    written: Arc::from(written),
                    digests,
                    planned: Some(Box::new((full.0.clone(), owner, splices))),
                })
            }
            Content::Wire(slice) => {
                let splices = result_splices(slice.as_str(), &blocks)?;
                let written = crate::spliced(slice.as_str(), &splices);
                let digests = MessageDigests::of(&written);
                Arc::new(ClearedForm {
                    written: Arc::from(written),
                    digests,
                    planned: None,
                })
            }
            Content::Zstd(bytes) => {
                let json = decompress_wire(bytes);
                let splices = result_splices(&json, &blocks)?;
                let written = crate::spliced(&json, &splices);
                let digests = MessageDigests::of(&written);
                Arc::new(ClearedForm {
                    written: Arc::from(written),
                    digests,
                    planned: None,
                })
            }
            Content::Paged(_) | Content::Stored(_) => return None,
        };
        self.0.ensure_hot().cleared.store(Some(Arc::clone(&form)));
        Some(form)
    }

    pub(super) fn mark_wire_cleared(&self) {
        if !self.has_cleared_bit() {
            return;
        }
        let flags = self.0.flags.fetch_or(WIRE_CLEARED, Ordering::AcqRel);
        if flags & (STORED | WIRE_CLEARED) == STORED {
            self.0.page();
            return;
        }
        if flags & (STORED | WIRE_CLEARED) == 0
            && !crate::sim::mutated(crate::sim::Mutation::WireTypedKept)
            && let Some(content) = self.0.content()
        {
            if nanocode_sync::external_store().is_some()
                && let Some(json) = match &*content {
                    Content::Wire(slice) => Some(slice.as_str()),
                    Content::Full(full) if full.1.is_none() => full.0.json().ok(),
                    _ => None,
                }
                && let Some(blob) = nanocode_sync::external_put_raw(json.as_bytes())
            {
                if let Some(typed) = self.0.typed_loaded() {
                    self.0.capture_metadata(&typed, json);
                } else {
                    let f = self.0.flags.load(Ordering::Acquire);
                    if f & LAYOUT_PLAIN == 0
                        && MessageLayout::from_json(self.0.role(), json).is_some()
                    {
                        self.0.flags.fetch_or(LAYOUT_PLAIN, Ordering::AcqRel);
                    }
                    if f & RESULTS_MASK == 0 {
                        if !json.contains("\"tool_result\"") {
                            self.0.record_results_meta(&[]);
                        } else if let Some(fast) = fast_result_tokens(json) {
                            self.0.record_results_meta(&fast);
                            if (self.0.flags.load(Ordering::Acquire) & RESULTS_MASK)
                                == RESULTS_TAG_HOT
                            {
                                let _ = self.0.ensure_hot().results.set(fast);
                            }
                        }
                    }
                    if f & IMAGES_MASK == 0 && !json.contains("\"image\"") {
                        self.0.record_images_meta(0);
                    }
                    if f & TURN_START_KNOWN == 0
                        && self.0.role() == Role::User
                        && !json.contains("\"tool_result\"")
                    {
                        self.0
                            .flags
                            .fetch_or(TURN_START_KNOWN | TURN_START, Ordering::AcqRel);
                    }
                    if f & COMPANIONS_KNOWN == 0
                        && (!json.contains("\"tool_result\"")
                            || (!json.contains("\"tool_reference\"")
                                && !json.contains("\"is_error\":true")
                                && !json.contains("\"is_error\": true")))
                    {
                        self.0.flags.fetch_or(COMPANIONS_KNOWN, Ordering::AcqRel);
                    }
                }
                if self.0.marks.load(Ordering::Acquire) & WORDS_KNOWN == 0 {
                    let words = escaped_words(json);
                    self.0.marks.fetch_or(words | WORDS_KNOWN, Ordering::AcqRel);
                    if words & (1 << 4) == 0
                        && self.0.flags.load(Ordering::Acquire) & COMPACTED_KNOWN == 0
                    {
                        self.0.flags.fetch_or(COMPACTED_KNOWN, Ordering::AcqRel);
                    }
                }
                if let Ok(end) = u32::try_from(json.len()) {
                    let chunk = Arc::new(crate::ExternalChunk::from_blob(blob));
                    self.0.external_start.store(0, Ordering::Release);
                    self.0.external_end.store(end, Ordering::Release);
                    self.0.external_chunk.store(Some(chunk));
                    if let Some(hot) = self.0.hot() {
                        let previous = hot.content.compare_and_swap(&content, None);
                        if previous
                            .as_ref()
                            .is_some_and(|prev| Arc::ptr_eq(prev, &content))
                        {
                            hot.typed.store(None);
                            self.0.try_drop_hot();
                        }
                    }
                    return;
                }
            }
            if let Content::Wire(slice) = &*content
                && slice.len() >= 128
            {
                let _ = self.cleared_form();
                let compressed = compress_wire(slice.as_bytes());
                self.0
                    .ensure_hot()
                    .content
                    .compare_and_swap(&content, Some(Arc::new(Content::Zstd(compressed))));
            }
        }
    }

    pub(super) fn image_count(&self, count: impl FnOnce(&Self) -> usize) -> usize {
        if self.is_cleared() {
            return count(self);
        }
        match self.0.flags.load(Ordering::Acquire) & IMAGES_MASK {
            IMAGES_TAG_ZERO => return 0,
            IMAGES_TAG_HOT => {
                if let Some(hot) = self.0.hot() {
                    let images = hot.images.load(Ordering::Acquire);
                    if images != IMAGES_UNKNOWN {
                        return images as usize;
                    }
                }
            }
            _ => {}
        }
        let images = count(self);
        if let Ok(known) = u32::try_from(images)
            && known != IMAGES_UNKNOWN
        {
            self.0.record_images_meta(known);
        }
        images
    }

    pub(super) fn has_companions(&self, check: impl FnOnce(&Message) -> bool) -> bool {
        if self.is_cleared() {
            return check(&self.typed());
        }
        self.0.flag(COMPANIONS_KNOWN, COMPANIONS, || {
            if !self.0.has_typed()
                && let Some(content) = self.0.content()
                && let Some(json) = content.json()
                && (!json.contains("\"tool_result\"")
                    || (!json.contains("\"tool_reference\"")
                        && !json.contains("\"is_error\":true")
                        && !json.contains("\"is_error\": true")))
            {
                return false;
            }
            check(&self.0.typed())
        })
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.has_cleared_bit() == other.has_cleared_bit()
    }

    pub(super) fn into_message(self) -> Message {
        if self.is_cleared() {
            return Arc::unwrap_or_clone(self.typed());
        }
        match Arc::try_unwrap(self.0) {
            Ok(entry) => Arc::unwrap_or_clone(entry.typed()),
            Err(entry) => Message::clone(&entry.typed()),
        }
    }

    pub(super) fn record(&self) -> serde_json::Result<EncodedPayload> {
        if self.is_cleared() {
            return Ok(EncodedPayload::from_json(
                serde_json::to_string(&*self.typed())?.into(),
            ));
        }
        let held = self.0.content();
        match held.as_deref() {
            Some(Content::Wire(slice)) => return Ok(EncodedPayload::from_slice(slice.clone())),
            Some(Content::Zstd(bytes)) => {
                return Ok(EncodedPayload::from_json(Arc::from(decompress_wire(bytes))));
            }
            None => {
                if let Some(json) = self.0.external_json() {
                    return Ok(EncodedPayload::from_json(Arc::from(json)));
                }
            }
            Some(Content::Full(full)) => return Ok(full.0.clone()),
            Some(Content::Paged(paged)) => return Ok(EncodedPayload::from_key(&paged.0)),
            Some(Content::Stored(stored)) => return Ok(EncodedPayload::from_key(&stored.key())),
        }
        let json: Arc<str> = serde_json::to_string(&*self.0.typed())?.into();
        let record = EncodedPayload::from_json(json);
        let previous = self.0.ensure_hot().content.compare_and_swap(
            &held,
            Some(Arc::new(Content::Full(Box::new((record.clone(), None))))),
        );
        match previous.as_deref() {
            None => Ok(record),
            Some(_) => self.record(),
        }
    }

    fn ensure_wire(&self) -> serde_json::Result<Arc<Content>> {
        if let Some(content) = self.0.content() {
            return Ok(content);
        }
        let typed = self.0.typed();
        let json = serde_json::to_string(&*typed)?;
        self.0.capture_metadata(&typed, &json);
        let wire = Arc::new(Content::Wire(SharedStr::new(Arc::from(json))));
        let hot = self.0.ensure_hot();
        let previous = hot.content.compare_and_swap(&None, Some(Arc::clone(&wire)));
        if previous.is_none() {
            if !crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
                hot.typed.store(None);
            }
            return Ok(wire);
        }
        Ok(self.0.content().expect("a wire message keeps its bytes"))
    }

    fn json(&self) -> serde_json::Result<Arc<Content>> {
        if let Some(content) = self.0.content() {
            return Ok(content);
        }
        self.ensure_wire()
    }

    pub(super) fn json_len(&self) -> usize {
        if !self.is_cleared()
            && let Some(len) = self.0.stored(Stored::length).filter(|len| *len > 0)
        {
            return len as usize;
        }
        self.with_json(str::len).unwrap_or(0)
    }

    pub(super) fn with_json<R>(&self, read: impl FnOnce(&str) -> R) -> serde_json::Result<R> {
        if self.is_cleared() {
            return Ok(read(&serde_json::to_string(&*self.typed())?));
        }
        if self.0.content().is_none()
            && let Some(json) = self.0.external_json()
        {
            return Ok(read(&json));
        }
        let content = self.json()?;
        if let Some(stored) = content.stored() {
            return Ok(stored.with_owner(read));
        }
        if let Content::Zstd(bytes) = &*content {
            return Ok(read(&decompress_wire(bytes)));
        }
        Ok(read(
            content.json().expect("a message's bytes are resolved"),
        ))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn committed(&self) {
        if self.0.content().is_none() {
            return;
        }
        if !crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
            self.0.clear_typed();
        }
        if self.has_cleared_bit() {
            return;
        }
        let flags = self.0.flags.fetch_or(STORED, Ordering::AcqRel);
        if flags & WIRE_CLEARED != 0 {
            self.0.page();
        }
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn index_only(&self) {
        if self.has_cleared_bit() || crate::sim::mutated(crate::sim::Mutation::IndexHoldsPayload) {
            return;
        }
        let Some(content) = self.0.content() else {
            return;
        };
        let (record, precomputed) = match &*content {
            Content::Full(full) => (full.0.clone(), full.1.as_deref().cloned()),
            Content::Wire(slice) => (EncodedPayload::from_slice(slice.clone()), None),
            Content::Zstd(bytes) => (
                EncodedPayload::from_json(Arc::from(decompress_wire(bytes))),
                None,
            ),
            Content::Paged(_) | Content::Stored(_) => return,
        };
        let Ok(owner) = record.shared_json() else {
            return;
        };
        if resident(&owner) {
            return;
        }
        let Some(stored) = precomputed.or_else(|| {
            if self.0.flags.load(Ordering::Acquire) & INDEXED_AT_RECORD != 0 && !self.0.has_typed()
            {
                crate::sim::reparsed();
            }
            self.0.indexed(&record, &self.0.typed())
        }) else {
            return;
        };
        assert_eq!(
            owner.len(),
            stored.length() as usize,
            "an index has its record's length"
        );
        assert!(
            EncodedPayload::is_key(&stored.key()),
            "an index names its record by key"
        );
        self.0.clear_cleared();
        self.0.swap_stored(&content, stored);
    }

    pub(super) fn hold_indexed(&self) -> bool {
        self.hold();
        self.held()
    }

    fn held(&self) -> bool {
        self.has_cleared_bit() || self.0.flags.load(Ordering::Acquire) & HOLD_SETTLED != 0
    }

    fn hold(&self) {
        if self.held() {
            return;
        }
        let Some(content) = self.0.content() else {
            if self.ensure_wire().is_ok() {
                self.0.flags.fetch_or(HOLD_SETTLED, Ordering::AcqRel);
            }
            return;
        };
        let settled = || {
            self.0.flags.fetch_or(HOLD_SETTLED, Ordering::AcqRel);
        };
        let Content::Full(full) = &*content else {
            self.0.clear_typed();
            settled();
            return;
        };
        let (record, index) = (&full.0, &full.1);
        let Ok(owner) = record.shared_json() else {
            return;
        };
        if resident(&owner) {
            settled();
            return;
        }
        let Some(stored) = index
            .as_deref()
            .cloned()
            .or_else(|| self.0.indexed(record, &self.0.typed()))
        else {
            settled();
            return;
        };
        let held = Stored {
            loaded: Some(owner),
            ..stored
        };
        self.0.clear_cleared();
        if self.0.swap_stored(&content, held) {
            self.0.clear_typed();
            settled();
        }
    }

    pub(super) fn stored_tool_uses(&self) -> Option<Arc<[String]>> {
        self.0.stored(|stored| Arc::clone(&stored.tool_uses))
    }

    pub(super) fn is_stored(&self) -> bool {
        self.0.stored(|_| ()).is_some()
    }

    pub(super) fn is_unloaded(&self) -> bool {
        self.0
            .stored(|stored| !stored.is_resident())
            .unwrap_or(false)
    }

    pub(super) fn unloaded(&self) -> Option<Arc<str>> {
        self.0
            .stored(|stored| (!stored.is_resident()).then(|| stored.key()))
            .flatten()
    }

    pub(super) fn load(&self, owner: Option<Arc<str>>) {
        let Some(content) = self.0.content() else {
            return;
        };
        let Some(stored) = content.stored() else {
            return;
        };
        if owner.is_none() && !stored.is_resident() {
            return;
        }
        if let Some(owner) = &owner {
            assert_eq!(
                owner.len(),
                stored.length() as usize,
                "a loaded record has its indexed length"
            );
        }
        if owner.is_none() {
            stored.settle();
        }
        let loaded = Stored {
            loaded: owner,
            ..stored.clone()
        };
        self.0
            .ensure_hot()
            .content
            .compare_and_swap(&content, Some(Arc::new(Content::Stored(Box::new(loaded)))));
    }

    pub(super) fn user_turn_start(&self) -> bool {
        self.0
            .stored(|stored| stored.turn_start)
            .unwrap_or_else(|| {
                if self.0.role() != Role::User {
                    return false;
                }
                self.0.flag(TURN_START_KNOWN, TURN_START, || {
                    if !self.0.has_typed()
                        && let Some(content) = self.0.content()
                        && let Some(json) = content.json()
                        && !json.contains("\"tool_result\"")
                    {
                        return true;
                    }
                    crate::is_user_turn_start(&self.view())
                })
            })
    }

    fn durable_key(&self) -> Option<Arc<str>> {
        if let Some(original) = self.0.original() {
            return Some(original);
        }
        self.record().ok().map(|record| Arc::from(record.key()))
    }
}

impl HistoryMessage {
    pub(super) fn recorded(message: Message, record: EncodedPayload) -> Self {
        assert!(
            record.json().is_ok(),
            "a recorded message keeps its owner bytes"
        );
        let typed = Arc::new(message);
        Self(
            Arc::new(Entry::new(&typed, Some(Arc::clone(&typed)), Some(record))),
            wire_id(),
        )
    }

    pub(super) fn plain_chunk(
        &self,
        finder: &Finder<'_>,
        bash: bool,
    ) -> std::result::Result<(usize, SharedStr), bool> {
        if self.is_cleared() || self.0.has_typed() {
            return Err(true);
        }
        let Some(content) = self.0.content() else {
            if let Some(json) = self.0.external_json() {
                return Err(finder.find(json.as_bytes()).is_some());
            }
            return Err(true);
        };
        if let Content::Wire(slice) = &*content {
            return Ok((
                Arc::as_ptr(slice.owner()) as *const () as usize,
                slice.clone(),
            ));
        }
        if let Some(json) = content.json() {
            return Err(finder.find(json.as_bytes()).is_some());
        }
        Err(match &*content {
            Content::Stored(stored) => {
                (stored.loaded.is_some()
                    || !bash
                    || stored.cold.as_ref().is_none_or(ColdSlot::may_hold))
                    && stored
                        .resident()
                        .is_none_or(|owner| finder.find(owner.as_bytes()).is_some())
            }
            Content::Zstd(bytes) => finder.find(decompress_wire(bytes).as_bytes()).is_some(),
            _ => true,
        })
    }

    pub(super) fn restored(
        record: EncodedPayload,
    ) -> std::result::Result<Self, crate::durability_rt::Error> {
        #[derive(Deserialize)]
        struct PayloadMeta<'a> {
            role: Role,
            #[serde(borrow)]
            content: &'a serde_json::value::RawValue,
            #[serde(default)]
            output_config: Option<OutputConfig>,
        }
        let (role, output_config) = {
            let json = record.json()?;
            let meta = serde_json::from_str::<PayloadMeta<'_>>(json)
                .map_err(crate::durability_rt::Error::InvalidPayload)?;
            if !meta.content.get().starts_with('[')
                || crate::sim::mutated(crate::sim::Mutation::WireTypedKept)
            {
                let message = serde_json::from_str::<Message>(json)
                    .map_err(crate::durability_rt::Error::InvalidPayload)?;
                return Ok(Self::recorded(message, record));
            }
            (meta.role, meta.output_config)
        };
        let output = output_config.map(Box::new);
        let has_output = output.is_some();
        let hot = Arc::new(HotEntry {
            typed: SwapOption::empty(),
            content: SwapOption::new(Some(Arc::new(Content::Full(Box::new((record, None)))))),
            cleared: SwapOption::empty(),
            results: OnceLock::new(),
            images: AtomicU32::new(IMAGES_UNKNOWN),
            output,
        });
        let entry = Entry {
            hot: SwapOption::new(Some(hot)),
            external_chunk: SwapOption::empty(),
            external_start: AtomicU32::new(0),
            external_end: AtomicU32::new(0),
            flags: AtomicU32::new(encode_role(role)),
            marks: AtomicU32::new(if has_output { HAS_OUTPUT_MARK } else { 0 }),
        };
        Ok(Self(Arc::new(entry), wire_id()))
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn restored_stored(record: EncodedPayload) -> std::result::Result<Self, String> {
        let json = record.json().map_err(|error| error.to_string())?;
        if json.contains("\"paged\"") {
            let stored: StoredMessage =
                serde_json::from_str(json).map_err(|error| error.to_string())?;
            return Self::stored(stored);
        }
        let message = Self::restored(record).map_err(|error| error.to_string())?;
        message.committed();
        Ok(message)
    }

    pub(super) fn recorded_view(
        mut message: Message,
        record: EncodedPayload,
        indexed: bool,
    ) -> (Self, MessageView<'static>, Vec<ToolInput>) {
        if crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
            let recorded = Self::recorded(message, record);
            let view = recorded.view();
            let inputs = tool_inputs(&view);
            return (recorded, view, inputs);
        }
        let mut recorded = recorded_inputs(&record, &message).into_iter();
        assert!(
            record.json().is_ok(),
            "a recorded message keeps its owner bytes"
        );
        let entry = Entry::new(&message, None, Some(record));
        if indexed {
            entry.flags.fetch_or(INDEXED_AT_RECORD, Ordering::AcqRel);
        }
        if indexed
            && let Some(content) = entry.content()
            && let Content::Full(full) = &*content
            && full.1.is_none()
            && let Some(stored) = entry.indexed(&full.0, &message)
        {
            let indexed = Content::Full(Box::new((full.0.clone(), Some(Box::new(stored)))));
            entry.ensure_hot().content.store(Some(Arc::new(indexed)));
        }
        let mut inputs = Vec::new();
        for block in &mut message.content {
            match block {
                ContentBlock::Thinking {
                    thinking,
                    signature,
                    ..
                } => {
                    drop(std::mem::take(thinking));
                    drop(std::mem::take(signature));
                }
                ContentBlock::RedactedThinking { data, .. } => drop(std::mem::take(data)),
                ContentBlock::ToolUse { input, .. } => inputs.push(ToolInput {
                    value: std::mem::take(input),
                    recorded: recorded.next().flatten(),
                }),
                _ => {}
            }
        }
        assert!(
            !entry.has_typed(),
            "a recorded response keeps only its owner bytes"
        );
        (
            Self(Arc::new(entry), wire_id()),
            MessageView::Shared(Arc::new(message)),
            inputs,
        )
    }
}

/// A tool call's input: its value, and its bytes within the response record when the response
/// has one, which its event and handler share instead of a second encoding.
pub(super) struct ToolInput {
    pub(super) value: crate::RawInput,
    pub(super) recorded: Option<nanocode_sync::SharedStr>,
}

pub(super) fn tool_inputs(view: &MessageView<'_>) -> Vec<ToolInput> {
    view.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { input, .. } => Some(ToolInput {
                value: input.clone(),
                recorded: None,
            }),
            _ => None,
        })
        .collect()
}

/// Below this many record bytes a tool call encodes its input again rather than scanning the
/// record for it: the copy is smaller than the scan is worth.
const SHARED_INPUT_RECORD: usize = 64 * 1024;

/// Before a large message's encoding is copied into the record that owns it, its tool uses give
/// up their parsed inputs, which [`restore_inputs`] reads back from the record: the encoding, its
/// owner and a large parsed input are never all held at once. Whether it shed them.
pub(super) fn shed_inputs(json: &str, message: &mut Message) -> bool {
    if json.len() < SHARED_INPUT_RECORD {
        return false;
    }
    let mut shed = false;
    for block in &mut message.content {
        if let ContentBlock::ToolUse { input, .. } = block {
            drop(std::mem::take(input));
            shed = true;
        }
    }
    shed
}

/// The tool use inputs [`shed_inputs`] dropped, parsed again from the record of their message.
pub(super) fn restore_inputs(
    record: &EncodedPayload,
    message: &mut Message,
) -> std::result::Result<(), serde_json::Error> {
    use serde::de::Error as _;
    let recorded = recorded_inputs(record, message);
    let mut whole: Option<Message> = None;
    let uses = message.content.iter_mut().filter_map(|block| match block {
        ContentBlock::ToolUse { input, .. } => Some(input),
        _ => None,
    });
    for (index, (input, recorded)) in uses.zip(recorded).enumerate() {
        if let Some(recorded) = recorded {
            *input = crate::RawInput::shared(recorded)?;
            continue;
        }
        if whole.is_none() {
            let json = record
                .json()
                .map_err(|error| serde_json::Error::custom(error.to_string()))?;
            whole = Some(serde_json::from_str(json)?);
        }
        let parsed = whole.as_mut().and_then(|whole| {
            whole
                .content
                .iter_mut()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { input, .. } => Some(input),
                    _ => None,
                })
                .nth(index)
        });
        let Some(parsed) = parsed else {
            return Err(serde_json::Error::custom(
                "a recorded message holds each of its tool uses",
            ));
        };
        *input = std::mem::take(parsed);
    }
    Ok(())
}

/// Where each tool use's input lies in its message's record, one entry per tool use in order.
/// The record is the message's own encoding, so those bytes are the input's encoding, and a
/// tool call's event and handler that share them hold no second copy of a large input.
fn recorded_inputs(
    record: &EncodedPayload,
    message: &Message,
) -> Vec<Option<nanocode_sync::SharedStr>> {
    #[derive(Deserialize)]
    struct Recorded<'a> {
        #[serde(borrow)]
        content: Vec<Block<'a>>,
    }
    #[derive(Deserialize)]
    struct Block<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
        #[serde(default, borrow)]
        id: Option<std::borrow::Cow<'a, str>>,
        #[serde(default, borrow)]
        input: Option<&'a serde_json::value::RawValue>,
    }
    let uses = message
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolUse { .. }))
        .count();
    let none = || vec![None; uses];
    if uses == 0 {
        return none();
    }
    let Ok(shared) = record.shared() else {
        return none();
    };
    if shared.len() < SHARED_INPUT_RECORD {
        return none();
    }
    let json = shared.as_str();
    let Ok(parsed) = serde_json::from_str::<Recorded<'_>>(json) else {
        return none();
    };
    if parsed.content.len() != message.content.len() {
        return none();
    }
    let base = json.as_ptr() as usize;
    let offset = shared.range().start;
    message
        .content
        .iter()
        .zip(&parsed.content)
        .filter_map(|(block, parsed)| {
            let ContentBlock::ToolUse { id, .. } = block else {
                return None;
            };
            let same = parsed.kind == "tool_use" && parsed.id.as_deref() == Some(id.as_str());
            Some(parsed.input.filter(|_| same).and_then(|input| {
                let input = input.get();
                let start = offset + (input.as_ptr() as usize - base);
                nanocode_sync::SharedStr::slice(
                    Arc::clone(shared.owner()),
                    start..start + input.len(),
                )
            }))
        })
        .collect()
}

impl HistoryMessage {
    pub(super) fn with_words(self, words: Option<u32>) -> Self {
        if let Some(words) = words {
            assert_ne!(words & WORDS_KNOWN, 0, "seeded words are known");
            self.0.marks.fetch_or(words, Ordering::AcqRel);
        }
        self
    }

    pub(super) fn folded(message: Message, record: Option<Arc<str>>) -> Self {
        let Some(json) = record else {
            return Self::from(message);
        };
        assert!(
            json.starts_with('{'),
            "a restored message record is an object"
        );
        let typed = Arc::new(message);
        let entry = Entry::new(
            &typed,
            Some(Arc::clone(&typed)),
            Some(EncodedPayload::from_json(json)),
        );
        Self(Arc::new(entry), wire_id())
    }
}

impl From<Message> for HistoryMessage {
    fn from(message: Message) -> Self {
        let typed = Arc::new(message);
        Self(
            Arc::new(Entry::new(&typed, Some(Arc::clone(&typed)), None)),
            wire_id(),
        )
    }
}

impl PartialEq for HistoryMessage {
    fn eq(&self, other: &Self) -> bool {
        if self.ptr_eq(other) {
            return true;
        }
        if self.0.stored(|_| ()).is_some() || other.0.stored(|_| ()).is_some() {
            return self.has_cleared_bit() == other.has_cleared_bit()
                && self.durable_key().is_some()
                && self.durable_key() == other.durable_key();
        }
        if self.is_cleared() || other.is_cleared() {
            return *self.typed() == *other.typed();
        }
        if self.0.original().is_some() || other.0.original().is_some() {
            return self.durable_key().is_some() && self.durable_key() == other.durable_key();
        }
        if let (Some(left), Some(right)) = (self.0.content(), other.0.content())
            && let (Some(left), Some(right)) = (left.json(), right.json())
        {
            return left == right;
        }
        *self.typed() == *other.typed()
    }
}

impl Serialize for HistoryMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.is_cleared() {
            return self.typed().serialize(serializer);
        }
        let Some(content) = self.0.content() else {
            if let Some(json) = self.0.external_json() {
                return serde_json::from_str::<&serde_json::value::RawValue>(&json)
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer);
            }
            return self.typed().serialize(serializer);
        };
        match &*content {
            Content::Wire(slice) => {
                serde_json::from_str::<&serde_json::value::RawValue>(slice.as_str())
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer)
            }
            Content::Zstd(bytes) => {
                let json = decompress_wire(bytes);
                serde_json::from_str::<&serde_json::value::RawValue>(&json)
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer)
            }
            Content::Stored(stored) => {
                serde_json::from_str::<&serde_json::value::RawValue>(&stored.owner())
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer)
            }
            Content::Full(full) => match full.0.json() {
                Ok(json) => serde_json::from_str::<&serde_json::value::RawValue>(json)
                    .map_err(serde::ser::Error::custom)?
                    .serialize(serializer),
                Err(_) => self.typed().serialize(serializer),
            },
            Content::Paged(paged) => {
                let typed = self.0.typed();
                let hot = self.0.hot();
                PagedOut {
                    role: typed.role,
                    content: &typed.content,
                    output_config: typed.output_config.as_ref(),
                    paged: &paged.0,
                    results: hot
                        .as_deref()
                        .and_then(|hot| hot.results.get())
                        .map_or(&[][..], |results| &results[..]),
                }
                .serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for HistoryMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::stored(StoredMessage::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl WireMessage for HistoryMessage {
    fn message(&self) -> MessageView<'_> {
        self.view()
    }

    fn wire_check(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<u64, ClaudeError> {
        if !self.is_cleared()
            && let Some(check) = self
                .0
                .stored(|stored| stored.check.get().copied())
                .flatten()
        {
            return Ok(check);
        }
        self.encoded(false, encode)
            .map(|json| nanocode_backend_claude_client::message_check(&json))
    }

    #[inline]
    fn wire_id(&self) -> Option<u64> {
        Some(self.1 as u64)
    }

    fn append_cold_run(
        messages: &[Self],
        at: usize,
        out: &mut String,
        ranges: &mut Vec<std::ops::Range<usize>>,
    ) -> usize {
        let cold_slot = |message: &Self| -> Option<(Arc<crate::durability::ColdBlock>, u16)> {
            if message.is_cleared() || message.0.has_typed() {
                return None;
            }
            let content = message.0.content()?;
            let stored = content.stored()?;
            if stored.loaded.is_some() {
                return None;
            }
            let cold = stored.cold.as_ref()?;
            Some((Arc::clone(&cold.block), cold.slot))
        };
        let Some((block, first_slot)) = messages.get(at).and_then(cold_slot) else {
            return 0;
        };
        let mut count = 1;
        while let Some(next) = messages.get(at + count) {
            let Some((next_block, next_slot)) = cold_slot(next) else {
                break;
            };
            if !Arc::ptr_eq(&block, &next_block)
                || usize::from(next_slot) != usize::from(first_slot) + count
            {
                break;
            }
            count += 1;
        }
        if count <= 1 {
            return 0;
        }
        block.append_slots_to(first_slot, count, out, ranges);
        count
    }

    fn layout(&self) -> MessageLayout {
        if !self.is_cleared() && self.0.flags.load(Ordering::Acquire) & LAYOUT_PLAIN != 0 {
            return MessageLayout::plain_eligible();
        }
        if let Some(layout) = self.0.stored(|stored| stored.layout) {
            return layout;
        }
        if !self.is_cleared()
            && !self.0.has_typed()
            && let Some(content) = self.0.content()
            && let Some(json) = content.json()
            && let Some(layout) = MessageLayout::from_json(self.0.role(), json)
        {
            self.0.flags.fetch_or(LAYOUT_PLAIN, Ordering::AcqRel);
            return layout;
        }
        <Message as WireMessage>::layout(&self.typed())
    }

    fn digests(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        let cleared = self.is_cleared();
        if let Some(digests) = self.0.stored(|stored| match cleared {
            true => stored
                .cleared()
                .expect("a cleared stored message indexes its cleared digests"),
            false => stored.digests(),
        }) {
            return Ok(digests);
        }
        if let Some(form) = self.cleared_form() {
            return Ok(form.digests);
        }
        Ok(MessageDigests::of(&self.encoded(false, encode)?))
    }

    fn compacted(&self) -> bool {
        self.0.stored(|stored| stored.compacted).unwrap_or_else(|| {
            self.0.flag(COMPACTED_KNOWN, COMPACTED, || {
                if !self.mentions("compaction") {
                    return false;
                }
                <Message as WireMessage>::compacted(&self.typed())
            })
        })
    }

    fn planned(&self) -> Option<PlannedMessage> {
        let cleared = self.is_cleared();
        if let Some(planned) = self.0.stored(|stored| {
            let key = stored.key();
            let splices = match cleared {
                true => Arc::clone(&stored.splices),
                false => Arc::from([]),
            };
            match stored.resident() {
                Some(owner) => PlannedMessage::held(key, owner, stored.length(), splices),
                None => {
                    PlannedMessage::cached(key, Weak::clone(&UNLOADED), stored.length(), splices)
                }
            }
        }) {
            return Some(planned);
        }
        let form = self.cleared_form()?;
        let (record, owner, splices) = form.planned.as_deref()?;
        let original = u32::try_from(owner.len()).ok()?;
        let owner = match owner.clone().into_whole() {
            Ok(owner) => owner,
            Err(slice) => Arc::from(slice.as_str()),
        };
        Some(PlannedMessage::held(
            Arc::from(record.key()),
            owner,
            original,
            Arc::clone(splices),
        ))
    }

    fn shared_wire(&self) -> Option<SharedStr> {
        if self.is_cleared() {
            return None;
        }
        match self.0.content().as_deref()? {
            Content::Wire(slice) => Some(slice.clone()),
            Content::Full(full) => full.0.shared().ok(),
            Content::Zstd(_) | Content::Paged(_) | Content::Stored(_) => None,
        }
    }

    fn external_wire(&self) -> Option<(Arc<crate::ExternalChunk>, std::ops::Range<usize>)> {
        if self.is_cleared() || self.0.content().is_some() {
            return None;
        }
        let chunk = self.0.external_chunk.load_full()?;
        let start = self.0.external_start.load(Ordering::Acquire) as usize;
        let end = self.0.external_end.load(Ordering::Acquire) as usize;
        Some((chunk, start..end))
    }

    fn adopt_wire(&self, slice: SharedStr) {
        if self.has_cleared_bit() {
            return;
        }
        let Some(current) = self.0.content() else {
            return;
        };
        match &*current {
            Content::Wire(existing) => {
                if Arc::ptr_eq(existing.owner(), slice.owner()) && existing.range() == slice.range()
                {
                    return;
                }
                debug_assert_eq!(existing.as_str(), slice.as_str());
            }
            Content::Full(full) if full.1.is_none() => {
                if full.0.json().ok() != Some(slice.as_str()) {
                    return;
                }
                if let Some(typed) = self.0.typed_loaded() {
                    self.0.capture_metadata(&typed, slice.as_str());
                }
            }
            Content::Stored(stored) if stored.is_resident() => {
                let same = match &stored.loaded {
                    Some(loaded) => **loaded == *slice.as_str(),
                    None => self.0.flags.load(Ordering::Acquire) & OWNER_ENCODED != 0,
                };
                if stored.length() as usize != slice.len() || !same {
                    return;
                }
            }
            _ => return,
        }
        let hot = self.0.ensure_hot();
        let previous = hot
            .content
            .compare_and_swap(&current, Some(Arc::new(Content::Wire(slice))));
        if previous
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, &current))
            && !crate::sim::mutated(crate::sim::Mutation::WireTypedKept)
        {
            hot.typed.store(None);
        }
    }

    fn adopt_wire_external(
        &self,
        chunk: Arc<crate::ExternalChunk>,
        range: std::ops::Range<usize>,
        json: &str,
    ) {
        if self.has_cleared_bit() {
            if !crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
                self.0.clear_cleared();
                self.0.clear_typed();
                self.0.try_drop_hot();
            }
            return;
        }
        let Ok(start) = u32::try_from(range.start) else {
            return;
        };
        let Ok(end) = u32::try_from(range.end) else {
            return;
        };
        if let Some(existing) = self.0.external_chunk.load_full()
            && existing.id() == chunk.id()
            && self.0.external_start.load(Ordering::Acquire) == start
            && self.0.external_end.load(Ordering::Acquire) == end
        {
            self.0.try_drop_hot();
            return;
        }
        let current = self.0.content();
        match current.as_deref() {
            Some(Content::Wire(existing)) => {
                if existing.as_str() != json {
                    return;
                }
            }
            Some(Content::Full(full)) if full.1.is_none() => {
                if full.0.json().ok() != Some(json) {
                    return;
                }
            }
            Some(Content::Stored(stored)) if stored.is_resident() => {
                let same = match &stored.loaded {
                    Some(loaded) => **loaded == *json,
                    None => self.0.flags.load(Ordering::Acquire) & OWNER_ENCODED != 0,
                };
                if stored.length() as usize != json.len() || !same {
                    return;
                }
            }
            None => {}
            _ => return,
        }
        if let Some(typed) = self.0.typed_loaded() {
            self.0.capture_metadata(&typed, json);
        } else {
            let f = self.0.flags.load(Ordering::Acquire);
            if f & LAYOUT_PLAIN == 0 && MessageLayout::from_json(self.0.role(), json).is_some() {
                self.0.flags.fetch_or(LAYOUT_PLAIN, Ordering::AcqRel);
            }
            if f & RESULTS_MASK == 0 {
                if !json.contains("\"tool_result\"") {
                    self.0.record_results_meta(&[]);
                } else if let Some(fast) = fast_result_tokens(json) {
                    self.0.record_results_meta(&fast);
                    if (self.0.flags.load(Ordering::Acquire) & RESULTS_MASK) == RESULTS_TAG_HOT {
                        let _ = self.0.ensure_hot().results.set(fast);
                    }
                }
            }
            if f & IMAGES_MASK == 0 && !json.contains("\"image\"") {
                self.0.record_images_meta(0);
            }
            if f & TURN_START_KNOWN == 0
                && self.0.role() == Role::User
                && !json.contains("\"tool_result\"")
            {
                self.0
                    .flags
                    .fetch_or(TURN_START_KNOWN | TURN_START, Ordering::AcqRel);
            }
            if f & COMPANIONS_KNOWN == 0
                && (!json.contains("\"tool_result\"")
                    || (!json.contains("\"tool_reference\"")
                        && !json.contains("\"is_error\":true")
                        && !json.contains("\"is_error\": true")))
            {
                self.0.flags.fetch_or(COMPANIONS_KNOWN, Ordering::AcqRel);
            }
        }
        if self.0.marks.load(Ordering::Acquire) & WORDS_KNOWN == 0 {
            let words = escaped_words(json);
            self.0.marks.fetch_or(words | WORDS_KNOWN, Ordering::AcqRel);
            if words & (1 << 4) == 0 && self.0.flags.load(Ordering::Acquire) & COMPACTED_KNOWN == 0
            {
                self.0.flags.fetch_or(COMPACTED_KNOWN, Ordering::AcqRel);
            }
        }
        self.0.external_start.store(start, Ordering::Release);
        self.0.external_end.store(end, Ordering::Release);
        self.0.external_chunk.store(Some(chunk));
        if let Some(hot) = self.0.hot() {
            let previous = hot.content.compare_and_swap(&current, None);
            let matched = match (previous.as_ref(), current.as_ref()) {
                (Some(prev), Some(curr)) => Arc::ptr_eq(prev, curr),
                (None, None) => true,
                _ => false,
            };
            if matched && !crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
                hot.typed.store(None);
                self.0.try_drop_hot();
            }
        }
    }

    fn encoded<'a>(
        &'a self,
        subscription: bool,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        assert!(
            !self.reaches_wire_uncleared(),
            "a paged message reached the wire without its clearing"
        );
        if self.is_cleared() {
            if let (false, Some(form)) = (subscription, self.cleared_form()) {
                return Ok(Encoded::Shared(Arc::clone(&form.written)));
            }
            if !subscription
                && let Some(content) = self.0.content()
                && let Some(stored) = content.stored()
                && stored.is_resident()
            {
                return Ok(match stored.paged_str() {
                    Some(paged) => Encoded::Shared(paged),
                    None => Encoded::Owned(
                        stored.with_owner(|owner| crate::spliced(owner, &stored.splices)),
                    ),
                });
            }
            let typed = self.typed();
            return match subscription {
                true => encode(&typed).map(Encoded::Owned),
                false => Ok(Encoded::Owned(serde_json::to_string(&*typed)?)),
            };
        }
        if self.0.content().is_none()
            && let Some(json) = self.0.external_json()
        {
            if !subscription {
                return Ok(Encoded::Owned(json));
            }
            return crate::subscription_wire::encode_record(&json).map(Encoded::Owned);
        }
        let content = self.json()?;
        if let Some(stored) = content.stored() {
            if !subscription {
                self.0.flags.fetch_or(OWNER_ENCODED, Ordering::AcqRel);
                return Ok(Encoded::Shared(stored.owner()));
            }
            self.0.flags.fetch_and(!OWNER_ENCODED, Ordering::AcqRel);
            return encode(&self.0.typed()).map(Encoded::Owned);
        }
        if let Content::Wire(slice) = &*content {
            if !subscription {
                return Ok(Encoded::Slice(slice.clone()));
            }
            let json = slice.as_str();
            let mut wire = None;
            let same = self.0.flag(SAME_WIRE_KNOWN, SAME_WIRE, || {
                let encoded = encode(&self.0.typed());
                let same = encoded.as_deref().is_ok_and(|encoded| encoded == json);
                wire = Some(encoded);
                same
            });
            if same {
                return Ok(Encoded::Slice(slice.clone()));
            }
            return match wire {
                Some(wire) => wire.map(Encoded::Owned),
                None => crate::subscription_wire::encode_record(json).map(Encoded::Owned),
            };
        }
        if let Content::Zstd(bytes) = &*content {
            let json = decompress_wire(bytes);
            if !subscription {
                return Ok(Encoded::Owned(json));
            }
            return crate::subscription_wire::encode_record(&json).map(Encoded::Owned);
        }
        let payload = content
            .payload()
            .expect("a resident message holds its payload");
        let shared = || {
            payload
                .shared_json()
                .map_err(|error| ClaudeError::Protocol(error.to_string()))
        };
        if !subscription {
            return shared().map(Encoded::Shared);
        }
        if content.original().is_some() {
            return encode(&self.0.typed()).map(Encoded::Owned);
        }
        let json = content.json().expect("a message's bytes are resolved");
        let mut wire = None;
        let same = self.0.flag(SAME_WIRE_KNOWN, SAME_WIRE, || {
            let encoded = encode(&self.0.typed());
            let same = encoded.as_deref().is_ok_and(|encoded| encoded == json);
            wire = Some(encoded);
            same
        });
        if same {
            return shared().map(Encoded::Shared);
        }
        match wire {
            Some(wire) => wire.map(Encoded::Owned),
            None => crate::subscription_wire::encode_record(json).map(Encoded::Owned),
        }
    }
}

#[derive(Clone)]
pub(super) struct CodeRound(Arc<Round>);

struct Round {
    record: EncodedPayload,
    bytes: usize,
}

impl CodeRound {
    #[cfg(not(nanocode_gates_only))]
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn record(&self) -> serde_json::Result<EncodedPayload> {
        Ok(self.0.record.clone())
    }

    pub(super) fn bytes(&self) -> usize {
        self.0.bytes
    }

    fn json(&self) -> &str {
        self.0.record.json().expect("a code round keeps its bytes")
    }
}

impl From<serde_json::Value> for CodeRound {
    fn from(value: serde_json::Value) -> Self {
        let json = serde_json::to_string(&value).expect("a JSON value serializes");
        Self(Arc::new(Round {
            bytes: super::bounded_json_len(&value, usize::MAX),
            record: EncodedPayload::from_json(json.into()),
        }))
    }
}

impl PartialEq for CodeRound {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.json() == other.json()
    }
}

impl Serialize for CodeRound {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::from_str::<&serde_json::value::RawValue>(self.json())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for CodeRound {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(deserializer).map(Self::from)
    }
}

#[cfg(not(nanocode_gates_only))]
static ADMITTED_EPOCH: AtomicU64 = AtomicU64::new(1);
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

fn admitted_hash(id: &str) -> u64 {
    id.bytes().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

fn narrow(value: usize, what: &str) -> u32 {
    u32::try_from(value)
        .unwrap_or_else(|_| panic!("admitted tool ids hold {value} {what}, past u32"))
}

struct AdmittedRun {
    text: Box<str>,
    ends: Box<[u32]>,
    hashes: Box<[u64]>,
    slots: Box<[u32]>,
}

impl AdmittedRun {
    fn one(id: &str) -> Self {
        Self {
            text: id.into(),
            ends: Box::new([narrow(id.len(), "bytes")]),
            hashes: Box::new([admitted_hash(id)]),
            slots: Box::new([0]),
        }
    }

    const fn len(&self) -> usize {
        self.ends.len()
    }

    fn id(&self, at: usize) -> &str {
        let start = at
            .checked_sub(1)
            .map_or(0, |before| self.ends[before] as usize);
        &self.text[start..self.ends[at] as usize]
    }

    fn find(&self, id: &str, hash: u64) -> Option<usize> {
        let from = self.hashes.partition_point(|stored| *stored < hash);
        self.hashes[from..]
            .iter()
            .zip(&self.slots[from..])
            .take_while(|(stored, _)| **stored == hash)
            .map(|(_, slot)| *slot as usize)
            .find(|slot| self.id(*slot) == id)
    }

    fn joined(older: &Self, newer: &Self) -> Self {
        let offset = narrow(older.text.len(), "bytes");
        let shift = narrow(older.len(), "ids");
        let ends = older
            .ends
            .iter()
            .copied()
            .chain(newer.ends.iter().map(|end| {
                end.checked_add(offset)
                    .expect("admitted tool id bytes fit u32")
            }))
            .collect();
        let mut pairs = older
            .hashes
            .iter()
            .copied()
            .zip(older.slots.iter().copied())
            .chain(
                newer
                    .hashes
                    .iter()
                    .copied()
                    .zip(newer.slots.iter().map(|slot| slot + shift)),
            )
            .collect::<Vec<_>>();
        pairs.sort_unstable();
        Self {
            text: [&*older.text, &*newer.text].concat().into(),
            ends,
            hashes: pairs.iter().map(|(hash, _)| *hash).collect(),
            slots: pairs.iter().map(|(_, slot)| *slot).collect(),
        }
    }
}

pub(super) struct AdmittedIds {
    runs: Vec<Arc<AdmittedRun>>,
    len: usize,
    #[cfg(not(nanocode_gates_only))]
    epoch: u64,
}

impl Default for AdmittedIds {
    fn default() -> Self {
        Self {
            runs: Vec::new(),
            len: 0,
            #[cfg(not(nanocode_gates_only))]
            epoch: ADMITTED_EPOCH.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Clone for AdmittedIds {
    fn clone(&self) -> Self {
        Self {
            runs: self.runs.clone(),
            len: self.len,
            #[cfg(not(nanocode_gates_only))]
            epoch: ADMITTED_EPOCH.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl PartialEq for AdmittedIds {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.ids_from(0).all(|id| other.contains(id))
    }
}

impl AdmittedIds {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    pub(super) fn position(&self, id: &str) -> Option<usize> {
        let hash = admitted_hash(id);
        let mut first = 0;
        for run in &self.runs {
            if let Some(at) = run.find(id, hash) {
                return Some(first + at);
            }
            first += run.len();
        }
        None
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn len(&self) -> usize {
        self.len
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn listed(&self, messages: &[HistoryMessage]) -> Self {
        let listed = messages
            .iter()
            .flat_map(tool_use_ids)
            .collect::<HashSet<_>>();
        let mut kept = Self::default();
        for id in self.ids_from(0).filter(|id| listed.contains(*id)) {
            kept.insert(id);
        }
        kept
    }

    fn ids_from(&self, from: usize) -> impl Iterator<Item = &str> {
        let mut first = 0;
        self.runs.iter().flat_map(move |run| {
            let start = first;
            first += run.len();
            (from.saturating_sub(start).min(run.len())..run.len()).map(|at| run.id(at))
        })
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn before(&self, end: usize) -> impl Iterator<Item = &str> {
        assert!(end <= self.len, "a mark never passes the admitted ids");
        self.ids_from(0).take(end)
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn since(&self, seen: usize) -> impl Iterator<Item = &str> {
        self.ids_from(seen)
    }

    pub(super) fn insert(&mut self, id: &str) {
        if self.contains(id) {
            return;
        }
        self.runs.push(Arc::new(AdmittedRun::one(id)));
        self.len += 1;
        while let [.., older, newer] = self.runs.as_slice()
            && older.len() == newer.len()
            && !crate::sim::mutated(crate::sim::Mutation::AdmittedRunsUnjoined)
        {
            let joined = AdmittedRun::joined(older, newer);
            self.runs.truncate(self.runs.len() - 2);
            self.runs.push(Arc::new(joined));
        }
    }
}

impl Extend<String> for AdmittedIds {
    fn extend<I: IntoIterator<Item = String>>(&mut self, ids: I) {
        for id in ids {
            self.insert(&id);
        }
    }
}

impl Extend<Arc<str>> for AdmittedIds {
    fn extend<I: IntoIterator<Item = Arc<str>>>(&mut self, ids: I) {
        for id in ids {
            self.insert(&id);
        }
    }
}

impl IntoIterator for AdmittedIds {
    type Item = Arc<str>;
    type IntoIter = std::vec::IntoIter<Arc<str>>;

    fn into_iter(self) -> Self::IntoIter {
        self.ids_from(0)
            .map(Arc::from)
            .collect::<Vec<_>>()
            .into_iter()
    }
}

impl Serialize for AdmittedIds {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.ids_from(0))
    }
}

impl<'de> Deserialize<'de> for AdmittedIds {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut ids = Self::default();
        ids.extend(Vec::<String>::deserialize(deserializer)?);
        Ok(ids)
    }
}

pub(super) fn tool_use_ids(message: &HistoryMessage) -> Vec<String> {
    if message.role() != Role::Assistant || !message.mentions("tool_use") {
        return Vec::new();
    }
    if let Some(ids) = message.stored_tool_uses() {
        return ids.to_vec();
    }
    message
        .view()
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn media_placeholders(messages: &mut [HistoryMessage]) {
    let placeholder = |kind: &str| match kind {
        "image" => Some("[image]"),
        "document" => Some("[document]"),
        _ => None,
    };
    let media = |block: &ContentBlock| match block {
        ContentBlock::Image { .. } | ContentBlock::Document { .. } => true,
        ContentBlock::ToolResult {
            content: crate::ToolResultContent::Blocks(blocks),
            ..
        } => blocks
            .iter()
            .any(|block| block["type"].as_str().and_then(placeholder).is_some()),
        _ => false,
    };
    for message in messages {
        if !(message.mentions("image") || message.mentions("document"))
            || !message.any_block(&media)
        {
            continue;
        }
        for block in &mut message.make_mut().content {
            match block {
                ContentBlock::Image { .. } => *block = ContentBlock::text("[image]"),
                ContentBlock::Document { .. } => *block = ContentBlock::text("[document]"),
                ContentBlock::ToolResult {
                    content: crate::ToolResultContent::Blocks(blocks),
                    ..
                } => {
                    for block in blocks {
                        if let Some(text) = block["type"].as_str().and_then(placeholder) {
                            *block = serde_json::json!({"type": "text", "text": text});
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn is_mid_turn_synthetic_user(message: &HistoryMessage) -> bool {
    let view = message.view();
    !view.content.is_empty()
        && view.content.iter().all(|block| match block {
            ContentBlock::Text { text, .. } => {
                (text.starts_with(super::DEVELOPER_NOTICE_OPEN)
                    && text.ends_with(super::DEVELOPER_NOTICE_CLOSE))
                    || text == super::REFUSAL_CONTINUATION
                    || text == super::OUTPUT_LIMIT_CONTINUATION
                    || text == super::THINKING_ONLY_OUTPUT_LIMIT_CONTINUATION
            }
            _ => false,
        })
}

pub(super) fn strip_closed_thinking(messages: &mut History) {
    let old_heuristic = |message: &HistoryMessage| {
        message.role() == Role::User
            && message.any_block(|block| !matches!(block, ContentBlock::ToolResult { .. }))
    };
    let open = if crate::sim::mutated(crate::sim::Mutation::TurnThinkingStrippedByMidTurnUser) {
        messages.iter().rposition(old_heuristic)
    } else {
        messages
            .iter()
            .rposition(|message| message.user_turn_start() && !is_mid_turn_synthetic_user(message))
            .or_else(|| messages.iter().rposition(HistoryMessage::user_turn_start))
            .or_else(|| messages.iter().rposition(old_heuristic))
    };
    let Some(open) = open else {
        return;
    };
    strip_thinking_before(messages, open);
}

pub(super) fn strip_thinking(messages: &mut History) {
    strip_thinking_before(messages, messages.len());
}

fn holds_thinking(message: &HistoryMessage) -> bool {
    message.mentions("thinking")
        && message.any_block(|block| {
            matches!(
                block,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        })
}

fn strip_thinking_before(messages: &mut History, end: usize) {
    if !messages[..end].iter().any(|message| {
        holds_thinking(message)
            || (message.view().content.is_empty() && !message.is_effort_update())
    }) {
        return;
    }
    let messages = messages.vec_mut();
    let mut current = messages.split_off(end);
    messages.retain_mut(|message| {
        if message.mentions("thinking")
            && message.any_block(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                )
            })
        {
            message.make_mut().content.retain(|block| {
                !matches!(
                    block,
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                )
            });
        }
        !message.view().content.is_empty() || message.is_effort_update()
    });
    messages.append(&mut current);
}

struct IndexReader<'a>(&'a [u8]);

static NO_SPLICES: LazyLock<Arc<[Splice]>> = LazyLock::new(|| Arc::from([]));

static NO_TOOL_USES: LazyLock<Arc<[String]>> = LazyLock::new(|| Arc::from([]));

struct IndexHead {
    role: Role,
    key: Option<Arc<str>>,
    layout: MessageLayout,
    stored_words: u16,
    turn_start: bool,
    compacted: bool,
    companions: bool,
    paged: bool,
    splices: Vec<Splice>,
}

impl<'a> IndexReader<'a> {
    fn head(&mut self, length: Option<u32>) -> Option<IndexHead> {
        let role = match self.array::<1>()? {
            [0] => Role::User,
            [1] => Role::Assistant,
            _ => return None,
        };
        let key = self.key()?;
        if key
            .as_deref()
            .is_some_and(|key| !EncodedPayload::is_key(key))
        {
            return None;
        }
        Some(IndexHead {
            role,
            key,
            layout: MessageLayout::unpacked(self.array()?)?,
            stored_words: u16::from_le_bytes(self.array()?),
            turn_start: self.flag()?,
            compacted: self.flag()?,
            companions: self.flag()?,
            paged: self.flag()?,
            splices: self.splices(length)?,
        })
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn flag(&mut self) -> Option<bool> {
        match self.array::<1>()? {
            [0] => Some(false),
            [1] => Some(true),
            _ => None,
        }
    }

    fn text(&mut self) -> Option<&'a str> {
        let length = usize::try_from(self.u32()?).ok()?;
        std::str::from_utf8(self.take(length)?).ok()
    }

    fn counted<T>(&mut self, width: usize) -> Option<(u32, Vec<T>)> {
        let count = self.u32()?;
        let capacity = usize::try_from(count).ok()?.min(self.0.len() / width);
        Some((count, Vec::with_capacity(capacity)))
    }

    fn splices(&mut self, length: Option<u32>) -> Option<Vec<Splice>> {
        let (count, mut splices) = self.counted(8)?;
        for _ in 0..count {
            let (start, end) = (self.u32()?, self.u32()?);
            if start > end
                || length.is_some_and(|length| end > length)
                || splices.last().is_some_and(|last: &Splice| last.end > start)
            {
                return None;
            }
            splices.push(Splice {
                start,
                end,
                with: CLEARED_JSON,
            });
        }
        Some(splices)
    }

    fn results(&mut self) -> Option<Vec<(usize, u64)>> {
        let (count, mut results) = self.counted(12)?;
        for _ in 0..count {
            let block = usize::try_from(self.u32()?).ok()?;
            results.push((block, u64::from_le_bytes(self.array()?)));
        }
        Some(results)
    }

    fn tool_uses(&mut self) -> Option<Arc<[String]>> {
        let (count, mut tool_uses) = self.counted(4)?;
        if count == 0 {
            return Some(Arc::clone(&NO_TOOL_USES));
        }
        for _ in 0..count {
            tool_uses.push(self.text()?.to_owned());
        }
        Some(tool_uses.into())
    }

    fn key(&mut self) -> Option<Option<Arc<str>>> {
        match self.flag()? {
            false => Some(None),
            true => self.text().map(|key| Some(Arc::from(key))),
        }
    }
}

fn put_index_text(index: &mut Vec<u8>, text: &str) -> Option<()> {
    index.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
    index.extend_from_slice(text.as_bytes());
    Some(())
}

fn derived_key(digests: &MessageDigests) -> String {
    format!("b3:{}", digests.sent().to_hex())
}

pub(crate) fn packed_index(json: &Arc<str>, message: &Message, scanned: Scan) -> Option<Vec<u8>> {
    if message.output_config.is_some() || scanned.resident {
        return None;
    }
    let role = match message.role {
        Role::User => 0,
        Role::Assistant => 1,
        Role::System => return None,
    };
    let entry = Entry::new(message, None, None);
    let record = EncodedPayload::from_json(Arc::clone(json));
    let stored = entry.indexed_for(&record, message, false, |_| scanned, |_| None)?;
    let layout = stored.layout.packed()?;
    let hot = entry.hot()?;
    let results = hot.results.get()?;
    assert_eq!(
        entry.flags.load(Ordering::Acquire) & IMAGES_MASK,
        IMAGES_TAG_ZERO,
        "an indexed message holds no image"
    );
    assert!(
        entry.flags.load(Ordering::Acquire) & COMPANIONS_KNOWN != 0,
        "an index knows its companions"
    );
    let mut index = vec![role];
    let derived = record.keyed_by_whole_hash();
    index.push(u8::from(!derived));
    if !derived {
        put_index_text(&mut index, &stored.key())?;
    }
    index.extend_from_slice(&layout);
    index.extend_from_slice(&stored.words.to_le_bytes());
    index.push(u8::from(stored.turn_start));
    index.push(u8::from(stored.compacted));
    index.push(u8::from(
        entry.flags.load(Ordering::Acquire) & COMPANIONS != 0,
    ));
    index.push(u8::from(stored.is_paged));
    assert_eq!(
        stored.splices.is_empty(),
        results.is_empty(),
        "an index clears exactly the messages with results"
    );
    index.extend_from_slice(&u32::try_from(stored.splices.len()).ok()?.to_le_bytes());
    for splice in stored.splices.iter() {
        assert_eq!(
            splice.with, CLEARED_JSON,
            "an index splices only cleared results"
        );
        index.extend_from_slice(&splice.start.to_le_bytes());
        index.extend_from_slice(&splice.end.to_le_bytes());
    }
    index.extend_from_slice(&u32::try_from(results.len()).ok()?.to_le_bytes());
    for &(block, tokens) in results.iter() {
        index.extend_from_slice(&u32::try_from(block).ok()?.to_le_bytes());
        index.extend_from_slice(&tokens.to_le_bytes());
    }
    index.extend_from_slice(&u32::try_from(stored.tool_uses.len()).ok()?.to_le_bytes());
    for id in stored.tool_uses.iter() {
        put_index_text(&mut index, id)?;
    }
    Some(index)
}

impl HistoryMessage {
    pub(super) fn unpacked(json: Arc<str>, words: u32, index: &[u8]) -> Option<Self> {
        Self::unpacked_from(Some(json), None, Some(words), index)
    }

    pub(super) fn unpacked_cold(cold: ColdSlot, words: Option<u32>, index: &[u8]) -> Option<Self> {
        Self::unpacked_from(None, Some(cold), words, index)
    }

    fn unpacked_from(
        json: Option<Arc<str>>,
        cold: Option<ColdSlot>,
        words: Option<u32>,
        index: &[u8],
    ) -> Option<Self> {
        if words.is_some_and(|words| words & WORDS_KNOWN == 0) {
            return None;
        }
        let known_length = match (&json, &cold) {
            (Some(json), _) => Some(u32::try_from(json.len()).ok()?),
            (None, Some(_)) => None,
            (None, None) => return None,
        };
        let mut reader = IndexReader(index);
        let IndexHead {
            role,
            key,
            layout,
            stored_words,
            turn_start,
            compacted,
            companions,
            paged,
            splices,
        } = reader.head(known_length)?;
        let words = words.unwrap_or(u32::from(stored_words) | WORDS_KNOWN);
        let results = reader.results()?;
        let tool_uses = reader.tool_uses()?;
        if !reader.0.is_empty() || splices.len() != results.len() {
            return None;
        }
        let splices: Arc<[Splice]> = match splices.is_empty() {
            true => Arc::clone(&NO_SPLICES),
            false => splices.into(),
        };
        if paged && results.is_empty() {
            return None;
        }
        if json.is_none() && cold.is_none() {
            return None;
        }
        let stored = Stored {
            key: key.map_or_else(OnceLock::new, OnceLock::from),
            length: known_length.map_or_else(OnceLock::new, OnceLock::from),
            digests: OnceLock::new(),
            layout,
            words: stored_words,
            turn_start,
            compacted,
            is_paged: paged,
            paged: OnceLock::new(),
            splices,
            cleared: OnceLock::new(),
            tool_uses,
            loaded: json,
            cold,
            check: OnceLock::new(),
        };
        let flags = encode_role(role)
            | IMAGES_TAG_ZERO
            | COMPANIONS_KNOWN
            | HOLD_SETTLED
            | if companions { COMPANIONS } else { 0 };
        let results_box = results.into_boxed_slice();
        let hot = Arc::new(HotEntry {
            typed: if crate::sim::mutated(crate::sim::Mutation::WireTypedKept) {
                SwapOption::new(
                    serde_json::from_str::<Message>(&stored.resident().unwrap_or_default())
                        .ok()
                        .map(Arc::new),
                )
            } else {
                SwapOption::empty()
            },
            content: SwapOption::new(Some(Arc::new(Content::Stored(Box::new(stored))))),
            cleared: SwapOption::empty(),
            results: OnceLock::from(results_box),
            images: AtomicU32::new(0),
            output: None,
        });
        let entry = Entry {
            hot: SwapOption::new(Some(Arc::clone(&hot))),
            external_chunk: SwapOption::empty(),
            external_start: AtomicU32::new(0),
            external_end: AtomicU32::new(0),
            flags: AtomicU32::new(flags),
            marks: AtomicU32::new(words | STORED_MARK),
        };
        if let Some(res) = hot.results.get() {
            entry.record_results_meta(res);
        }
        Some(Self(Arc::new(entry), wire_id()))
    }
}
