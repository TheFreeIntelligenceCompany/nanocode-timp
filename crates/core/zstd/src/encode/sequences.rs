use std::sync::OnceLock;

use super::{
    bits::BitWriter,
    fse::{self, CState, CTable},
};
use crate::sequence::{
    LITERAL_LENGTH_BASELINES, LITERAL_LENGTH_DEFAULT_DISTRIBUTION, LITERAL_LENGTH_EXTRA_BITS,
    LL_DEFAULT_LOG, MATCH_LENGTH_BASELINES, MATCH_LENGTH_DEFAULT_DISTRIBUTION,
    MATCH_LENGTH_EXTRA_BITS, ML_DEFAULT_LOG, OF_DEFAULT_LOG, OFFSET_DEFAULT_DISTRIBUTION,
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Sequence {
    pub(crate) literal_length: u32,
    pub(crate) match_length: u32,
    pub(crate) offset_base: u32,
}

const OFFSET_CODES: usize = 32;
const LONG_COUNT_FROM: usize = 0x80;
const LONGEST_COUNT_FROM: usize = 0x7F00;
const LOW_PROBABILITY_FROM: usize = 2048;
const LITERAL_CODE_TABLE: usize = 64;
const MATCH_CODE_TABLE: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Literal,
    Offset,
    Match,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Literal, Self::Offset, Self::Match];

    const fn table_log_max(self) -> u32 {
        match self {
            Self::Literal | Self::Match => 9,
            Self::Offset => 8,
        }
    }

    const fn symbols(self) -> usize {
        match self {
            Self::Literal => LITERAL_LENGTH_BASELINES.len(),
            Self::Offset => OFFSET_CODES,
            Self::Match => MATCH_LENGTH_BASELINES.len(),
        }
    }

    const fn defaults(self) -> (&'static [i16], u32) {
        match self {
            Self::Literal => (&LITERAL_LENGTH_DEFAULT_DISTRIBUTION, LL_DEFAULT_LOG),
            Self::Offset => (&OFFSET_DEFAULT_DISTRIBUTION, OF_DEFAULT_LOG),
            Self::Match => (&MATCH_LENGTH_DEFAULT_DISTRIBUTION, ML_DEFAULT_LOG),
        }
    }
}

#[derive(Clone, Copy)]
enum Table {
    Predefined,
    Rle,
    Compressed {
        norm: [i16; MATCH_LENGTH_BASELINES.len()],
        max_symbol: usize,
        table_log: u32,
    },
}

#[derive(Clone, Copy)]
enum Mode {
    Predefined = 0,
    Rle = 1,
    Compressed = 2,
    Repeat = 3,
}

const fn code_table<const N: usize>(baselines: &[u32], shift: u32) -> [u8; N] {
    let mut table = [0_u8; N];
    let mut value = 0;
    while value < N {
        let mut code = 0;
        while code + 1 < baselines.len() && baselines[code + 1] <= value as u32 + shift {
            code += 1;
        }
        table[value] = code as u8;
        value += 1;
    }
    table
}

static LITERAL_CODES: [u8; LITERAL_CODE_TABLE] = code_table(&LITERAL_LENGTH_BASELINES, 0);
static MATCH_CODES: [u8; MATCH_CODE_TABLE] = code_table(&MATCH_LENGTH_BASELINES, 3);
const LITERAL_CODE_DELTA: u32 = 19;
const MATCH_CODE_DELTA: u32 = 36;

#[inline]
fn literal_code(length: u32) -> u8 {
    match LITERAL_CODES.get(length as usize) {
        Some(&code) => code,
        None => (fse::highbit(length) + LITERAL_CODE_DELTA) as u8,
    }
}

#[inline]
fn match_code(length: u32) -> u8 {
    let base = length - 3;
    match MATCH_CODES.get(base as usize) {
        Some(&code) => code,
        None => (fse::highbit(base) + MATCH_CODE_DELTA) as u8,
    }
}

const SMALL_SEQUENCE_COUNT: usize = 16;
const FLUSHED_BITS_MAX: u32 = u8::BITS - 1;
const STATE_BITS_MAX: u32 = Kind::Literal.table_log_max()
    + Kind::Offset.table_log_max()
    + Kind::Match.table_log_max();
