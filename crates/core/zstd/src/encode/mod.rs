mod bits;
mod fse;
mod huffman;
mod literals;
mod matcher;
mod sequences;

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::{
    block::{BLOCK_HEADER_SIZE, BLOCK_SIZE_MAX, BlockType},
    error::{Error, Result},
    frame::ZSTD_MAGIC_NUMBER,
};
use huffman::Huffman;
use matcher::{Emitter, MATCH_MIN, Matcher, Strategy};
use sequences::SequenceCoder;

const LEVEL_DEFAULT: i32 = 3;
const WINDOW_LOG_MIN: u32 = 10;
const HASH_LOG_MIN: u32 = 6;
const SIZE_CLASSES: [usize; 3] = [256 * 1024, 128 * 1024, 16 * 1024];
const SINGLE_BYTE_CONTENT_SIZE_BELOW: u64 = 256;
const TWO_BYTE_CONTENT_SIZE_OFFSET: u64 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Parameters {
    window_log: u32,
    chain_log: u32,
    hash_log: u32,
    match_min: u32,
    strategy: Strategy,
}

const fn parameters(
    window_log: u32,
    chain_log: u32,
    hash_log: u32,
    match_min: u32,
    strategy: Strategy,
) -> Parameters {
    Parameters {
        window_log,
        chain_log,
        hash_log,
        match_min,
        strategy,
    }
}

const LEVELS: [[Parameters; 4]; 4] = [
    [
        parameters(19, 13, 14, 7, Strategy::Fast),
        parameters(20, 15, 16, 6, Strategy::Fast),
        parameters(21, 16, 17, 5, Strategy::DoubleFast),
        parameters(21, 16, 16, 4, Strategy::Lazy),
    ],
    [
        parameters(18, 13, 14, 6, Strategy::Fast),
        parameters(18, 14, 14, 5, Strategy::DoubleFast),
        parameters(18, 16, 16, 4, Strategy::DoubleFast),
        parameters(18, 14, 14, 4, Strategy::Lazy),
    ],
    [
        parameters(17, 12, 13, 6, Strategy::Fast),
        parameters(17, 13, 15, 5, Strategy::Fast),
        parameters(17, 15, 16, 5, Strategy::DoubleFast),
        parameters(17, 14, 14, 4, Strategy::Lazy),
    ],
    [
        parameters(14, 14, 15, 5, Strategy::Fast),
        parameters(14, 14, 15, 4, Strategy::Fast),
        parameters(14, 14, 15, 4, Strategy::DoubleFast),
        parameters(15, 15, 15, 4, Strategy::Lazy),
    ],
];

pub const LEVELS_SUPPORTED: std::ops::RangeInclusive<i32> = 1..=4;

fn choose(level: i32, content: usize, dictionary: usize) -> Result<Parameters> {
    let level = if level == 0 { LEVEL_DEFAULT } else { level };
    if !LEVELS_SUPPORTED.contains(&level) {
        return Err(Error::InvalidParameter(
            "the encoder implements compression levels 1 to 4 and 0 for the default",
        ));
    }
    let total = content + dictionary;
    let class = SIZE_CLASSES.iter().filter(|&&size| total <= size).count();
    let mut chosen = LEVELS[class][(level - 1) as usize];
    let total_log = if total < 1 << HASH_LOG_MIN {
        HASH_LOG_MIN
    } else {
        fse::highbit((total - 1) as u32) + 1
    };
    chosen.window_log = chosen.window_log.min(total_log).max(WINDOW_LOG_MIN);
    chosen.hash_log = chosen.hash_log.min(total_log + 1);
    chosen.chain_log = chosen.chain_log.min(total_log);
    Ok(chosen)
}

fn capped(mut chosen: Parameters, window_log: u32) -> Parameters {
    chosen.window_log = chosen.window_log.min(window_log).max(WINDOW_LOG_MIN);
    chosen
}

