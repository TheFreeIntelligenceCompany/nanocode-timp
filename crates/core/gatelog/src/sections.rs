use std::sync::Arc;

use nanocode_digest::xxh64;
use nanocode_durability_core::{SectionSource, StoreError};

use crate::dictionary::{self, Codec};
use crate::store::SnapshotSink;
use crate::wire::{CHECK_BYTES, SnapshotReader, SnapshotWriter, WireError, seal_stream_with};

pub const HEAD: u8 = 0;
pub const GATELOG_COLD: u8 = 1;
pub const GATELOG_INDEX: u8 = 2;
pub const FOLD_COLD: u8 = 3;
pub const WIRE_BODY: u8 = 4;
pub const VALUES: u8 = 5;

pub const REQUIRED: [u8; 4] = [HEAD, GATELOG_COLD, GATELOG_INDEX, FOLD_COLD];

pub const OPTIONAL: u8 = 1;

pub const RAW: u8 = 0;
pub const ZSTD: u8 = 1;

const ENTRY_BYTES: usize = 24;
const PACKED_HEAD: usize = 16;

const fn packed_seed(session_key: u64, dictionary: u32) -> u64 {
    session_key ^ (dictionary as u64).rotate_left(32)
}
const SECTIONS_MAX: usize = 16;

#[derive(Clone)]
pub struct Section {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub dictionary: u32,
    pub bytes: Vec<u8>,
    pub source: Option<Arc<dyn SectionSource>>,
    pub regions: Vec<Region>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: usize,
    pub cut: Option<usize>,
}

impl std::fmt::Debug for Section {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Section")
            .field("kind", &self.kind)
            .field("flags", &self.flags)
            .field("codec", &self.codec)
            .field("len", &self.len())
            .finish()
    }
}

impl PartialEq for Section {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.flags == other.flags
            && self.codec == other.codec
            && self.dictionary == other.dictionary
            && self.bytes == other.bytes
            && self.source.is_none()
            && other.source.is_none()
    }
}