const EXTRA_BITS_AFTER_STATES: u32 = u64::BITS - FLUSHED_BITS_MAX - STATE_BITS_MAX;
const EXTRA_BITS_AFTER_FLUSH: u32 = u64::BITS - 1 - FLUSHED_BITS_MAX;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Built {
    #[default]
    None,
    Predefined,
    Committed,
    Pending,
}

const fn pad64_u32(src: &[u32]) -> [u32; 64] {
    let mut out = [0; 64];
    let mut i = 0;
    while i < src.len() {
        out[i] = src[i];
        i += 1;
    }
    out
}

const fn pad64_u8(src: &[u8]) -> [u8; 64] {
    let mut out = [0; 64];
    let mut i = 0;
    while i < src.len() {
        out[i] = src[i];
        i += 1;
    }
    out
}

const LL_BASELINES_64: [u32; 64] = pad64_u32(&LITERAL_LENGTH_BASELINES);
const LL_EXTRA_BITS_64: [u8; 64] = pad64_u8(&LITERAL_LENGTH_EXTRA_BITS);
const ML_BASELINES_64: [u32; 64] = pad64_u32(&MATCH_LENGTH_BASELINES);
const ML_EXTRA_BITS_64: [u8; 64] = pad64_u8(&MATCH_LENGTH_EXTRA_BITS);

fn predefined_ctables() -> &'static [CTable; 3] {
    static PREDEFINED: OnceLock<[CTable; 3]> = OnceLock::new();
    PREDEFINED.get_or_init(|| {
        let mut spread = Vec::new();
        Kind::ALL.map(|kind| {
            let (defaults, default_log) = kind.defaults();
            let mut table = CTable::with_max_log(default_log);
            table.build(defaults, defaults.len() - 1, default_log, &mut spread);
            table
        })
    })
}

pub(crate) struct SequenceCoder {
    committed: [Option<Table>; 3],
    pending: [Option<Table>; 3],
    built: [Built; 3],
    codes: [Vec<u8>; 3],
    tables: [CTable; 3],
    spread: Vec<u8>,
    description: Vec<u8>,
    bit_buf: [u8; 256],
}

impl Default for SequenceCoder {
    fn default() -> Self {
        Self {
            committed: [None; 3],
            pending: [None; 3],
            built: [Built::None; 3],
            codes: [Vec::new(), Vec::new(), Vec::new()],
            tables: [CTable::default(), CTable::default(), CTable::default()],
            spread: Vec::new(),
            description: Vec::new(),
            bit_buf: [0; 256],
        }
    }
}

impl SequenceCoder {
    pub(crate) const fn reset(&mut self) {
        self.committed = [None; 3];
        self.pending = [None; 3];
        self.built = [Built::None; 3];
    }

    pub(crate) const fn commit(&mut self) {
        let mut index = 0;
        while index < 3 {
            self.committed[index] = self.pending[index];
            if matches!(self.built[index], Built::Pending) {
                self.built[index] = Built::Committed;
            }
            index += 1;
        }
    }