fn tabled(mut chosen: Parameters, table_log: u32) -> Parameters {
    chosen.hash_log = chosen.hash_log.min(table_log).max(HASH_LOG_MIN);
    chosen.chain_log = chosen.chain_log.min(table_log - 1).max(HASH_LOG_MIN);
    chosen
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimedKey {
    strategy: Strategy,
    hash_log: u32,
    chain_log: u32,
    match_min: u32,
}

struct PrimedTables {
    long: Vec<(u16, u16)>,
    short: Vec<(u16, u16)>,
    primed_end: usize,
}

const PRIMED_SLOTS: usize = 16;

struct PrimedEntry {
    key: PrimedKey,
    tables: Arc<PrimedTables>,
}

pub struct PreparedDictionary {
    bytes: &'static [u8],
    hits: AtomicUsize,
    slots: [OnceLock<PrimedEntry>; PRIMED_SLOTS],
}

impl PreparedDictionary {
    #[must_use]
    pub fn new(bytes: &'static [u8]) -> Self {
        Self {
            bytes,
            hits: AtomicUsize::new(0),
            slots: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    fn build_tables(&self, key: PrimedKey) -> Arc<PrimedTables> {
        let mut matcher = Matcher::new(key.strategy, key.hash_log, key.chain_log, key.match_min, 0);
        matcher.prepare(
            key.strategy,
            key.hash_log,
            key.chain_log,
            key.match_min,
            0,
            self.bytes.len(),
        );
        let primed_end = self.bytes.len().saturating_sub(8);
        matcher.prime_range(self.bytes, 0, primed_end);
        let (long, short) = matcher.collect_sparse();
        Arc::new(PrimedTables {
            long,
            short,
            primed_end,
        })
    }

    fn tables(&self, key: PrimedKey) -> Arc<PrimedTables> {
        for slot in &self.slots {
            if let Some(entry) = slot.get() {
                if entry.key == key {
                    return Arc::clone(&entry.tables);
                }
            }
        }
        let tables = self.build_tables(key);
        for slot in &self.slots {
            if slot.get().is_some() {
                continue;
            }
            let entry = PrimedEntry {
                key,
                tables: Arc::clone(&tables),
            };
            if slot.set(entry).is_ok() {
                return tables;
            }
            if let Some(stored) = slot.get() {
                if stored.key == key {
                    return Arc::clone(&stored.tables);
                }
            }
        }
        tables
    }

    pub fn compress(&self, content: &[u8], level: i32) -> Result<Vec<u8>> {
        let dictionary = self.bytes;
        if dictionary.is_empty() {
            return compress(content, level);
        }
        let chosen = tabled(
            choose(level, content.len(), dictionary.len())?,
            TABLE_LOG_MAX,
        );
        let window = 1_usize << chosen.window_log;
        let single_segment = content.len() <= window;
        let mut out = Vec::with_capacity(
            content.len().min(BLOCK_SIZE_MAX) + BLOCK_HEADER_SIZE + FRAME_HEADER_MAX,
        );
        write_frame_header(
            &mut out,
            content.len() as u64,
            chosen.window_log,
            single_segment,
        );
        let total_len = dictionary.len() + content.len();
        let distance_max = if single_segment { total_len } else { window };
        let key = PrimedKey {
            strategy: chosen.strategy,
            hash_log: chosen.hash_log,
            chain_log: chosen.chain_log,
            match_min: chosen.match_min,
        };
        let dict_ptr = dictionary.as_ptr() as usize;
        let dict_len = dictionary.len();
        let can_sparse = content.len() >= 8
            && dict_len <= usize::from(u16::MAX)
            && chosen.hash_log <= 16
            && chosen.chain_log <= 16
            && self.hits.fetch_add(1, Ordering::Relaxed) >= 1;
        SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let tables = if can_sparse {
                let found = match &scratch.last_primed {
                    Some((ptr, len, cached_key, tables))
                        if *ptr == dict_ptr && *len == dict_len && *cached_key == key =>
                    {
                        Arc::clone(tables)
                    }
                    _ => {
                        let tables = self.tables(key);
                        scratch.last_primed = Some((dict_ptr, dict_len, key, Arc::clone(&tables)));
                        tables
                    }
                };
                Some(found)
            } else {
                None
            };
            if scratch.cached_dict != Some((dict_ptr, dict_len)) {
                scratch.data.clear();
                scratch.data.reserve(total_len);
                scratch.data.extend_from_slice(dictionary);
                scratch.cached_dict = Some((dict_ptr, dict_len));
            } else {
                scratch.data.truncate(dict_len);
            }
            scratch.data.extend_from_slice(content);
            let EncodeScratch { data, encoder, .. } = &mut *scratch;
            let encoder = get_encoder(
                encoder,
                chosen,
                distance_max,
                content.len().min(BLOCK_SIZE_MAX),
            );
            encoder.matcher.prepare(
                chosen.strategy,
                chosen.hash_log,
                chosen.chain_log,
                chosen.match_min,
                distance_max,
                data.len(),
            );
            if let Some(tables) = &tables {
                encoder.matcher.apply_sparse(&tables.long, &tables.short);
                encoder
                    .matcher
                    .prime_range(data, tables.primed_end, dict_len);
            } else {
                encoder.matcher.prime(data, dict_len);
            }
            let frame_start = out.len();
            encoder.blocks(&mut out, data, dict_len);
            let blocks = content.len().div_ceil(BLOCK_SIZE_MAX).max(1);
            assert!(
                out.len() - frame_start <= content.len() + blocks * BLOCK_HEADER_SIZE,
                "a frame is never larger than its raw blocks"
            );
            if chosen.hash_log > 13
                || chosen.strategy == Strategy::DoubleFast
                || content.len() > 8 * 1024
            {
                scratch.encoder = None;
            }
            if scratch.data.capacity() > 16 * 1024 {
                scratch.data = Vec::new();
                scratch.cached_dict = None;
            }
        });
        Ok(out)
    }
}

#[derive(Default)]
struct EncodeScratch {
    data: Vec<u8>,
    cached_dict: Option<(usize, usize)>,
    last_primed: Option<(usize, usize, PrimedKey, Arc<PrimedTables>)>,
    encoder: Option<Encoder>,
}

fn get_encoder(
    slot: &mut Option<Encoder>,
    chosen: Parameters,
    distance_max: usize,
    block_max: usize,
) -> &mut Encoder {
    let encoder = slot.get_or_insert_with(|| Encoder::new(chosen, distance_max, block_max));
    encoder.emitter.reset();
    encoder.sequences.reset();
    encoder.huffman.reset();
    encoder
}

thread_local! {
    static SCRATCH: RefCell<EncodeScratch> = RefCell::new(EncodeScratch::default());
}

pub fn compress(content: &[u8], level: i32) -> Result<Vec<u8>> {
    compress_with_dictionary(content, &[], level)
}

pub fn compress_with_dictionary(content: &[u8], dictionary: &[u8], level: i32) -> Result<Vec<u8>> {
    if dictionary.is_empty() {
        return compress_joined(content, content.len(), 0, level, TABLE_LOG_MAX);
    }
    let chosen = tabled(
        choose(level, content.len(), dictionary.len())?,
        TABLE_LOG_MAX,
    );
    let window = 1_usize << chosen.window_log;
    let single_segment = content.len() <= window;
    let mut out = Vec::with_capacity(
        content.len().min(BLOCK_SIZE_MAX) + BLOCK_HEADER_SIZE + FRAME_HEADER_MAX,
    );
    write_frame_header(
        &mut out,
        content.len() as u64,
        chosen.window_log,
        single_segment,
    );
    let total_len = dictionary.len() + content.len();
    let distance_max = if single_segment { total_len } else { window };
    SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.cached_dict = None;
        scratch.data.clear();
        scratch.data.reserve(total_len);
        scratch.data.extend_from_slice(dictionary);
        scratch.data.extend_from_slice(content);
        let EncodeScratch { data, encoder, .. } = &mut *scratch;
        let encoder = get_encoder(
            encoder,
            chosen,
            distance_max,
            content.len().min(BLOCK_SIZE_MAX),
        );
        encoder.matcher.prepare(
            chosen.strategy,
            chosen.hash_log,
            chosen.chain_log,
            chosen.match_min,
            distance_max,
            data.len(),
        );
        encoder.matcher.prime(data, dictionary.len());
        let frame_start = out.len();
        encoder.blocks(&mut out, data, dictionary.len());
        let blocks = content.len().div_ceil(BLOCK_SIZE_MAX).max(1);
        assert!(
            out.len() - frame_start <= content.len() + blocks * BLOCK_HEADER_SIZE,
            "a frame is never larger than its raw blocks"
        );
        if chosen.hash_log > 13
            || matches!(chosen.strategy, Strategy::DoubleFast | Strategy::Lazy)
            || content.len() > 8 * 1024
        {
            scratch.encoder = None;
        }
        if scratch.data.capacity() > 16 * 1024 {
            scratch.data = Vec::new();
        }
    });
    Ok(out)
}

