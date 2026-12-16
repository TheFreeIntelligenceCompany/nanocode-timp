use super::sequences::Sequence;

const HASH_MULTIPLIER: u64 = 0xCF1B_BCDC_B7A5_6463;
const SEARCH_STRENGTH: u32 = 8;
const HASH_READ_SIZE: usize = 8;
const LONG_MATCH: u32 = 8;
const REPEAT_OFFSETS_START: [u32; 3] = [1, 4, 8];
pub(crate) const MATCH_MIN: usize = 3;
pub(crate) type SparseEntries = Vec<(u16, u16)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Strategy {
    Fast,
    DoubleFast,
    Lazy,
}

#[inline(always)]
fn read32(data: &[u8], at: usize) -> u32 {
    let w = &data[at..at + 4];
    u32::from_le_bytes([w[0], w[1], w[2], w[3]])
}

#[inline(always)]
fn read64(data: &[u8], at: usize) -> u64 {
    let w = &data[at..at + 8];
    u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]])
}

#[inline]
const fn hash(word: u64, bytes: u32, log: u32) -> usize {
    ((word << (64 - 8 * bytes)).wrapping_mul(HASH_MULTIPLIER) >> (64 - log)) as usize
}

#[inline(always)]
fn common(data: &[u8], earlier: usize, current: usize, end: usize) -> usize {
    let max_len = end - current;
    let a = &data[earlier..earlier + max_len];
    let b = &data[current..end];
    let mut length = 0;

    if max_len >= 8 {
        let d0 = u64::from_le_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]])
            ^ u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        if d0 != 0 {
            return (d0.trailing_zeros() >> 3) as usize;
        }
        length = 8;

        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        if max_len >= 24 {
            use core::arch::wasm32::{u64x2, u8x16_bitmask, u8x16_eq};
            let (a_chunks, _) = a[8..].as_chunks::<16>();
            let (b_chunks, _) = b[8..].as_chunks::<16>();
            for (ac, bc) in a_chunks.iter().zip(b_chunks.iter()) {
                let av = u64x2(
                    u64::from_le_bytes([ac[0], ac[1], ac[2], ac[3], ac[4], ac[5], ac[6], ac[7]]),
                    u64::from_le_bytes([ac[8], ac[9], ac[10], ac[11], ac[12], ac[13], ac[14], ac[15]]),
                );
                let bv = u64x2(
                    u64::from_le_bytes([bc[0], bc[1], bc[2], bc[3], bc[4], bc[5], bc[6], bc[7]]),
                    u64::from_le_bytes([bc[8], bc[9], bc[10], bc[11], bc[12], bc[13], bc[14], bc[15]]),
                );
                let mask = u8x16_bitmask(u8x16_eq(av, bv));
                if mask != 0xFFFF {
                    return length + (mask ^ 0xFFFF).trailing_zeros() as usize;
                }
                length += 16;
            }
        }

        let (a_words, _) = a[length..].as_chunks::<8>();
        let (b_words, _) = b[length..].as_chunks::<8>();
        for (aw, bw) in a_words.iter().zip(b_words.iter()) {
            let difference = u64::from_le_bytes(*aw) ^ u64::from_le_bytes(*bw);
            if difference != 0 {
                return length + (difference.trailing_zeros() >> 3) as usize;
            }
            length += 8;
        }
    }
    for (&x, &y) in a[length..].iter().zip(&b[length..]) {
        if x != y {
            break;
        }
        length += 1;
    }
    length
}

#[inline]
const fn reaches(distance_max: usize, candidate: usize, position: usize) -> bool {
    candidate < position && position - candidate <= distance_max
}

#[inline]
fn repeat_at(distance_max: usize, data: &[u8], position: usize, offset: u32) -> bool {
    let offset = offset as usize;
    offset <= position
        && offset <= distance_max
        && read32(data, position - offset) == read32(data, position)
}

pub(crate) struct Emitter {
    pub(crate) literals: Vec<u8>,
    pub(crate) sequences: Vec<Sequence>,
    pub(crate) repeats: [u32; 3],
}