impl Section {
    #[must_use]
    pub fn len(&self) -> usize {
        self.source.as_ref().map_or(self.bytes.len(), |source| {
            usize::try_from(source.section_len()).unwrap_or(usize::MAX)
        })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn packed(
        kind: u8,
        codec: Codec,
        session_key: u64,
        plain: Vec<u8>,
    ) -> Result<Self, WireError> {
        let Codec::Zstd { dictionary, .. } = codec else {
            return Ok(Self::raw(kind, plain));
        };
        let level = crate::dictionary::Level::new(crate::dictionary::LEVEL_MAX)
            .expect("the highest gate codec level is a level");
        let frame = dictionary::compress(&plain, dictionary, level)?;
        if frame.len() + PACKED_HEAD >= plain.len() - plain.len() / 8 {
            return Ok(Self::raw(kind, plain));
        }
        let id =
            u32::try_from(dictionary.id()).map_err(|_| WireError::Dictionary(dictionary.id()))?;
        let mut bytes = Vec::with_capacity(PACKED_HEAD + frame.len());
        bytes.extend_from_slice(&(plain.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&xxh64(&plain, packed_seed(session_key, id)).to_le_bytes());
        bytes.extend_from_slice(&frame);
        Ok(Self {
            kind,
            flags: 0,
            codec: ZSTD,
            dictionary: id,
            bytes,
            source: None,
            regions: Vec::new(),
        })
    }

    #[must_use]
    pub fn sourced(kind: u8, source: Arc<dyn SectionSource>) -> Self {
        Self {
            kind,
            flags: 0,
            codec: RAW,
            dictionary: 0,
            bytes: Vec::new(),
            source: Some(source),
            regions: Vec::new(),
        }
    }

    #[must_use]
    pub const fn raw(kind: u8, bytes: Vec<u8>) -> Self {
        Self {
            kind,
            flags: 0,
            codec: RAW,
            dictionary: 0,
            bytes,
            source: None,
            regions: Vec::new(),
        }
    }

    #[must_use]
    pub fn regions(mut self, regions: Vec<Region>) -> Self {
        self.regions = regions;
        self
    }

    pub fn streamed<E: From<WireError>>(
        kind: u8,
        codec: Codec,
        produce: impl FnMut(&mut SnapshotWriter) -> Result<(), E>,
    ) -> Result<Self, E> {
        let (dictionary, bytes) = seal_stream_with(codec, produce)?;
        Ok(match dictionary {
            None => Self::raw(kind, bytes),
            Some(id) => Self {
                kind,
                flags: 0,
                codec: ZSTD,
                dictionary: u32::try_from(id).map_err(|_| WireError::Dictionary(id))?,
                bytes,
                source: None,
                regions: Vec::new(),
            },
        })
    }
}

#[must_use]
pub fn seal_sections(session_key: u64, mut sections: Vec<Section>) -> Result<Vec<u8>, WireError> {
    nanocode_sync::sort::insertion_by(&mut sections, |a, b| a.kind.cmp(&b.kind));
    assert!(
        sections.windows(2).all(|pair| pair[0].kind < pair[1].kind),
        "a snapshot holds each section kind once"
    );
    assert!(
        (1..=SECTIONS_MAX).contains(&sections.len()),
        "a snapshot holds between one and {SECTIONS_MAX} sections"
    );
    let total: usize = sections.iter().map(Section::len).sum();
    let directory = 2 + sections.len() * ENTRY_BYTES;
    let mut body = Vec::with_capacity(directory + CHECK_BYTES + total);
    body.push(crate::formats::SECTIONED_SNAPSHOT);
    body.push(u8::try_from(sections.len()).expect("a snapshot's section count fits u8"));
    body.resize(directory + CHECK_BYTES, 0);
    for (index, section) in sections.iter().enumerate() {
        let at = body.len();
        match &section.source {
            Some(source) => source
                .write_section(&mut |chunk| {
                    body.extend_from_slice(chunk);
                    Ok(())
                })
                .map_err(|error| WireError::Codec(error.to_string()))?,
            None => body.extend_from_slice(&section.bytes),
        }
        let len = body.len() - at;
        if len != section.len() {
            return Err(WireError::Length {
                declared: section.len() as u64,
                actual: len as u64,
            });
        }
        let check = xxh64(&body[at..], session_key);
        let entry = &mut body[2 + index * ENTRY_BYTES..2 + (index + 1) * ENTRY_BYTES];
        entry[0] = section.kind;
        entry[1] = section.flags;
        entry[2] = section.codec;
        entry[3] = 0;
        entry[4..8].copy_from_slice(&section.dictionary.to_le_bytes());
        entry[8..16].copy_from_slice(&(len as u64).to_le_bytes());
        entry[16..24].copy_from_slice(&check.to_le_bytes());
    }
    let check = xxh64(&body[..directory], session_key);
    body[directory..directory + CHECK_BYTES].copy_from_slice(&check.to_le_bytes());
    assert_eq!(
        body.len(),
        directory + CHECK_BYTES + total,
        "a sealed snapshot is its directory and its sections"
    );
    Ok(body)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub dictionary: u32,
    pub at: usize,
    pub len: usize,
}

#[derive(Clone, Debug)]
pub struct Sections<'a> {
    body: &'a [u8],
    entries: Vec<Entry>,
}

fn word<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], WireError> {
    bytes
        .get(at..at + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or(WireError::Truncated)
}

#[must_use]
pub fn sectioned(body: &[u8]) -> bool {
    body.first()
        .is_some_and(|&version| version >= crate::formats::SECTIONED_SNAPSHOT)
}

impl<'a> Sections<'a> {
    pub fn open(session_key: u64, body: &'a [u8], verify: bool) -> Result<Self, WireError> {
        let [version] = word::<1>(body, 0)?;
        if version != crate::formats::SECTIONED_SNAPSHOT
        {
            return Err(WireError::Version(version));
        }
        let [count] = word::<1>(body, 1)?;
        let count = usize::from(count);
        if count == 0 || count > SECTIONS_MAX {
            return Err(WireError::Tag {
                what: "snapshot section count",
                byte: u8::try_from(count).unwrap_or(u8::MAX),
            });
        }
        let directory = 2 + count * ENTRY_BYTES;
        let stored = u64::from_le_bytes(word::<CHECK_BYTES>(body, directory)?);
        if verify {
            let computed = xxh64(&body[..directory], session_key);
            if stored != computed {
                return Err(WireError::Checksum { stored, computed });
            }
        }
        let mut at = directory + CHECK_BYTES;
        let mut entries = Vec::with_capacity(count);
        let mut last = None;
        for index in 0..count {
            let base = 2 + index * ENTRY_BYTES;
            let [kind, flags, codec, reserved] = word::<4>(body, base)?;
            let dictionary = u32::from_le_bytes(word::<4>(body, base + 4)?);
            let len = u64::from_le_bytes(word::<8>(body, base + 8)?);
            let check = u64::from_le_bytes(word::<8>(body, base + 16)?);
            if last.is_some_and(|last| kind <= last) {
                return Err(WireError::Tag {
                    what: "snapshot section order",
                    byte: kind,
                });
            }
            last = Some(kind);
            if flags & !OPTIONAL != 0 || reserved != 0 {
                return Err(WireError::Flags(flags | reserved));
            }
            let len = usize::try_from(len).map_err(|_| WireError::Truncated)?;
            let end = at.checked_add(len).ok_or(WireError::Truncated)?;
            let bytes = body.get(at..end).ok_or(WireError::Truncated)?;
            if verify {
                let computed = xxh64(bytes, session_key);
                if check != computed {
                    return Err(WireError::Checksum {
                        stored: check,
                        computed,
                    });
                }
            }
            match codec {
                RAW if dictionary == 0 => {}
                ZSTD if dictionary::shipped(u64::from(dictionary)).is_some() => {}
                RAW | ZSTD => return Err(WireError::Dictionary(u64::from(dictionary))),
                _ => {
                    return Err(WireError::Tag {
                        what: "snapshot section codec",
                        byte: codec,
                    });
                }
            }
            let known = kind <= VALUES;
            if known {
                entries.push(Entry {
                    kind,
                    flags,
                    codec,
                    dictionary,
                    at,
                    len,
                });
            } else if flags & OPTIONAL == 0 {
                return Err(WireError::Tag {
                    what: "required snapshot section",
                    byte: kind,
                });
            }
            at = end;
        }
        if at != body.len() {
            return Err(WireError::Trailing(body.len() - at));
        }
        for kind in REQUIRED {
            if !entries.iter().any(|entry| entry.kind == kind) {
                return Err(WireError::Tag {
                    what: "missing snapshot section",
                    byte: kind,
                });
            }
        }
        Ok(Self { body, entries })
    }

    #[must_use]
    pub fn entry(&self, kind: u8) -> Option<Entry> {
        self.entries
            .iter()
            .copied()
            .find(|entry| entry.kind == kind)
    }

    pub fn raw(&self, kind: u8) -> Result<Option<&'a [u8]>, WireError> {
        let Some(entry) = self.entry(kind) else {
            return Ok(None);
        };
        if entry.codec != RAW {
            return Err(WireError::Tag {
                what: "raw snapshot section codec",
                byte: entry.codec,
            });
        }
        Ok(Some(&self.body[entry.at..entry.at + entry.len]))
    }

    pub fn unpacked(
        &self,
        kind: u8,
        session_key: u64,
    ) -> Result<Option<std::borrow::Cow<'a, [u8]>>, WireError> {
        let Some(entry) = self.entry(kind) else {
            return Ok(None);
        };
        let bytes = &self.body[entry.at..entry.at + entry.len];
        if entry.codec == RAW {
            return Ok(Some(std::borrow::Cow::Borrowed(bytes)));
        }
        let plain_len = u64::from_le_bytes(word::<8>(bytes, 0)?);
        let stored = u64::from_le_bytes(word::<8>(bytes, 8)?);
        let frame = bytes.get(PACKED_HEAD..).ok_or(WireError::Truncated)?;
        let dictionary = dictionary::shipped(u64::from(entry.dictionary))
            .ok_or(WireError::Dictionary(u64::from(entry.dictionary)))?;
        let checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotPlainUnchecked);
        let plain = dictionary::decompress(frame, dictionary, checked.then_some(plain_len))?;
        let computed = xxh64(&plain, packed_seed(session_key, entry.dictionary));
        if checked && (plain.len() as u64 != plain_len || computed != stored) {
            return Err(WireError::Checksum { stored, computed });
        }
        Ok(Some(std::borrow::Cow::Owned(plain)))
    }

    pub fn reader(&self, kind: u8) -> Result<Option<SnapshotReader<'a>>, WireError> {
        let Some(entry) = self.entry(kind) else {
            return Ok(None);
        };
        let bytes = &self.body[entry.at..entry.at + entry.len];
        let dictionary = (entry.codec == ZSTD).then_some(u64::from(entry.dictionary));
        SnapshotReader::frame(bytes, dictionary).map(Some)
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
}

pub fn stored_sections(body: &[u8]) -> Result<Vec<Section>, WireError> {
    let [count] = word::<1>(body, 1)?;
    let count = usize::from(count);
    let mut at = 2 + count * ENTRY_BYTES + CHECK_BYTES;
    let mut sections = Vec::with_capacity(count);
    for index in 0..count {
        let base = 2 + index * ENTRY_BYTES;
        let [kind, flags, codec, _] = word::<4>(body, base)?;
        let dictionary = u32::from_le_bytes(word::<4>(body, base + 4)?);
        let len = usize::try_from(u64::from_le_bytes(word::<8>(body, base + 8)?))
            .map_err(|_| WireError::Truncated)?;
        let bytes = body.get(at..at + len).ok_or(WireError::Truncated)?.to_vec();
        at += len;
        sections.push(Section {
            kind,
            flags,
            codec,
            dictionary,
            bytes,
            source: None,
            regions: Vec::new(),
        });
    }
    Ok(sections)
}

pub const CHUNKED: u8 = 2;

const CHUNK_HEAD: usize = 8;
const TAIL_SEQ: u32 = u32::MAX;
const CHUNK_ENTRY: usize = 24;
const CHUNK_KEY: usize = 10;

#[derive(Clone, Copy, Debug)]
struct ChunkSizes {
    max: usize,
    small: usize,
    merged: usize,
    area: usize,
    inline_below: usize,
    tail: usize,
}

fn chunk_sizes() -> ChunkSizes {
    let sizes = if crate::sim::sections_verified() {
        ChunkSizes {
            max: 512,
            small: 128,
            merged: 3,
            area: 64,
            inline_below: 2048,
            tail: 96,
        }
    } else {
        ChunkSizes {
            max: 1 << 20,
            small: 64 << 10,
            merged: 8,
            area: 16 << 10,
            inline_below: 7 << 18,
            tail: 8 << 10,
        }
    };
    ChunkSizes {
        inline_below: crate::sim::snapshots_inline_below().unwrap_or(sizes.inline_below),
        ..sizes
    }
}