fn compress_joined(
    data: &[u8],
    content: usize,
    dictionary: usize,
    level: i32,
    table_log: u32,
) -> Result<Vec<u8>> {
    assert_eq!(
        data.len(),
        content + dictionary,
        "a frame's data is its dictionary and content"
    );
    let chosen = tabled(choose(level, content, dictionary)?, table_log);
    let window = 1_usize << chosen.window_log;
    let single_segment = content <= window;
    let mut out =
        Vec::with_capacity(content.min(BLOCK_SIZE_MAX) + BLOCK_HEADER_SIZE + FRAME_HEADER_MAX);
    write_frame_header(&mut out, content as u64, chosen.window_log, single_segment);
    let distance_max = if single_segment { data.len() } else { window };
    SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let encoder = get_encoder(
            &mut scratch.encoder,
            chosen,
            distance_max,
            content.min(BLOCK_SIZE_MAX),
        );
        encoder.matcher.prepare_exact_zero(
            chosen.strategy,
            chosen.hash_log,
            chosen.chain_log,
            chosen.match_min,
            distance_max,
        );
        encoder.matcher.prime(data, dictionary);
        let frame_start = out.len();
        encoder.blocks(&mut out, data, dictionary);
        let blocks = content.div_ceil(BLOCK_SIZE_MAX).max(1);
        assert!(
            out.len() - frame_start <= content + blocks * BLOCK_HEADER_SIZE,
            "a frame is never larger than its raw blocks"
        );
        if chosen.hash_log > 13
            || matches!(chosen.strategy, Strategy::DoubleFast | Strategy::Lazy)
            || content > 8 * 1024
        {
            scratch.encoder = None;
        }
    });
    Ok(out)
}