    pub(crate) fn write(&mut self, out: &mut Vec<u8>, sequences: &[Sequence]) {
        self.pending = self.committed;
        let count = sequences.len();
        if count < LONG_COUNT_FROM {
            out.push(count as u8);
        } else if count < LONGEST_COUNT_FROM {
            out.extend_from_slice(&[((count >> 8) + LONG_COUNT_FROM) as u8, count as u8]);
        } else {
            let rest = u16::try_from(count - LONGEST_COUNT_FROM)
                .expect("a block's sequences fit the count field");
            out.push(0xFF);
            out.extend_from_slice(&rest.to_le_bytes());
        }
        if count == 0 {
            return;
        }
        let mut counts = [[0_u32; 64]; 3];
        for codes in &mut self.codes {
            codes.clear();
            codes.reserve(count);
        }
        let [literal_codes, offset_codes, match_codes] = &mut self.codes;
        for sequence in sequences {
            debug_assert!(
                sequence.match_length >= 3,
                "a match is at least three bytes"
            );
            debug_assert!(sequence.offset_base >= 1, "an offset value is at least one");
            let literal = literal_code(sequence.literal_length);
            let offset = fse::highbit(sequence.offset_base) as u8;
            let matched = match_code(sequence.match_length);
            counts[0][usize::from(literal) & 63] += 1;
            counts[1][usize::from(offset) & 63] += 1;
            counts[2][usize::from(matched) & 63] += 1;
            literal_codes.push(literal);
            offset_codes.push(offset);
            match_codes.push(matched);
        }
        let modes_at = out.len();
        out.push(0);
        let mut modes = 0_u8;
        for (index, kind) in Kind::ALL.into_iter().enumerate() {
            let mode = self.choose(index, kind, &counts[index], out);
            modes |= (mode as u8) << (6 - 2 * index);
        }
        out[modes_at] = modes;
        self.encode(out, sequences);
    }

    fn choose(
        &mut self,
        index: usize,
        kind: Kind,
        counts: &[u32; 64],
        out: &mut Vec<u8>,
    ) -> Mode {
        let total = self.codes[index].len();
        let max_symbol = counts.iter().rposition(|&n| n > 0).unwrap_or(0);
        debug_assert!(max_symbol < kind.symbols(), "a code is in its alphabet");
        if counts[max_symbol] as usize == total {
            out.push(max_symbol as u8);
            self.tables[index].rle(max_symbol as u8);
            self.pending[index] = Some(Table::Rle);
            self.built[index] = Built::Pending;
            return Mode::Rle;
        }
        let (defaults, default_log) = kind.defaults();
        let predefined = fse::cost_bits(counts, max_symbol, defaults, default_log);
        let repeat = match self.committed[index] {
            Some(Table::Predefined) => predefined,
            Some(Table::Compressed {
                norm,
                max_symbol: covered,
                table_log,
            }) if max_symbol <= covered => {
                fse::cost_bits(counts, max_symbol, &norm[..=covered], table_log)
            }
            _ => None,
        };
        let best_reused = match (repeat, predefined) {
            (Some(repeat), Some(predefined)) if predefined < repeat => {
                Some((Mode::Predefined, predefined))
            }
            (Some(repeat), _) => Some((Mode::Repeat, repeat)),
            (None, Some(predefined)) => Some((Mode::Predefined, predefined)),
            (None, None) => None,
        };
        if total <= SMALL_SEQUENCE_COUNT
            && let Some((mode, _)) = best_reused
        {
            return self.apply_reused(index, mode);
        }
        let table_log = fse::optimal_table_log(kind.table_log_max(), total, max_symbol);
        let mut norm = [0_i16; MATCH_LENGTH_BASELINES.len()];
        fse::normalize(
            &mut norm,
            table_log,
            counts,
            total,
            max_symbol,
            total >= LOW_PROBABILITY_FROM,
        );
        self.description.clear();
        fse::write_description(&mut self.description, &norm, max_symbol, table_log);
        let compressed = fse::cost_bits(counts, max_symbol, &norm, table_log)
            .expect("a distribution covers its own symbols")
            + ((self.description.len() as u64) << 19);
        match best_reused {
            Some((mode, cost)) if cost <= compressed => self.apply_reused(index, mode),
            _ => {
                out.extend_from_slice(&self.description);
                self.tables[index].build(&norm, max_symbol, table_log, &mut self.spread);
                self.pending[index] = Some(Table::Compressed {
                    norm,
                    max_symbol,
                    table_log,
                });
                self.built[index] = Built::Pending;
                Mode::Compressed
            }
        }
    }

    fn apply_reused(&mut self, index: usize, mode: Mode) -> Mode {
        match mode {
            Mode::Repeat => {
                match self.committed[index] {
                    Some(Table::Compressed {
                        norm,
                        max_symbol,
                        table_log,
                    }) => {
                        if self.built[index] != Built::Committed {
                            self.tables[index].build(
                                &norm,
                                max_symbol,
                                table_log,
                                &mut self.spread,
                            );
                            self.built[index] = Built::Committed;
                        }
                    }
                    _ => {
                        self.built[index] = Built::Predefined;
                    }
                }
                Mode::Repeat
            }
            Mode::Predefined => {
                self.built[index] = Built::Predefined;
                self.pending[index] = Some(Table::Predefined);
                Mode::Predefined
            }
            other => other,
        }
    }