impl Emitter {
    pub(crate) fn new(block_max: usize) -> Self {
        Self {
            literals: Vec::with_capacity(block_max),
            sequences: Vec::with_capacity((block_max / 16).max(64)),
            repeats: REPEAT_OFFSETS_START,
        }
    }

    pub(crate) const fn reset(&mut self) {
        self.repeats = REPEAT_OFFSETS_START;
    }

    #[inline(always)]
    fn emit(&mut self, data: &[u8], anchor: usize, start: usize, offset: usize, length: usize) {
        debug_assert!(anchor <= start, "a match starts after its literals");
        debug_assert!(length >= MATCH_MIN, "a match is at least {MATCH_MIN} bytes");
        debug_assert!(
            offset >= 1 && offset <= start,
            "a match reaches back into the history"
        );
        if anchor < start {
            self.literals.extend_from_slice(&data[anchor..start]);
        }
        let literal_length = (start - anchor) as u32;
        let offset_base = self.offset_base(offset as u32, literal_length == 0);
        self.sequences.push(Sequence {
            literal_length,
            match_length: length as u32,
            offset_base,
        });
    }

    const fn offset_base(&mut self, offset: u32, no_literals: bool) -> u32 {
        let [first, second, third] = self.repeats;
        if no_literals {
            if offset == second {
                self.repeats = [second, first, third];
                return 1;
            }
            if offset == third {
                self.repeats = [third, first, second];
                return 2;
            }
            if first > 1 && offset == first - 1 {
                self.repeats = [offset, first, second];
                return 3;
            }
        } else {
            if offset == first {
                return 1;
            }
            if offset == second {
                self.repeats = [second, first, third];
                return 2;
            }
            if offset == third {
                self.repeats = [third, first, second];
                return 3;
            }
        }
        self.repeats = [offset, first, second];
        offset + 3
    }

    fn tail(&mut self, data: &[u8], anchor: usize, end: usize) {
        self.literals.extend_from_slice(&data[anchor..end]);
    }
}

pub(crate) struct Matcher {
    strategy: Strategy,
    hash_log: u32,
    chain_log: u32,
    match_bytes: u32,
    long: Vec<u32>,
    short: Vec<u32>,
    distance_max: usize,
    base: u32,
    last_len: u32,
}

impl Matcher {
    pub(crate) fn new(
        strategy: Strategy,
        hash_log: u32,
        chain_log: u32,
        match_min: u32,
        distance_max: usize,
    ) -> Self {
        let short = match strategy {
            Strategy::Fast => Vec::new(),
            Strategy::DoubleFast | Strategy::Lazy => vec![0; 1 << chain_log],
        };
        Self {
            strategy,
            hash_log,
            chain_log,
            match_bytes: match_min.clamp(3, 7),
            long: vec![0; 1 << hash_log],
            short,
            distance_max,
            base: 0,
            last_len: 0,
        }
    }

    pub(crate) fn prepare(
        &mut self,
        strategy: Strategy,
        hash_log: u32,
        chain_log: u32,
        match_min: u32,
        distance_max: usize,
        data_len: usize,
    ) {
        self.strategy = strategy;
        self.hash_log = hash_log;
        self.chain_log = chain_log;
        self.match_bytes = match_min.clamp(3, 7);
        self.distance_max = distance_max;
        let long_len = 1_usize << hash_log;
        let short_len = match strategy {
            Strategy::Fast => 0,
            Strategy::DoubleFast | Strategy::Lazy => 1_usize << chain_log,
        };
        let next_base = self
            .base
            .checked_add(self.last_len)
            .and_then(|v| v.checked_add(1));
        let fits = next_base
            .and_then(|b| b.checked_add(u32::try_from(data_len).ok()?))
            .is_some_and(|end| end < u32::MAX / 2);
        if self.base == 0 || !fits || long_len > self.long.len() || short_len > self.short.len() {
            self.long.clear();
            self.long.resize(long_len, 0);
            self.short.clear();
            if short_len > 0 {
                self.short.resize(short_len, 0);
            }
            self.base = 1;
        } else {
            self.long.truncate(long_len);
            self.short.truncate(short_len);
            self.base = next_base.unwrap();
        }
        self.last_len = u32::try_from(data_len).unwrap_or(u32::MAX / 2);
    }