const FRAME_HEADER_MAX: usize = 4 + 1 + 1 + 8;

const STREAMED_SIZE_AT: usize = 4 + 1 + 1;

const DRAIN_BYTES: usize = 1 << 18;

const TABLE_LOG_MAX: u32 = 32;

pub struct StreamingEncoder {
    level: i32,
    window_log: u32,
    table_log: u32,
    dictionary: usize,
    data: Vec<u8>,
    held: usize,
    streamed: Option<Streamed>,
}

struct Streamed {
    encoder: Encoder,
    out: Vec<u8>,
    window: usize,
    position: usize,
    drained: u64,
}

impl StreamingEncoder {
    pub fn new(dictionary: &[u8], level: i32) -> Result<Self> {
        Self::windowed(dictionary, level, u32::MAX)
    }

    pub fn windowed(dictionary: &[u8], level: i32, window_log: u32) -> Result<Self> {
        let chosen = capped(choose(level, 1 << 30, dictionary.len())?, window_log);
        let window = 1_usize << chosen.window_log;
        let held = dictionary.len() + window + 1 + DRAIN_BYTES;
        let mut data = Vec::with_capacity(dictionary.len() + BLOCK_SIZE_MAX);
        data.extend_from_slice(dictionary);
        Ok(Self {
            level,
            window_log,
            table_log: TABLE_LOG_MAX,
            dictionary: dictionary.len(),
            data,
            held: held + 2 * BLOCK_SIZE_MAX,
            streamed: None,
        })
    }