    fn encode(&mut self, out: &mut Vec<u8>, sequences: &[Sequence]) {
        let [literal_codes, offset_codes, match_codes] = &self.codes;
        let predefined = predefined_ctables();
        let literal_table = if self.built[0] == Built::Predefined {
            &predefined[0]
        } else {
            &self.tables[0]
        };
        let offset_table = if self.built[1] == Built::Predefined {
            &predefined[1]
        } else {
            &self.tables[1]
        };
        let match_table = if self.built[2] == Built::Predefined {
            &predefined[2]
        } else {
            &self.tables[2]
        };
        let last = sequences.len() - 1;
        let literal_head = &literal_codes[..last];
        let offset_head = &offset_codes[..last];
        let match_head = &match_codes[..last];
        let seq_head = &sequences[..last];
        let mut bits = BitWriter::new(out, &mut self.bit_buf);
        let mut match_state = CState::new(match_table, match_codes[last]);
        let mut offset_state = CState::new(offset_table, offset_codes[last]);
        let mut literal_state = CState::new(literal_table, literal_codes[last]);
        add_extra(
            &mut bits,
            &sequences[last],
            literal_codes[last],
            offset_codes[last],
            match_codes[last],
        );
        bits.flush();
        for index in (0..last).rev() {
            let (literal_code, offset_code, match_code) = (
                literal_head[index],
                offset_head[index],
                match_head[index],
            );
            let sequence = &seq_head[index];
            offset_state.encode_unflushed(&mut bits, offset_table, offset_code);
            match_state.encode_unflushed(&mut bits, match_table, match_code);
            literal_state.encode_unflushed(&mut bits, literal_table, literal_code);
            let literal = usize::from(literal_code) & 63;
            let matched = usize::from(match_code) & 63;
            let literal_bits = u32::from(LL_EXTRA_BITS_64[literal]);
            let match_bits = u32::from(ML_EXTRA_BITS_64[matched]);
            let offset_bits = u32::from(offset_code);
            let extra_bits = literal_bits + match_bits + offset_bits;
            if extra_bits >= EXTRA_BITS_AFTER_STATES {
                bits.flush();
            }
            bits.add_clean(
                u64::from(sequence.literal_length - LL_BASELINES_64[literal])
                    | (u64::from(sequence.match_length - ML_BASELINES_64[matched]) << literal_bits),
                literal_bits + match_bits,
            );
            if extra_bits > EXTRA_BITS_AFTER_FLUSH {
                bits.flush();
            }
            bits.add_clean(
                u64::from(sequence.offset_base - (1 << offset_code)),
                offset_bits,
            );
            bits.flush();
        }
        match_state.flush(&mut bits, match_table);
        offset_state.flush(&mut bits, offset_table);
        literal_state.flush(&mut bits, literal_table);
        bits.close();
    }
}

#[inline]
fn add_extra(
    bits: &mut BitWriter<'_>,
    sequence: &Sequence,
    literal_code: u8,
    offset_code: u8,
    match_code: u8,
) {
    let literal_code = usize::from(literal_code) & 63;
    let match_code = usize::from(match_code) & 63;
    let literal_bits = u32::from(LL_EXTRA_BITS_64[literal_code]);
    let match_bits = u32::from(ML_EXTRA_BITS_64[match_code]);
    let literal_extra = u64::from(sequence.literal_length - LL_BASELINES_64[literal_code]);
    let match_extra = u64::from(sequence.match_length - ML_BASELINES_64[match_code]);
    bits.add(
        literal_extra | (match_extra << literal_bits),
        literal_bits + match_bits,
    );
    bits.add(
        u64::from(sequence.offset_base - (1 << offset_code)),
        u32::from(offset_code),
    );
}