    pub(crate) fn prepare_exact_zero(
        &mut self,
        strategy: Strategy,
        hash_log: u32,
        chain_log: u32,
        match_min: u32,
        distance_max: usize,
    ) {
        self.strategy = strategy;
        self.hash_log = hash_log;
        self.chain_log = chain_log;
        self.match_bytes = match_min.clamp(3, 7);
        self.distance_max = distance_max;
        let long_len = 1_usize << hash_log;
        let short_len = match strategy {
            Strategy::Fast => 0,
            Strategy::DoubleFast | Strategy::Lazy => 1_usize << chain_log,
        };
        self.long.clear();
        self.long.resize(long_len, 0);
        self.short.clear();
        if short_len > 0 {
            self.short.resize(short_len, 0);
        }
        self.base = 0;
        self.last_len = 0;
    }

    pub(crate) fn apply_sparse(&mut self, long_entries: &[(u16, u16)], short_entries: &[(u16, u16)]) {
        let base = self.base;
        let long = &mut self.long[..];
        let long_mask = long.len() - 1;
        for &(slot, pos) in long_entries {
            long[(slot as usize) & long_mask] = u32::from(pos).wrapping_add(base);
        }
        if !short_entries.is_empty() {
            let short = &mut self.short[..];
            let short_mask = short.len() - 1;
            for &(slot, pos) in short_entries {
                short[(slot as usize) & short_mask] = u32::from(pos).wrapping_add(base);
            }
        }
    }

    pub(crate) fn collect_sparse(&self) -> (SparseEntries, SparseEntries) {
        let base = self.base;
        let mut long_entries = Vec::new();
        for (slot, &val) in self.long.iter().enumerate() {
            if val >= base {
                let pos = val - base;
                long_entries.push((slot as u16, pos as u16));
            }
        }
        let mut short_entries = Vec::new();
        for (slot, &val) in self.short.iter().enumerate() {
            if val >= base {
                let pos = val - base;
                short_entries.push((slot as u16, pos as u16));
            }
        }
        (long_entries, short_entries)
    }
    pub(crate) fn prime(&mut self, data: &[u8], end: usize) {
        self.prime_range(data, 0, end);
    }

    pub(crate) fn prime_range(&mut self, data: &[u8], start: usize, end: usize) {
        let base = self.base;
        let last = end.min(data.len().saturating_sub(HASH_READ_SIZE));
        if start >= last {
            return;
        }
        let hash_log = self.hash_log;
        let chain_log = self.chain_log;
        let match_bytes = self.match_bytes;
        match self.strategy {
            Strategy::Fast => {
                let long = &mut self.long[..];
                assert!(long.len().is_power_of_two());
                let long_mask = long.len() - 1;
                for position in start..last {
                    let word = read64(data, position);
                    long[hash(word, match_bytes, hash_log) & long_mask] =
                        (position as u32).wrapping_add(base);
                }
            }
            Strategy::DoubleFast => {
                let long = &mut self.long[..];
                let short = &mut self.short[..];
                assert!(long.len().is_power_of_two());
                assert!(short.len().is_power_of_two());
                let long_mask = long.len() - 1;
                let short_mask = short.len() - 1;
                for position in start..last {
                    let word = read64(data, position);
                    long[hash(word, LONG_MATCH, hash_log) & long_mask] =
                        (position as u32).wrapping_add(base);
                    short[hash(word, match_bytes, chain_log) & short_mask] =
                        (position as u32).wrapping_add(base);
                }
            }
            Strategy::Lazy => {
                let long = &mut self.long[..];
                let short = &mut self.short[..];
                assert!(long.len().is_power_of_two());
                assert!(short.len().is_power_of_two());
                let long_mask = long.len() - 1;
                let chain_mask = short.len() - 1;
                for position in start..last {
                    let word = read64(data, position);
                    let slot = hash(word, match_bytes, hash_log) & long_mask;
                    short[position & chain_mask] = long[slot];
                    long[slot] = (position as u32).wrapping_add(base);
                }
            }
        }
    }