#[must_use]
pub fn chunks_pay(total: usize) -> bool {
    total >= chunk_sizes().inline_below
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub seq: u32,
    pub region: u32,
    pub len: u64,
    pub check: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chunks {
    generation: u32,
    next: u32,
    kinds: Vec<(u8, Vec<Chunk>)>,
    known: bool,
}

impl Chunks {
    #[must_use]
    pub fn holds(&self) -> bool {
        self.known && self.kinds.iter().any(|(_, chunks)| !chunks.is_empty())
    }

    #[must_use]
    pub const fn generation(&self) -> u32 {
        self.generation
    }

    #[must_use]
    pub fn rows(&self) -> usize {
        self.kinds.iter().map(|(_, chunks)| chunks.len()).sum()
    }

    fn of(&self, kind: u8) -> &[Chunk] {
        if !self.known {
            return &[];
        }
        self.kinds
            .iter()
            .find(|(held, _)| *held == kind)
            .map_or(&[], |(_, chunks)| chunks.as_slice())
    }
}

#[must_use]
pub fn chunk_key(kind: u8, generation: u32, seq: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(CHUNK_KEY);
    key.push(0);
    key.push(kind);
    key.extend_from_slice(&generation.to_be_bytes());
    key.extend_from_slice(&seq.to_be_bytes());
    key
}

fn parse_chunk_key(key: &[u8]) -> Option<(u8, u32, u32)> {
    if key.len() != CHUNK_KEY || key[0] != 0 {
        return None;
    }
    let generation = u32::from_be_bytes(key[2..6].try_into().ok()?);
    let seq = u32::from_be_bytes(key[6..10].try_into().ok()?);
    Some((key[1], generation, seq))
}

#[derive(Debug)]
pub struct Sealed {
    pub head: Vec<u8>,
    pub rows: Vec<(Vec<u8>, crate::SnapshotBytes)>,
    pub dropped: Vec<Vec<u8>>,
    pub cleared: bool,
    pub chunks: Chunks,
    pub len: u64,
    pub required_len: u64,
}

impl Sealed {
    #[must_use]
    pub fn written(&self) -> u64 {
        self.head.len() as u64
            + self
                .rows
                .iter()
                .map(|(_, body)| body.len() as u64)
                .sum::<u64>()
    }
}

struct Chunker<'p> {
    previous: &'p [Chunk],
    eligible: usize,
    kept: usize,
    verifying: bool,
    buffer: Vec<u8>,
    fresh: Vec<(u64, u64, crate::SnapshotBytes)>,
    max: usize,
    seed: u64,
    at: usize,
    cut: Option<usize>,
}