    pub fn tables(mut self, table_log: u32) -> Self {
        assert!(
            table_log > HASH_LOG_MIN,
            "a frame's match tables hold more than {HASH_LOG_MIN} bits of hash"
        );
        self.table_log = table_log;
        self
    }

    pub const fn content_len(&self) -> u64 {
        match &self.streamed {
            Some(streamed) => streamed.drained + (self.data.len() - self.dictionary) as u64,
            None => (self.data.len() - self.dictionary) as u64,
        }
    }

    pub fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let (now, rest) = bytes.split_at(bytes.len().min(BLOCK_SIZE_MAX));
            bytes = rest;
            if self.data.len() + now.len() > self.data.capacity() {
                let wanted = self.held.max(self.data.len() + now.len());
                self.data.reserve_exact(wanted - self.data.len());
            }
            self.data.extend_from_slice(now);
            if self.streamed.is_none() {
                self.start()?;
            }
            if let Some(streamed) = self.streamed.as_mut() {
                streamed.blocks(&mut self.data, false);
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        let Some(mut streamed) = self.streamed.take() else {
            let content = self.data.len() - self.dictionary;
            return compress_joined(
                &self.data,
                content,
                self.dictionary,
                self.level,
                self.table_log,
            );
        };
        streamed.blocks(&mut self.data, true);
        let size = streamed.drained + (self.data.len() - self.dictionary) as u64;
        let size = u32::try_from(size)
            .map_err(|_| Error::InvalidParameter("a streamed frame holds less than 4 GiB"))?;
        streamed.out[STREAMED_SIZE_AT..STREAMED_SIZE_AT + 4].copy_from_slice(&size.to_le_bytes());
        Ok(streamed.out)
    }

    fn start(&mut self) -> Result<()> {
        let content = self.data.len() - self.dictionary;
        let chosen = tabled(
            capped(
                choose(self.level, 1 << 30, self.dictionary)?,
                self.window_log,
            ),
            self.table_log,
        );
        let window = 1_usize << chosen.window_log;
        if content <= window || content + self.dictionary <= 1 << 20 {
            return Ok(());
        }
        assert_eq!(
            tabled(
                capped(
                    choose(self.level, content, self.dictionary)?,
                    self.window_log
                ),
                self.table_log
            ),
            chosen,
            "a frame past its window keeps the parameters of any longer frame"
        );
        let mut out = Vec::with_capacity(FRAME_HEADER_MAX + BLOCK_SIZE_MAX);
        write_frame_header(&mut out, u64::from(u32::MAX), chosen.window_log, false);
        assert_eq!(
            out.len(),
            STREAMED_SIZE_AT + 4,
            "a streamed frame names its size in four bytes after its window"
        );
        let mut encoder = Encoder::new(chosen, window, BLOCK_SIZE_MAX);
        encoder.matcher.prime(&self.data, self.dictionary);
        self.streamed = Some(Streamed {
            encoder,
            out,
            window,
            position: self.dictionary,
            drained: 0,
        });
        Ok(())
    }
}