    pub(crate) fn rebase(&mut self, shift: usize) {
        let shift = u32::try_from(shift).expect("a rebase moves positions the hash tables hold");
        self.base = self.base.wrapping_add(shift);
    }

    pub(crate) fn block(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        assert!(end <= data.len() && start <= end);
        assert!(
            data.len() < u32::MAX as usize,
            "positions fit the hash tables"
        );
        if end - start <= HASH_READ_SIZE + 1 {
            return emitter.tail(data, start, end);
        }
        match self.strategy {
            Strategy::Fast => self.fast(data, start, end, emitter),
            Strategy::DoubleFast => self.double_fast(data, start, end, emitter),
            Strategy::Lazy => self.lazy(data, start, end, emitter),
        }
    }

    fn fast(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        let base = self.base;
        let limit = end - HASH_READ_SIZE;
        let (hash_log, bytes) = (self.hash_log, self.match_bytes);
        let long = &mut self.long[..];
        assert!(long.len().is_power_of_two());
        let long_mask = long.len() - 1;
        let (mut position, mut anchor) = (start, start);
        while position < limit {
            let searched = position;
            let word = read64(data, position);
            let slot = hash(word, bytes, hash_log);
            let candidate = long[slot & long_mask].wrapping_sub(base) as usize;
            long[slot & long_mask] = (position as u32).wrapping_add(base);
            let first = emitter.repeats[0];
            if repeat_at(self.distance_max, data, position + 1, first) {
                let at = position + 1;
                let earlier = at - first as usize;
                let length = 4 + common(data, earlier + 4, at + 4, end);
                emitter.emit(data, anchor, at, first as usize, length);
                position = at + length;
            } else if reaches(self.distance_max, candidate, position)
                && read32(data, candidate) == word as u32
            {
                let mut length = 4 + common(data, candidate + 4, position + 4, end);
                let (mut earlier, mut at) = (candidate, position);
                while at > anchor && earlier > 0 && data[at - 1] == data[earlier - 1] {
                    at -= 1;
                    earlier -= 1;
                    length += 1;
                }
                emitter.emit(data, anchor, at, at - earlier, length);
                position = at + length;
            } else {
                position += ((position - anchor) >> SEARCH_STRENGTH) + 1;
                continue;
            }
            anchor = position;
            if position <= limit {
                let inserted = searched + 2;
                long[hash(read64(data, inserted), bytes, hash_log) & long_mask] =
                    (inserted as u32).wrapping_add(base);
                let behind = position - 2;
                long[hash(read64(data, behind), bytes, hash_log) & long_mask] =
                    (behind as u32).wrapping_add(base);
                while position <= limit
                    && repeat_at(self.distance_max, data, position, emitter.repeats[1])
                {
                    let offset = emitter.repeats[1] as usize;
                    let length = 4 + common(data, position - offset + 4, position + 4, end);
                    long[hash(read64(data, position), bytes, hash_log) & long_mask] =
                        (position as u32).wrapping_add(base);
                    emitter.emit(data, anchor, position, offset, length);
                    position += length;
                    anchor = position;
                }
            }
        }
        emitter.tail(data, anchor, end);
    }