impl<'p> Chunker<'p> {
    fn new(previous: &'p [Chunk], sizes: ChunkSizes, seed: u64, cut: Option<usize>) -> Self {
        let small = previous
            .iter()
            .rev()
            .take_while(|chunk| chunk.len < sizes.small as u64)
            .count();
        let eligible = if small >= sizes.merged {
            previous.len() - small
        } else {
            previous.len()
        };
        Self {
            previous,
            eligible,
            kept: 0,
            verifying: eligible > 0,
            buffer: Vec::new(),
            fresh: Vec::new(),
            max: sizes.max,
            seed,
            at: 0,
            cut,
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        xxh64(bytes, self.seed) == self.previous[self.kept].check
    }

    fn emit(&mut self, bytes: Vec<u8>) {
        let len = bytes.len() as u64;
        let check = xxh64(&bytes, self.seed);
        self.fresh
            .push((len, check, crate::SnapshotBytes::from_vec(bytes)));
    }

    fn settle(&mut self, matched: bool) {
        if matched {
            self.kept += 1;
            self.buffer.clear();
            self.verifying = self.kept < self.eligible;
        } else {
            self.verifying = false;
            let start = self.at - self.buffer.len();
            if let Some(cut) = self.cut.filter(|&cut| cut > start && cut <= self.at) {
                let rest = self.buffer.split_off(cut - start);
                let out = std::mem::replace(&mut self.buffer, rest);
                self.emit(out);
            }
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if self.verifying {
                let want = usize::try_from(self.previous[self.kept].len).unwrap_or(usize::MAX);
                if self.buffer.is_empty() && bytes.len() >= want {
                    let matched = self.matches(&bytes[..want]);
                    if !matched {
                        self.buffer.extend_from_slice(&bytes[..want]);
                    }
                    self.at += want;
                    self.settle(matched);
                    bytes = &bytes[want..];
                    continue;
                }
                let take = (want - self.buffer.len()).min(bytes.len());
                self.buffer.extend_from_slice(&bytes[..take]);
                bytes = &bytes[take..];
                self.at += take;
                if self.buffer.len() == want {
                    let matched = self.matches(&self.buffer);
                    self.settle(matched);
                }
                continue;
            }
            self.split();
            let mut take = (self.max - self.buffer.len()).min(bytes.len());
            if let Some(cut) = self.cut.filter(|&cut| cut > self.at) {
                take = take.min(cut - self.at);
            }
            self.buffer.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            self.at += take;
            self.split();
            if self.cut == Some(self.at) && !self.buffer.is_empty() {
                let out = std::mem::take(&mut self.buffer);
                self.emit(out);
            }
        }
    }

    fn split(&mut self) {
        while self.buffer.len() >= self.max {
            let rest = self.buffer.split_off(self.max);
            let out = std::mem::replace(&mut self.buffer, rest);
            self.emit(out);
        }
    }

    fn finish(mut self) -> (usize, Vec<(u64, u64, crate::SnapshotBytes)>) {
        self.verifying = false;
        self.split();
        if !self.buffer.is_empty() {
            let out = std::mem::take(&mut self.buffer);
            self.emit(out);
        }
        (self.kept, self.fresh)
    }
}

fn section_bytes(section: &Section, write: &mut dyn FnMut(&[u8])) -> Result<(), WireError> {
    match &section.source {
        Some(source) => source
            .write_section(&mut |bytes| {
                write(bytes);
                Ok(())
            })
            .map_err(|error| WireError::Codec(error.to_string())),
        None => {
            write(&section.bytes);
            Ok(())
        }
    }
}

pub fn seal_chunked(
    session_key: u64,
    mut sections: Vec<Section>,
    prior: &Chunks,
) -> Result<Sealed, WireError> {
    nanocode_sync::sort::insertion_by(&mut sections, |a, b| a.kind.cmp(&b.kind));
    assert!(
        sections.windows(2).all(|pair| pair[0].kind < pair[1].kind),
        "a snapshot holds each section kind once"
    );
    assert!(
        (1..=SECTIONS_MAX).contains(&sections.len()),
        "a snapshot holds between one and {SECTIONS_MAX} sections"
    );
    let sizes = chunk_sizes();
    let cleared = !prior.known;
    let generation = if prior.known {
        prior.generation
    } else {
        prior.generation.wrapping_add(1).max(1)
    };
    let mut next = if prior.known { prior.next } else { 0 };
    let mut rows = Vec::new();
    let mut dropped = Vec::new();
    let mut kinds = Vec::new();
    let mut inlines = Vec::with_capacity(sections.len());
    let mut logical = (2 + sections.len() * ENTRY_BYTES + CHECK_BYTES) as u64;
    let mut required_len = logical;
    let pays = chunks_pay(sections.iter().map(Section::len).sum());
    for section in &sections {
        let len = section.len();
        logical += len as u64;
        if section.flags & OPTIONAL == 0 {
            required_len += len as u64;
        }
        let previous = prior.of(section.kind);
        let declared = section.regions.first().is_some_and(|first| {
            first.start <= len
                && len - first.start >= sizes.area
                && section
                    .regions
                    .windows(2)
                    .all(|pair| pair[0].start <= pair[1].start)
                && section.regions.last().is_some_and(|last| last.start <= len)
        });
        let regions = if declared {
            Some(section.regions.clone())
        } else if pays && len > sizes.max {
            Some(vec![Region {
                start: 0,
                cut: None,
            }])
        } else {
            None
        };
        let Some(regions) = regions else {
            let mut inline = Vec::with_capacity(len);
            section_bytes(section, &mut |bytes| inline.extend_from_slice(bytes))?;
            if inline.len() != len {
                return Err(WireError::Length {
                    declared: len as u64,
                    actual: inline.len() as u64,
                });
            }
            dropped.extend(
                previous
                    .iter()
                    .map(|chunk| chunk_key(section.kind, generation, chunk.seq)),
            );
            inlines.push((section.flags, inline));
            continue;
        };
        let front = regions[0].start;
        let ends: Vec<usize> = regions
            .iter()
            .skip(1)
            .map(|region| region.start)
            .chain(std::iter::once(len))
            .collect();
        let held: Vec<Vec<Chunk>> = (0..regions.len())
            .map(|index| {
                previous
                    .iter()
                    .filter(|chunk| chunk.region as usize == index)
                    .copied()
                    .collect()
            })
            .collect();
        dropped.extend(
            previous
                .iter()
                .filter(|chunk| chunk.region as usize >= regions.len())
                .map(|chunk| chunk_key(section.kind, generation, chunk.seq)),
        );
        let mut chunkers: Vec<Chunker<'_>> = regions
            .iter()
            .zip(&ends)
            .zip(&held)
            .map(|((region, &end), held)| {
                let cut = region
                    .cut
                    .filter(|&cut| cut > region.start && cut < end)
                    .map(|cut| cut - region.start);
                Chunker::new(held, sizes, session_key, cut)
            })
            .collect();
        let mut head = Vec::with_capacity(front);
        let mut at = 0;
        section_bytes(section, &mut |mut bytes| {
            if at < front {
                let split = (front - at).min(bytes.len());
                head.extend_from_slice(&bytes[..split]);
                at += split;
                bytes = &bytes[split..];
            }
            while !bytes.is_empty() {
                let index = ends.partition_point(|&end| end <= at).min(ends.len() - 1);
                let take = if index + 1 == ends.len() {
                    bytes.len()
                } else {
                    (ends[index] - at).min(bytes.len())
                };
                chunkers[index].push(&bytes[..take]);
                at += take;
                bytes = &bytes[take..];
            }
        })?;
        if at != len {
            return Err(WireError::Length {
                declared: len as u64,
                actual: at as u64,
            });
        }
        let mut chunks = Vec::new();
        let mut tails = Vec::new();
        for (index, (chunker, held)) in chunkers.into_iter().zip(&held).enumerate() {
            let (kept, fresh) = chunker.finish();
            dropped.extend(
                held[kept..]
                    .iter()
                    .map(|chunk| chunk_key(section.kind, generation, chunk.seq)),
            );
            chunks.extend_from_slice(&held[..kept]);
            let region = u32::try_from(index).map_err(|_| WireError::Truncated)?;
            let mut tail_bytes = 0_usize;
            let tail_from = fresh.len()
                - fresh
                    .iter()
                    .rev()
                    .take_while(|(body_len, _, _)| {
                        tail_bytes += usize::try_from(*body_len).unwrap_or(usize::MAX);
                        tail_bytes < sizes.tail
                    })
                    .count();
            for (at, (body_len, check, body)) in fresh.into_iter().enumerate() {
                let tail = at >= tail_from;
                let chunk = Chunk {
                    seq: if tail { TAIL_SEQ } else { next },
                    region,
                    len: body_len,
                    check,
                };
                if tail {
                    tails.extend_from_slice(body.read().as_ref());
                } else {
                    next = next.checked_add(1).ok_or(WireError::Truncated)?;
                    rows.push((chunk_key(section.kind, generation, chunk.seq), body));
                }
                chunks.push(chunk);
            }
        }
        let mut inline =
            Vec::with_capacity(CHUNK_HEAD + chunks.len() * CHUNK_ENTRY + head.len() + tails.len());
        inline.extend_from_slice(&generation.to_le_bytes());
        inline.extend_from_slice(
            &u32::try_from(chunks.len())
                .map_err(|_| WireError::Truncated)?
                .to_le_bytes(),
        );
        for chunk in &chunks {
            inline.extend_from_slice(&chunk.seq.to_le_bytes());
            inline.extend_from_slice(&chunk.region.to_le_bytes());
            inline.extend_from_slice(&chunk.len.to_le_bytes());
            inline.extend_from_slice(&chunk.check.to_le_bytes());
        }
        inline.extend_from_slice(&head);
        inline.extend_from_slice(&tails);
        inlines.push((section.flags | CHUNKED, inline));
        chunks.retain(|chunk| chunk.seq != TAIL_SEQ);
        kinds.push((section.kind, chunks));
    }
    for (kind, chunks) in prior.kinds.iter().filter(|_| prior.known) {
        if !sections.iter().any(|section| section.kind == *kind) {
            dropped.extend(
                chunks
                    .iter()
                    .map(|chunk| chunk_key(*kind, generation, chunk.seq)),
            );
        }
    }
    let directory = 2 + sections.len() * ENTRY_BYTES;
    let total: usize = inlines.iter().map(|(_, inline)| inline.len()).sum();
    let mut head = Vec::with_capacity(directory + CHECK_BYTES + total);
    head.push(crate::formats::CHUNKED_SNAPSHOT);
    head.push(u8::try_from(sections.len()).expect("a snapshot's section count fits u8"));
    head.resize(directory + CHECK_BYTES, 0);
    for (index, (section, (flags, inline))) in sections.iter().zip(&inlines).enumerate() {
        let entry = &mut head[2 + index * ENTRY_BYTES..2 + (index + 1) * ENTRY_BYTES];
        entry[0] = section.kind;
        entry[1] = *flags;
        entry[2] = section.codec;
        entry[3] = 0;
        entry[4..8].copy_from_slice(&section.dictionary.to_le_bytes());
        entry[8..16].copy_from_slice(&(inline.len() as u64).to_le_bytes());
        entry[16..24].copy_from_slice(&xxh64(inline, session_key).to_le_bytes());
    }
    let check = xxh64(&head[..directory], session_key);
    head[directory..directory + CHECK_BYTES].copy_from_slice(&check.to_le_bytes());
    for (_, inline) in &inlines {
        head.extend_from_slice(inline);
    }
    let sealed = Sealed {
        head,
        rows,
        dropped,
        cleared,
        chunks: Chunks {
            generation,
            next,
            kinds,
            known: true,
        },
        len: logical,
        required_len,
    };
    if crate::sim::sections_verified()
        && crate::formats::snapshot_reads(crate::formats::CHUNKED_SNAPSHOT)
    {
        refuses_broken_chunks(session_key, &sections, &sealed, prior);
    }
    Ok(sealed)
}

struct Place {
    kind: u8,
    generation: u32,
    seq: u32,
    at: usize,
    len: u64,
    check: u64,
    filled: bool,
    paged: Option<usize>,
}

enum Assembling {
    Empty,
    Plain(Vec<u8>),
    Chunked {
        body: Vec<u8>,
        places: Vec<Place>,
        chunks: Chunks,
        pages: Vec<(u8, nanocode_sync::Pages)>,
    },
    Refused,
    Unread,
}

pub struct Assembler {
    session_key: u64,
    state: Assembling,
    paging: bool,
    rows: Option<(std::sync::Arc<nanocode_sync::Rows>, Vec<u8>)>,
}

struct WholePlace {
    kind: u8,
    generation: u32,
    seq: u32,
    at: usize,
    len: u64,
    check: u64,
    filled: bool,
}

enum WholeAssembling {
    Empty,
    Plain(Vec<u8>),
    Chunked {
        body: Vec<u8>,
        places: Vec<WholePlace>,
        chunks: Chunks,
    },
    Refused,
    Unread,
}

/// Non-paging snapshot assembler that builds whole-body snapshots without pulling in
/// `nanocode_sync::Pages`, `nanocode_sync::Rows`, or sorting machinery.
pub struct WholeAssembler {
    session_key: u64,
    state: WholeAssembling,
}

#[derive(Debug)]
pub struct WholeAssembled {
    pub body: Vec<u8>,
    pub chunks: Chunks,
    pub verified: bool,
}

impl WholeAssembler {
    #[must_use]
    pub const fn new(session_key: u64) -> Self {
        Self {
            session_key,
            state: WholeAssembling::Empty,
        }
    }