impl Streamed {
    fn blocks(&mut self, data: &mut Vec<u8>, finish: bool) {
        while data.len() - self.position > BLOCK_SIZE_MAX {
            let end = self.position + BLOCK_SIZE_MAX;
            self.encoder
                .block(&mut self.out, data, self.position, end, false);
            self.position = end;
        }
        if finish {
            let end = data.len();
            assert!(end > self.position, "a streamed frame ends with a block");
            self.encoder
                .block(&mut self.out, data, self.position, end, true);
            self.position = end;
            return;
        }
        let keep = self.window + 1;
        if self.position > keep + DRAIN_BYTES {
            let shift = self.position - keep;
            data.drain(..shift);
            self.position -= shift;
            self.drained += shift as u64;
            self.encoder.matcher.rebase(shift);
        }
    }
}

pub struct FlushingEncoder {
    encoder: Encoder,
    window_log: u32,
    window: usize,
    data: Vec<u8>,
    position: usize,
    started: bool,
}

impl FlushingEncoder {
    pub fn new(level: i32, window_log: u32) -> Result<Self> {
        let chosen = capped(choose(level, 1 << 30, 0)?, window_log);
        let window = 1_usize << chosen.window_log;
        let encoder = Encoder::new(chosen, window, BLOCK_SIZE_MAX);
        Ok(Self {
            encoder,
            window_log: chosen.window_log,
            window,
            data: Vec::with_capacity(window + BLOCK_SIZE_MAX),
            position: 0,
            started: false,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    pub fn flush(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            out.extend_from_slice(&ZSTD_MAGIC_NUMBER.to_le_bytes());
            out.push(0);
            out.push(((self.window_log - WINDOW_LOG_MIN) << 3) as u8);
            self.started = true;
        }
        if self.position == self.data.len() {
            return;
        }
        while self.position < self.data.len() {
            let end = (self.position + BLOCK_SIZE_MAX).min(self.data.len());
            self.encoder
                .block(out, &self.data, self.position, end, false);
            self.position = end;
        }
        let keep = self.window + 1;
        if self.position > keep + DRAIN_BYTES {
            let shift = self.position - keep;
            self.data.drain(..shift);
            self.position -= shift;
            self.encoder.matcher.rebase(shift);
        }
    }
}

fn write_frame_header(out: &mut Vec<u8>, size: u64, window_log: u32, single_segment: bool) {
    out.extend_from_slice(&ZSTD_MAGIC_NUMBER.to_le_bytes());
    let size_code: u8 = if single_segment && size < SINGLE_BYTE_CONTENT_SIZE_BELOW {
        0
    } else if size >= TWO_BYTE_CONTENT_SIZE_OFFSET
        && size - TWO_BYTE_CONTENT_SIZE_OFFSET <= u64::from(u16::MAX)
    {
        1
    } else if u32::try_from(size).is_ok() {
        2
    } else {
        3
    };
    assert!(
        single_segment || size_code != 0,
        "a frame that is not a single segment names its size with two or more bytes"
    );
    out.push((size_code << 6) | (u8::from(single_segment) << 5));
    if !single_segment {
        out.push(((window_log - WINDOW_LOG_MIN) << 3) as u8);
    }
    match size_code {
        0 => out.push(size as u8),
        1 => out.extend_from_slice(&((size - TWO_BYTE_CONTENT_SIZE_OFFSET) as u16).to_le_bytes()),
        2 => out.extend_from_slice(&(size as u32).to_le_bytes()),
        _ => out.extend_from_slice(&size.to_le_bytes()),
    }
}

#[inline]
fn is_rle(raw: &[u8]) -> bool {
    if raw.len() <= 1 || raw[0] != raw[1] {
        return false;
    }
    let first = raw[0];
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::{u64x2, u8x16_all_true, u8x16_eq, u8x16_splat};
        let splat = u8x16_splat(first);
        let (chunks, rem) = raw.as_chunks::<16>();
        for chunk in chunks {
            let lo = u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            let hi = u64::from_ne_bytes([
                chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                chunk[15],
            ]);
            if !u8x16_all_true(u8x16_eq(u64x2(lo, hi), splat)) {
                return false;
            }
        }
        rem.iter().all(|&b| b == first)
    }
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        let splat = u64::from_ne_bytes([first; 8]);
        let (chunks, rem) = raw.as_chunks::<8>();
        for chunk in chunks {
            if u64::from_ne_bytes(*chunk) != splat {
                return false;
            }
        }
        rem.iter().all(|&b| b == first)
    }
}