    fn double_fast(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        let base = self.base;
        let limit = end - HASH_READ_SIZE;
        let (mut position, mut anchor) = (start, start);
        let (long_log, short_log, bytes) = (self.hash_log, self.chain_log, self.match_bytes);
        let distance_max = self.distance_max;
        let long = &mut self.long[..];
        let short = &mut self.short[..];
        assert!(long.len().is_power_of_two());
        assert!(short.len().is_power_of_two());
        let (long_mask, short_mask) = (long.len() - 1, short.len() - 1);
        while position < limit {
            let searched = position;
            let word = read64(data, position);
            let long_slot = hash(word, LONG_MATCH, long_log);
            let short_slot = hash(word, bytes, short_log);
            let long_candidate = long[long_slot & long_mask].wrapping_sub(base) as usize;
            let short_candidate = short[short_slot & short_mask].wrapping_sub(base) as usize;
            long[long_slot & long_mask] = (position as u32).wrapping_add(base);
            short[short_slot & short_mask] = (position as u32).wrapping_add(base);
            let first = emitter.repeats[0];
            let (at, earlier, length) = if repeat_at(distance_max, data, position + 1, first) {
                let at = position + 1;
                let earlier = at - first as usize;
                (at, earlier, 4 + common(data, earlier + 4, at + 4, end))
            } else if reaches(distance_max, long_candidate, position)
                && read64(data, long_candidate) == word
            {
                (
                    position,
                    long_candidate,
                    8 + common(data, long_candidate + 8, position + 8, end),
                )
            } else if reaches(distance_max, short_candidate, position)
                && read32(data, short_candidate) == word as u32
            {
                let next = position + 1;
                let next_word = read64(data, next);
                let next_slot = hash(next_word, LONG_MATCH, long_log);
                let next_candidate = long[next_slot & long_mask].wrapping_sub(base) as usize;
                long[next_slot & long_mask] = (next as u32).wrapping_add(base);
                if reaches(distance_max, next_candidate, next)
                    && read64(data, next_candidate) == next_word
                {
                    (
                        next,
                        next_candidate,
                        8 + common(data, next_candidate + 8, next + 8, end),
                    )
                } else {
                    (
                        position,
                        short_candidate,
                        4 + common(data, short_candidate + 4, position + 4, end),
                    )
                }
            } else {
                position += ((position - anchor) >> SEARCH_STRENGTH) + 1;
                continue;
            };
            let (mut at, mut earlier, mut length) = (at, earlier, length);
            while at > anchor && earlier > 0 && data[at - 1] == data[earlier - 1] {
                at -= 1;
                earlier -= 1;
                length += 1;
            }
            emitter.emit(data, anchor, at, at - earlier, length);
            position = at + length;
            anchor = position;
            if position <= limit {
                let inserted = searched + 2;
                let inserted_word = read64(data, inserted);
                long[(hash(inserted_word, LONG_MATCH, long_log)) & long_mask] =
                    (inserted as u32).wrapping_add(base);
                short[(hash(inserted_word, bytes, short_log)) & short_mask] =
                    (inserted as u32).wrapping_add(base);
                let behind = position - 2;
                long[(hash(read64(data, behind), LONG_MATCH, long_log)) & long_mask] =
                    (behind as u32).wrapping_add(base);
                let previous = position - 1;
                short[(hash(read64(data, previous), bytes, short_log)) & short_mask] =
                    (previous as u32).wrapping_add(base);
                while position <= limit
                    && repeat_at(distance_max, data, position, emitter.repeats[1])
                {
                    let offset = emitter.repeats[1] as usize;
                    let length = 4 + common(data, position - offset + 4, position + 4, end);
                    let word = read64(data, position);
                    long[(hash(word, LONG_MATCH, long_log)) & long_mask] =
                        (position as u32).wrapping_add(base);
                    short[(hash(word, bytes, short_log)) & short_mask] =
                        (position as u32).wrapping_add(base);
                    emitter.emit(data, anchor, position, offset, length);
                    position += length;
                    anchor = position;
                }
            }
        }
        emitter.tail(data, anchor, end);
    }