    pub fn row(&mut self, key: &[u8], body: &[u8]) {
        if key.is_empty() {
            self.head(body);
        } else {
            self.chunk(key, body);
        }
    }

    fn head(&mut self, head: &[u8]) {
        self.state = match head.first() {
            Some(&version) if version == crate::formats::CHUNKED_SNAPSHOT => {
                match open_chunked_whole(self.session_key, head) {
                    Ok((body, places, chunks)) => WholeAssembling::Chunked {
                        body,
                        places,
                        chunks,
                    },
                    Err(WireError::Version(_)) => WholeAssembling::Unread,
                    Err(_) => WholeAssembling::Refused,
                }
            }
            _ => WholeAssembling::Plain(head.to_vec()),
        };
    }

    fn chunk(&mut self, key: &[u8], bytes: &[u8]) {
        let WholeAssembling::Chunked { body, places, .. } = &mut self.state else {
            return;
        };
        let Some((kind, generation, seq)) = parse_chunk_key(key) else {
            return;
        };
        let any_generation = crate::sim::mutated(crate::sim::Mutation::SnapshotChunkGeneration);
        let Some(place) = places.iter_mut().find(|place| {
            place.kind == kind
                && place.seq == seq
                && !place.filled
                && (place.generation == generation || any_generation)
        }) else {
            return;
        };
        let checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotChunkUnchecked);
        if checked
            && (bytes.len() as u64 != place.len || xxh64(bytes, self.session_key) != place.check)
        {
            self.state = WholeAssembling::Refused;
            return;
        }
        let len = usize::try_from(place.len)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        body[place.at..place.at + len].copy_from_slice(&bytes[..len]);
        place.filled = true;
    }

    #[must_use]
    pub fn finish(self) -> Option<WholeAssembled> {
        match self.state {
            WholeAssembling::Empty | WholeAssembling::Refused | WholeAssembling::Unread => None,
            WholeAssembling::Plain(body) => Some(WholeAssembled {
                body,
                chunks: Chunks::default(),
                verified: false,
            }),
            WholeAssembling::Chunked {
                body,
                places,
                chunks,
            } => {
                let missing_ignored =
                    crate::sim::mutated(crate::sim::Mutation::SnapshotChunkMissing);
                if !missing_ignored && !places.iter().all(|place| place.filled) {
                    return None;
                }
                Some(WholeAssembled {
                    body,
                    chunks,
                    verified: true,
                })
            }
        }
    }

    #[must_use]
    pub const fn opened(&self) -> bool {
        !matches!(self.state, WholeAssembling::Empty)
    }

    #[must_use]
    pub const fn refused(&self) -> bool {
        matches!(self.state, WholeAssembling::Refused | WholeAssembling::Unread)
    }

    #[must_use]
    pub const fn unread(&self) -> bool {
        matches!(self.state, WholeAssembling::Unread)
    }
}

#[derive(Debug)]
pub struct Assembled {
    pub body: Vec<u8>,
    pub chunks: Chunks,
    pub verified: bool,
    pub pages: Vec<(u8, std::sync::Arc<nanocode_sync::Pages>)>,
}

impl Assembler {
    #[must_use]
    pub fn new(session_key: u64) -> Self {
        Self {
            session_key,
            state: Assembling::Empty,
            paging: pages_sections(),
            rows: None,
        }
    }

    #[must_use]
    pub const fn whole(session_key: u64) -> Self {
        Self {
            session_key,
            state: Assembling::Empty,
            paging: false,
            rows: None,
        }
    }

    fn head(&mut self, head: &[u8]) {
        self.state = match head.first() {
            Some(&version) if version == crate::formats::CHUNKED_SNAPSHOT => {
                match open_chunked(self.session_key, head, self.paging) {
                    Ok((body, places, chunks, pages)) => Assembling::Chunked {
                        body,
                        places,
                        chunks,
                        pages,
                    },
                    Err(WireError::Version(_)) => Assembling::Unread,
                    Err(_) => Assembling::Refused,
                }
            }
            _ => Assembling::Plain(head.to_vec()),
        };
    }

    fn chunk(&mut self, key: &[u8], bytes: &[u8]) {
        let Assembling::Chunked {
            body,
            places,
            pages,
            ..
        } = &mut self.state
        else {
            return;
        };
        let Some((kind, generation, seq)) = parse_chunk_key(key) else {
            return;
        };
        let any_generation = crate::sim::mutated(crate::sim::Mutation::SnapshotChunkGeneration);
        let Some(place) = places.iter_mut().find(|place| {
            place.kind == kind
                && place.seq == seq
                && !place.filled
                && (place.generation == generation || any_generation)
        }) else {
            return;
        };
        let checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotChunkUnchecked);
        if checked
            && (bytes.len() as u64 != place.len || xxh64(bytes, self.session_key) != place.check)
        {
            self.state = Assembling::Refused;
            return;
        }
        let len = usize::try_from(place.len)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        match (place.paged, &self.rows) {
            (Some(page), Some((rows, prefix))) if len == bytes.len() => {
                pages[page]
                    .1
                    .row(place.at, len, rows, [prefix.as_slice(), key].concat());
            }
            (Some(page), _) => pages[page].1.page(place.at, &bytes[..len]),
            (None, _) => body[place.at..place.at + len].copy_from_slice(&bytes[..len]),
        }
        place.filled = true;
    }

    #[must_use]
    pub fn finish(self) -> Option<Assembled> {
        match self.state {
            Assembling::Empty | Assembling::Refused | Assembling::Unread => None,
            Assembling::Plain(body) => Some(Assembled {
                body,
                chunks: Chunks::default(),
                verified: false,
                pages: Vec::new(),
            }),
            Assembling::Chunked {
                body,
                places,
                chunks,
                pages,
            } => {
                let missing_ignored =
                    crate::sim::mutated(crate::sim::Mutation::SnapshotChunkMissing);
                if !missing_ignored && !places.iter().all(|place| place.filled) {
                    return None;
                }
                let pages = pages
                    .into_iter()
                    .map(|(kind, pages)| {
                        pages
                            .finished()
                            .map(|pages| (kind, std::sync::Arc::new(pages)))
                    })
                    .collect::<Option<Vec<_>>>()?;
                for _ in &pages {
                    crate::sim::paged_section();
                }
                Some(Assembled {
                    body,
                    chunks,
                    verified: true,
                    pages,
                })
            }
        }
    }

    #[must_use]
    pub const fn opened(&self) -> bool {
        !matches!(self.state, Assembling::Empty)
    }

    #[must_use]
    pub const fn refused(&self) -> bool {
        matches!(self.state, Assembling::Refused | Assembling::Unread)
    }

    #[must_use]
    pub const fn unread(&self) -> bool {
        matches!(self.state, Assembling::Unread)
    }
}