struct Encoder {
    matcher: Matcher,
    emitter: Emitter,
    sequences: SequenceCoder,
    huffman: Huffman,
}

impl Encoder {
    fn new(chosen: Parameters, distance_max: usize, block_max: usize) -> Self {
        let mut encoder = Self {
            matcher: Matcher::new(
                chosen.strategy,
                chosen.hash_log,
                chosen.chain_log,
                chosen.match_min,
                distance_max,
            ),
            emitter: Emitter::new(block_max),
            sequences: SequenceCoder::default(),
            huffman: Huffman::default(),
        };
        encoder.emitter.reset();
        encoder.sequences.reset();
        encoder
    }

    fn blocks(&mut self, out: &mut Vec<u8>, data: &[u8], start: usize) {
        if start == data.len() {
            return write_block_header(out, true, BlockType::Raw, 0);
        }
        let mut position = start;
        while position < data.len() {
            let end = (position + BLOCK_SIZE_MAX).min(data.len());
            self.block(out, data, position, end, end == data.len());
            position = end;
        }
    }

    fn block(&mut self, out: &mut Vec<u8>, data: &[u8], start: usize, end: usize, last: bool) {
        let raw = &data[start..end];
        if is_rle(raw) {
            write_block_header(out, last, BlockType::Rle, raw.len());
            out.push(raw[0]);
            return;
        }
        let repeats = self.emitter.repeats;
        self.emitter.literals.clear();
        self.emitter.sequences.clear();
        self.matcher.block(data, start, end, &mut self.emitter);
        debug_assert_eq!(
            self.emitter.literals.len()
                + self
                    .emitter
                    .sequences
                    .iter()
                    .map(|sequence| sequence.match_length as usize)
                    .sum::<usize>(),
            raw.len(),
            "a block's literals and matches cover it exactly"
        );
        debug_assert!(self.emitter.sequences.len() <= BLOCK_SIZE_MAX / MATCH_MIN);
        let header_pos = out.len();
        let body_start = header_pos + BLOCK_HEADER_SIZE;
        out.resize(body_start, 0);
        literals::write(out, &self.emitter.literals, &mut self.huffman);
        self.sequences.write(out, &self.emitter.sequences);
        let compressed_len = out.len() - body_start;
        if compressed_len < raw.len() {
            let header = encode_block_header(last, BlockType::Compressed, compressed_len);
            out[header_pos..body_start].copy_from_slice(&header);
            self.sequences.commit();
            self.huffman.commit();
        } else {
            out.truncate(header_pos);
            write_block_header(out, last, BlockType::Raw, raw.len());
            out.extend_from_slice(raw);
            self.emitter.repeats = repeats;
        }
    }
}

fn encode_block_header(last: bool, kind: BlockType, size: usize) -> [u8; BLOCK_HEADER_SIZE] {
    assert!(
        size <= BLOCK_SIZE_MAX,
        "a block holds at most {BLOCK_SIZE_MAX} bytes"
    );
    let kind = match kind {
        BlockType::Raw => 0,
        BlockType::Rle => 1,
        BlockType::Compressed => 2,
    };
    let header = u32::from(last) | (kind << 1) | ((size as u32) << 3);
    let bytes = header.to_le_bytes();
    [bytes[0], bytes[1], bytes[2]]
}

fn write_block_header(out: &mut Vec<u8>, last: bool, kind: BlockType, size: usize) {
    out.extend_from_slice(&encode_block_header(last, kind, size));
}