    fn lazy(&mut self, data: &[u8], start: usize, end: usize, emitter: &mut Emitter) {
        const MAX_DEPTH: usize = 8;
        let data = &data[..end];
        let mut anchor = start;
        let mut position = start;
        let limit = end.saturating_sub(HASH_READ_SIZE);
        let head_log = self.hash_log;
        let head = &mut self.long[..];
        let chain = &mut self.short[..];
        assert!(head.len().is_power_of_two());
        assert!(chain.len().is_power_of_two());
        let head_mask = head.len() - 1;
        let chain_mask = chain.len() - 1;
        let bytes = self.match_bytes;
        let distance_max = self.distance_max;
        let base = self.base;
        let min_m = bytes as usize;

        let find_best = |pos: usize,
                         head: &mut [u32],
                         chain: &mut [u32],
                         repeats: [u32; 3],
                         no_lits: bool|
         -> (usize, usize) {
            let mut best_len = min_m - 1;
            let mut best_off = 0_usize;
            let rep_slice = if no_lits {
                [repeats[1], repeats[2], repeats[0].saturating_sub(1)]
            } else {
                repeats
            };
            for rep in rep_slice {
                if rep > 0 && repeat_at(distance_max, data, pos, rep) {
                    let off = rep as usize;
                    let len = 4 + common(data, pos - off + 4, pos + 4, end);
                    if len > best_len {
                        best_len = len;
                        best_off = off;
                    }
                }
            }
            let word = read64(data, pos);
            let slot = hash(word, bytes, head_log) & head_mask;
            let mut cand_raw = head[slot];
            chain[pos & chain_mask] = cand_raw;
            head[slot] = (pos as u32).wrapping_add(base);
            let w_mask = if min_m == 3 { 0x00FF_FFFF_u32 } else { u32::MAX };
            let w32 = (word as u32) & w_mask;
            let mut depth = 0_usize;
            let mut prev_pos = pos;
            while depth < MAX_DEPTH {
                let cand = cand_raw.wrapping_sub(base) as usize;
                if cand >= prev_pos || !reaches(distance_max, cand, pos) {
                    break;
                }
                let off = pos - cand;
                let maybe_better = if best_off != 0 && pos + best_len < end {
                    if off >= best_off {
                        data[cand + best_len] == data[pos + best_len]
                    } else {
                        data[cand + best_len - 1] == data[pos + best_len - 1]
                    }
                } else {
                    true
                };
                if maybe_better && (read32(data, cand) & w_mask) == w32 {
                    let len = min_m + common(data, cand + min_m, pos + min_m, end);
                    if len > best_len || (len == best_len && (best_off == 0 || off < best_off)) {
                        best_len = len;
                        best_off = off;
                        if pos + best_len >= end {
                            break;
                        }
                    }
                }
                if pos - cand > chain_mask {
                    break;
                }
                prev_pos = cand;
                cand_raw = chain[cand & chain_mask];
                depth += 1;
            }
            if best_off == 0 || (best_len == 3 && best_off > 4096) {
                (0, 0)
            } else {
                (best_len, best_off)
            }
        };

        let mut next_insert = start;
        while position <= limit {
            while next_insert < position {
                let w = read64(data, next_insert);
                let s = hash(w, bytes, head_log) & head_mask;
                chain[next_insert & chain_mask] = head[s];
                head[s] = (next_insert as u32).wrapping_add(base);
                next_insert += 1;
            }
            let (mut len, mut off) = find_best(
                position,
                head,
                chain,
                emitter.repeats,
                position == anchor,
            );
            next_insert = position + 1;
            if len == 0 {
                position += 1;
                continue;
            }
            let mut match_pos = position;
            while match_pos < limit && len < 16 {
                let (len2, off2) = find_best(
                    match_pos + 1,
                    head,
                    chain,
                    emitter.repeats,
                    false,
                );
                next_insert = match_pos + 2;
                if len2 >= len + 2 || (len2 == len + 1 && off2 < off) {
                    match_pos += 1;
                    len = len2;
                    off = off2;
                } else {
                    break;
                }
            }
            let mut earlier = match_pos - off;
            while match_pos > anchor && earlier > 0 && data[match_pos - 1] == data[earlier - 1] {
                match_pos -= 1;
                earlier -= 1;
                len += 1;
            }
            emitter.emit(data, anchor, match_pos, match_pos - earlier, len);
            position = match_pos + len;
            anchor = position;
        }
        emitter.tail(data, anchor, end);
    }
}