impl SnapshotSink for Assembler {
    fn row(&mut self, key: &[u8], body: &[u8]) -> Result<(), StoreError> {
        if key.is_empty() {
            self.head(body);
        } else {
            self.chunk(key, body);
        }
        Ok(())
    }

    fn rows(&mut self, rows: &std::sync::Arc<nanocode_sync::Rows>, prefix: &[u8]) {
        if self.paging && !crate::sim::mutated(crate::sim::Mutation::RowsCopied) {
            self.rows = Some((std::sync::Arc::clone(rows), prefix.to_vec()));
        }
    }

    fn lazy_rows(
        &mut self,
        rows: &std::sync::Arc<nanocode_sync::Rows>,
        prefix: &[u8],
    ) -> Option<Vec<Vec<u8>>> {
        if !self.paging
            || crate::sim::mutated(crate::sim::Mutation::RowsCopied)
            || crate::sim::mutated(crate::sim::Mutation::SnapshotChunkUnchecked)
            || crate::sim::mutated(crate::sim::Mutation::SnapshotChunkGeneration)
            || crate::sim::mutated(crate::sim::Mutation::SnapshotChunkMissing)
            || crate::sim::sections_verified()
        {
            return None;
        }
        let (places, pages) = match &mut self.state {
            Assembling::Plain(_) | Assembling::Refused | Assembling::Unread => {
                return Some(Vec::new());
            }
            Assembling::Chunked { places, pages, .. } => (places, pages),
            Assembling::Empty => return None,
        };
        let mut missing = Vec::new();
        for place in places.iter_mut() {
            if place.filled {
                continue;
            }
            let suffix = chunk_key(place.kind, place.generation, place.seq);
            let full_key = [prefix, suffix.as_slice()].concat();
            if let Some(page) = place.paged {
                let len = usize::try_from(place.len).ok()?;
                pages[page].1.row_checked(
                    place.at,
                    len,
                    rows,
                    full_key,
                    Some((self.session_key, place.check, xxh64)),
                );
                place.filled = true;
            } else {
                missing.push(full_key);
            }
        }
        Some(missing)
    }
}

#[must_use]
pub fn pages_sections() -> bool {
    nanocode_sync::external_store().is_some()
        && !crate::sim::mutated(crate::sim::Mutation::SectionsUnpaged)
}

type Opened = (Vec<u8>, Vec<Place>, Chunks, Vec<(u8, nanocode_sync::Pages)>);
type OpenedWhole = (Vec<u8>, Vec<WholePlace>, Chunks);

struct ParsedPart<'a> {
    kind: u8,
    flags: u8,
    codec: u8,
    dictionary: [u8; 4],
    front: &'a [u8],
    chunks: Vec<Chunk>,
    logical: usize,
    tail_area: &'a [u8],
}

struct ParsedHead<'a> {
    count: usize,
    directory: usize,
    generation: u32,
    next: u32,
    kinds: Vec<(u8, Vec<Chunk>)>,
    parts: Vec<ParsedPart<'a>>,
}

fn parse_chunked_head(session_key: u64, head: &[u8]) -> Result<ParsedHead<'_>, WireError> {
    if !crate::formats::snapshot_reads(crate::formats::CHUNKED_SNAPSHOT) {
        return Err(WireError::Version(crate::formats::CHUNKED_SNAPSHOT));
    }
    let [count] = word::<1>(head, 1)?;
    let count = usize::from(count);
    if count == 0 || count > SECTIONS_MAX {
        return Err(WireError::Tag {
            what: "snapshot section count",
            byte: u8::try_from(count).unwrap_or(u8::MAX),
        });
    }
    let directory = 2 + count * ENTRY_BYTES;
    let stored = u64::from_le_bytes(word::<CHECK_BYTES>(head, directory)?);
    let computed = xxh64(&head[..directory], session_key);
    if stored != computed {
        return Err(WireError::Checksum { stored, computed });
    }
    let mut at = directory + CHECK_BYTES;
    let mut entries = Vec::with_capacity(count);
    for index in 0..count {
        let base = 2 + index * ENTRY_BYTES;
        let [kind, flags, codec, reserved] = word::<4>(head, base)?;
        let dictionary = word::<4>(head, base + 4)?;
        let len = usize::try_from(u64::from_le_bytes(word::<8>(head, base + 8)?))
            .map_err(|_| WireError::Truncated)?;
        let check = u64::from_le_bytes(word::<8>(head, base + 16)?);
        if flags & !(OPTIONAL | CHUNKED) != 0 || reserved != 0 {
            return Err(WireError::Flags(flags | reserved));
        }
        let end = at.checked_add(len).ok_or(WireError::Truncated)?;
        let inline = head.get(at..end).ok_or(WireError::Truncated)?;
        let computed = xxh64(inline, session_key);
        if computed != check {
            return Err(WireError::Checksum {
                stored: check,
                computed,
            });
        }
        entries.push((kind, flags, codec, dictionary, inline));
        at = end;
    }
    if at != head.len() {
        return Err(WireError::Trailing(head.len() - at));
    }
    let mut parts = Vec::with_capacity(count);
    let mut generation_seen = None;
    let mut kinds = Vec::new();
    let mut next = 0_u32;
    for (kind, flags, codec, dictionary, inline) in entries {
        if flags & CHUNKED == 0 {
            parts.push(ParsedPart {
                kind,
                flags,
                codec,
                dictionary,
                front: inline,
                chunks: Vec::new(),
                logical: inline.len(),
                tail_area: &[],
            });
            continue;
        }
        let generation = u32::from_le_bytes(word::<4>(inline, 0)?);
        let chunks_count = u32::from_le_bytes(word::<4>(inline, 4)?) as usize;
        if generation_seen.is_some_and(|seen| seen != generation) {
            return Err(WireError::Tag {
                what: "snapshot chunk generation",
                byte: kind,
            });
        }
        generation_seen = Some(generation);
        let table_end = chunks_count
            .checked_mul(CHUNK_ENTRY)
            .and_then(|table| table.checked_add(CHUNK_HEAD))
            .ok_or(WireError::Truncated)?;
        let area = inline.get(table_end..).ok_or(WireError::Truncated)?;
        let mut chunks = Vec::with_capacity(chunks_count);
        let mut seen_seqs = std::collections::HashSet::with_capacity(chunks_count);
        let mut logical = 0_usize;
        let mut tails = 0_usize;
        for index in 0..chunks_count {
            let base = CHUNK_HEAD + index * CHUNK_ENTRY;
            let seq = u32::from_le_bytes(word::<4>(inline, base)?);
            let region = u32::from_le_bytes(word::<4>(inline, base + 4)?);
            let len = u64::from_le_bytes(word::<8>(inline, base + 8)?);
            let check = u64::from_le_bytes(word::<8>(inline, base + 16)?);
            if seq != TAIL_SEQ && !seen_seqs.insert(seq) {
                return Err(WireError::Tag {
                    what: "snapshot chunk listed twice",
                    byte: kind,
                });
            }
            let bytes = usize::try_from(len).map_err(|_| WireError::Truncated)?;
            logical = logical.checked_add(bytes).ok_or(WireError::Truncated)?;
            if seq == TAIL_SEQ {
                tails = tails.checked_add(bytes).ok_or(WireError::Truncated)?;
            } else {
                next = next.max(seq.saturating_add(1));
            }
            chunks.push(Chunk {
                seq,
                region,
                len,
                check,
            });
        }
        let tails = match crate::sim::mutated(crate::sim::Mutation::SnapshotTailsUnplaced) {
            true => 0,
            false => tails,
        };
        let front_len = area.len().checked_sub(tails).ok_or(WireError::Truncated)?;
        let (front, tail_area) = area.split_at(front_len);
        logical = logical.checked_add(front_len).ok_or(WireError::Truncated)?;
        kinds.push((
            kind,
            chunks
                .iter()
                .filter(|chunk| chunk.seq != TAIL_SEQ)
                .copied()
                .collect(),
        ));
        parts.push(ParsedPart {
            kind,
            flags,
            codec,
            dictionary,
            front,
            chunks,
            logical,
            tail_area,
        });
    }
    Ok(ParsedHead {
        count,
        directory,
        generation: generation_seen.unwrap_or(0),
        next,
        kinds,
        parts,
    })
}

fn open_chunked_whole(session_key: u64, head: &[u8]) -> Result<OpenedWhole, WireError> {
    let ParsedHead {
        count,
        directory,
        generation,
        next,
        kinds,
        parts,
    } = parse_chunked_head(session_key, head)?;
    let total = parts
        .iter()
        .try_fold(directory + CHECK_BYTES, |sum, part| {
            sum.checked_add(part.logical)
        })
        .ok_or(WireError::Truncated)?;
    let mut body = Vec::with_capacity(total);
    body.push(crate::formats::SECTIONED_SNAPSHOT);
    body.push(u8::try_from(count).expect("a snapshot's section count fits u8"));
    body.resize(directory + CHECK_BYTES, 0);
    let mut places = Vec::new();
    for (
        index,
        ParsedPart {
            kind,
            flags,
            codec,
            dictionary,
            front,
            chunks,
            logical,
            mut tail_area,
        },
    ) in parts.into_iter().enumerate()
    {
        let entry = &mut body[2 + index * ENTRY_BYTES..2 + (index + 1) * ENTRY_BYTES];
        entry[0] = kind;
        entry[1] = flags & OPTIONAL;
        entry[2] = codec;
        entry[3] = 0;
        entry[4..8].copy_from_slice(&dictionary);
        entry[8..16].copy_from_slice(&(logical as u64).to_le_bytes());
        body.extend_from_slice(front);
        for chunk in chunks {
            if chunk.seq == TAIL_SEQ {
                let len = usize::try_from(chunk.len).map_err(|_| WireError::Truncated)?;
                let (tail, rest) = tail_area
                    .split_at_checked(len)
                    .ok_or(WireError::Truncated)?;
                if xxh64(tail, session_key) != chunk.check {
                    return Err(WireError::Checksum {
                        stored: chunk.check,
                        computed: xxh64(tail, session_key),
                    });
                }
                body.extend_from_slice(tail);
                tail_area = rest;
                continue;
            }
            let len = usize::try_from(chunk.len).map_err(|_| WireError::Truncated)?;
            places.push(WholePlace {
                kind,
                generation,
                seq: chunk.seq,
                at: body.len(),
                len: chunk.len,
                check: chunk.check,
                filled: false,
            });
            body.resize(body.len() + len, 0);
        }
        if !tail_area.is_empty() {
            return Err(WireError::Trailing(tail_area.len()));
        }
    }
    Ok((
        body,
        places,
        Chunks {
            generation,
            next,
            kinds,
            known: true,
        },
    ))
}

fn open_chunked(session_key: u64, head: &[u8], paging: bool) -> Result<Opened, WireError> {
    let ParsedHead {
        count,
        directory,
        generation,
        next,
        kinds,
        parts,
    } = parse_chunked_head(session_key, head)?;
    let pageable = |kind: u8, flags: u8, codec: u8| {
        paging
            && codec == RAW
            && matches!(kind, FOLD_COLD | WIRE_BODY | GATELOG_COLD)
            && flags & CHUNKED != 0
    };
    let total = parts
        .iter()
        .filter(|part| !pageable(part.kind, part.flags, part.codec))
        .try_fold(directory + CHECK_BYTES, |sum, part| {
            sum.checked_add(part.logical)
        })
        .ok_or(WireError::Truncated)?;
    let mut body = Vec::with_capacity(total);
    body.push(crate::formats::SECTIONED_SNAPSHOT);
    body.push(u8::try_from(count).expect("a snapshot's section count fits u8"));
    body.resize(directory + CHECK_BYTES, 0);
    let mut places = Vec::new();
    let mut pages = Vec::new();
    for (
        index,
        ParsedPart {
            kind,
            flags,
            codec,
            dictionary,
            front,
            chunks,
            logical,
            mut tail_area,
        },
    ) in parts.into_iter().enumerate()
    {
        let paged = pageable(kind, flags, codec).then(|| {
            pages.push((kind, nanocode_sync::Pages::new(logical)));
            pages.len() - 1
        });
        let entry = &mut body[2 + index * ENTRY_BYTES..2 + (index + 1) * ENTRY_BYTES];
        entry[0] = kind;
        entry[1] = flags & OPTIONAL;
        entry[2] = codec;
        entry[3] = 0;
        entry[4..8].copy_from_slice(&dictionary);
        let kept = if paged.is_some() { 0 } else { logical };
        entry[8..16].copy_from_slice(&(kept as u64).to_le_bytes());
        let mut at = 0_usize;
        match paged {
            Some(page) => pages[page].1.hold(0, front),
            None => body.extend_from_slice(front),
        }
        at += front.len();
        for chunk in chunks {
            if chunk.seq == TAIL_SEQ {
                let len = usize::try_from(chunk.len).map_err(|_| WireError::Truncated)?;
                let (tail, rest) = tail_area
                    .split_at_checked(len)
                    .ok_or(WireError::Truncated)?;
                if xxh64(tail, session_key) != chunk.check {
                    return Err(WireError::Checksum {
                        stored: chunk.check,
                        computed: xxh64(tail, session_key),
                    });
                }
                match paged {
                    Some(page) => pages[page].1.hold(at, tail),
                    None => body.extend_from_slice(tail),
                }
                at += len;
                tail_area = rest;
                continue;
            }
            let len = usize::try_from(chunk.len).map_err(|_| WireError::Truncated)?;
            places.push(Place {
                kind,
                generation,
                seq: chunk.seq,
                at: if paged.is_some() { at } else { body.len() },
                len: chunk.len,
                check: chunk.check,
                filled: false,
                paged,
            });
            if paged.is_none() {
                body.resize(body.len() + len, 0);
            }
            at += len;
        }
        if !tail_area.is_empty() {
            return Err(WireError::Trailing(tail_area.len()));
        }
    }
    Ok((
        body,
        places,
        Chunks {
            generation,
            next,
            kinds,
            known: true,
        },
        pages,
    ))
}

fn assembled_from(session_key: u64, head: &[u8], rows: &[(Vec<u8>, Vec<u8>)]) -> Option<Vec<u8>> {
    let mut assembler = Assembler::whole(session_key);
    assembler.row(&[], head).ok()?;
    for (key, body) in rows {
        assembler.row(key, body).ok()?;
    }
    assembler.finish().map(|assembled| assembled.body)
}

fn pages_read_back(session_key: u64, head: &[u8], rows: &[(Vec<u8>, Vec<u8>)], expected: &[u8]) {
    if !pages_sections() {
        return;
    }
    let mut assembler = Assembler::new(session_key);
    assembler.row(&[], head).expect("a sealed head opens");
    for (key, body) in rows {
        assembler.row(key, body).expect("a sealed chunk reads");
    }
    let assembled = assembler.finish().expect("a paged snapshot assembles");
    let opened = Sections::open(session_key, expected, false).expect("the sealed sections open");
    for (kind, pages) in &assembled.pages {
        let section = opened
            .raw(*kind)
            .expect("a paged section is listed")
            .expect("a paged section is present");
        assert_eq!(
            pages.read(0..pages.len()).as_deref(),
            Some(section),
            "a paged snapshot section reads back as the section it sealed"
        );
    }
}

fn refuses_broken_chunks(session_key: u64, sections: &[Section], sealed: &Sealed, prior: &Chunks) {
    let mut held = Vec::new();
    for section in sections {
        let mut bytes = Vec::new();
        section_bytes(section, &mut |part| bytes.extend_from_slice(part))
            .expect("a verified snapshot's sections write twice");
        held.push((section.kind, bytes));
    }
    let expected = {
        let mut plain = seal_sections(
            session_key,
            held.iter()
                .zip(sections)
                .map(|((kind, bytes), section)| Section {
                    kind: *kind,
                    flags: section.flags,
                    codec: section.codec,
                    dictionary: section.dictionary,
                    bytes: bytes.clone(),
                    source: None,
                    regions: Vec::new(),
                })
                .collect(),
        )
        .expect("a verified snapshot seals plainly too");
        let directory = 2 + sections.len() * ENTRY_BYTES;
        for index in 0..sections.len() {
            plain[2 + index * ENTRY_BYTES + 16..2 + (index + 1) * ENTRY_BYTES].fill(0);
        }
        plain[directory..directory + CHECK_BYTES].fill(0);
        plain
    };
    let (_, places, _, _) =
        open_chunked(session_key, &sealed.head, false).expect("a sealed chunked snapshot opens");
    let rows: Vec<(Vec<u8>, Vec<u8>)> = places
        .iter()
        .map(|place| {
            let len = usize::try_from(place.len).expect("a chunk fits usize");
            (
                chunk_key(place.kind, place.generation, place.seq),
                expected[place.at..place.at + len].to_vec(),
            )
        })
        .collect();
    let new_keys: Vec<&Vec<u8>> = sealed.rows.iter().map(|(key, _)| key).collect();
    for (key, body) in &rows {
        if new_keys.contains(&key) {
            let written = &sealed
                .rows
                .iter()
                .find(|(new, _)| new == key)
                .expect("listed")
                .1;
            assert_eq!(
                written.read().as_ref(),
                body.as_slice(),
                "a written snapshot chunk holds its section's bytes"
            );
        }
    }
    assert!(
        prior.known || rows.len() == sealed.rows.len(),
        "a snapshot that clears its chunks writes every chunk again"
    );
    assert_eq!(
        assembled_from(session_key, &sealed.head, &rows).as_deref(),
        Some(expected.as_slice()),
        "a chunked snapshot reads back as the sections it sealed"
    );
    pages_read_back(session_key, &sealed.head, &rows, &expected);
    let Some(last) = rows.len().checked_sub(1) else {
        return;
    };
    let mut flipped = rows.clone();
    let body = &mut flipped[last].1;
    let at = body.len() / 2;
    body[at] ^= 1;
    assert!(
        assembled_from(session_key, &sealed.head, &flipped).is_none(),
        "gates_snapshot_chunk_unchecked: a chunked snapshot whose chunk fails its check restores"
    );
    let mut regenerated = rows.clone();
    let (kind, generation, seq) = parse_chunk_key(&regenerated[last].0).expect("a chunk key");
    regenerated[last].0 = chunk_key(kind, generation.wrapping_add(1), seq);
    assert!(
        assembled_from(session_key, &sealed.head, &regenerated).as_deref()
            != Some(expected.as_slice()),
        "gates_snapshot_chunk_generation: a chunked snapshot restores from a chunk row of another generation"
    );
    let mut missing = rows;
    missing.remove(last);
    assert!(
        assembled_from(session_key, &sealed.head, &missing).is_none(),
        "gates_snapshot_chunk_missing: a chunked snapshot missing a chunk row restores"
    );
}

#[cfg(test)]
mod whole_assembler_tests {
    use super::*;

    #[test]
    fn whole_assembler_matches_assembler_and_rejects_broken_chunks() {
        let session_key = 0x1234_5678_9abc_def0;
        let payload = vec![0x5a_u8; 256 * 1024 + 123];
        let mut section = Section::raw(WIRE_BODY, payload);
        section.regions = vec![Region { start: 0, cut: None }];
        let sections = vec![section];
        let sealed = seal_chunked(session_key, sections, &Chunks::default())
            .expect("chunked snapshot seals");
        let rows: Vec<(Vec<u8>, Vec<u8>)> = sealed
            .rows
            .iter()
            .map(|(k, v)| (k.clone(), v.read().into_owned()))
            .collect();

        let expected = assembled_from(session_key, &sealed.head, &rows)
            .expect("Assembler::whole succeeds");

        let mut whole = WholeAssembler::new(session_key);
        whole.row(&[], &sealed.head);
        for (k, v) in &rows {
            whole.row(k, v);
        }
        let got = whole.finish().expect("WholeAssembler succeeds");
        assert!(got.verified);
        assert_eq!(got.body, expected);

        // Corrupt chunk is rejected cleanly.
        let mut flipped = rows.clone();
        flipped[0].1[0] ^= 1;
        let mut bad = WholeAssembler::new(session_key);
        bad.row(&[], &sealed.head);
        for (k, v) in &flipped {
            bad.row(k, v);
        }
        assert!(bad.refused());
        assert!(bad.finish().is_none());

        // Missing chunk is rejected cleanly.
        let mut missing = WholeAssembler::new(session_key);
        missing.row(&[], &sealed.head);
        for (k, v) in rows.iter().skip(1) {
            missing.row(k, v);
        }
        assert!(missing.finish().is_none());

        // Plain snapshot passes through.
        let mut plain = WholeAssembler::new(session_key);
        plain.row(&[], b"plain-body");
        let plain_out = plain.finish().expect("plain snapshot succeeds");
        assert!(!plain_out.verified);
        assert_eq!(plain_out.body, b"plain-body");
    }
}
