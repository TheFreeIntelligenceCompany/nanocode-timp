use nanocode_digest::xxh64;
use nanocode_durability_core::StoreError;
use nanocode_sync::AtomMap;

use crate::dictionary;
use crate::sql::invalid;
use crate::wire::{
    CHECK_BYTES, Decoded, Kind, UnwrappedGate, WireError, decode_plain, flags_kind, put_var,
    record_plain, rewrap_compressed_gate, rewrap_plain_gate, take_var, unwrap_compressed_gate,
    unwrap_compressed_gate_known, unwrap_plain_gate,
};

pub(crate) const DELTA_MARK: u8 = 0x44;
pub(crate) const DELTA_WINDOW_MARK: u8 = 0x45;
pub(crate) const DELTA_WINDOW_MAX: usize = 64 * 1024;
const DELTA_LEVEL: i32 = 4;

pub const KEYFRAME_EVERY: u64 = 128;
const FAST_DELTA_MAX: usize = 240;

const CHAIN_MAX: u64 = KEYFRAME_EVERY - 1;

#[must_use]
pub(crate) const fn is_delta(body: &[u8]) -> bool {
    matches!(body.first(), Some(&DELTA_MARK | &DELTA_WINDOW_MARK))
}

#[derive(Clone, Default)]
pub(crate) struct Window {
    seq: u64,
    last_len: usize,
    buf: Vec<u8>,
}

pub(crate) type Windows = AtomMap<u64, Window>;

pub(crate) fn encode_next(
    windows: &Windows,
    session_key: u64,
    seq: u64,
    whole: bool,
    record: &[u8],
    known_plain: Option<(u8, &[u8])>,
) -> Delta {
    let held = if whole { None } else { windows.get(&session_key) };
    let previous = held
        .as_ref()
        .filter(|window| window.seq.checked_add(1) == Some(seq))
        .map(|window| {
            let tail = &window.buf[window.buf.len().saturating_sub(window.last_len)..];
            (tail, &window.buf[..])
        });
    encode(session_key, record, known_plain, previous)
}

pub(crate) fn remember(windows: &Windows, session_key: u64, seq: u64, chained: bool, plain: &[u8]) {
    if !windows.contains_key(&session_key) {
        if !chained {
            let mut window = Window::default();
            window.buf.reserve_exact(plain.len().min(DELTA_WINDOW_MAX));
            push_window(&mut window.buf, plain);
            window.seq = seq;
            window.last_len = plain.len().min(DELTA_WINDOW_MAX);
            windows.insert(session_key, window);
        }
        return;
    }
    windows.update(|map| {
        let Some(window) = map.get_mut(&session_key) else {
            return;
        };
        if chained && window.seq.checked_add(1) != Some(seq) {
            map.remove(&session_key);
            return;
        }
        if !chained {
            window.buf.clear();
        }
        let want = (window.buf.len() + plain.len()).min(DELTA_WINDOW_MAX);
        if window.buf.capacity() < want {
            let more = want - window.buf.len();
            window.buf.reserve_exact(more);
        }
        push_window(&mut window.buf, plain);
        window.seq = seq;
        window.last_len = plain.len().min(DELTA_WINDOW_MAX);
    });
}

fn push_window(window: &mut Vec<u8>, plain: &[u8]) {
    if plain.len() >= DELTA_WINDOW_MAX {
        window.clear();
        window.extend_from_slice(&plain[plain.len() - DELTA_WINDOW_MAX..]);
        return;
    }
    let overflow = (window.len() + plain.len()).saturating_sub(DELTA_WINDOW_MAX);
    if overflow > 0 {
        window.drain(..overflow);
    }
    window.extend_from_slice(plain);
}

#[must_use]
pub(crate) const fn keyframe_floor(seq: u64) -> u64 {
    if seq == 0 {
        0
    } else {
        seq - (seq - 1) % KEYFRAME_EVERY
    }
}

#[must_use]
pub(crate) const fn keyframed(seq: u64) -> bool {
    seq % KEYFRAME_EVERY == 1
}

std::thread_local! {
    static DICT_SCRATCH: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

fn joined(dictionary: u64, previous: &[u8]) -> Result<Vec<u8>, WireError> {
    let dictionary = dictionary::shipped(dictionary).ok_or(WireError::Dictionary(dictionary))?;
    Ok([dictionary.bytes(), previous].concat())
}

fn with_joined<T>(
    dictionary: u64,
    previous: &[u8],
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T, WireError> {
    let dictionary = dictionary::shipped(dictionary).ok_or(WireError::Dictionary(dictionary))?;
    Ok(DICT_SCRATCH.with(|cell| {
        let mut buf = cell.take();
        buf.clear();
        buf.reserve(dictionary.bytes().len() + previous.len());
        buf.extend_from_slice(dictionary.bytes());
        buf.extend_from_slice(previous);
        let out = f(&buf);
        if buf.capacity() <= 256 * 1024 {
            cell.set(buf);
        }
        out
    }))
}

fn plain_check(session_key: u64, plain: &[u8]) -> u64 {
    xxh64(plain, session_key.rotate_left(17))
}

pub struct PlainGate {
    session_key: u64,
    gate: UnwrappedGate,
    check: [u8; CHECK_BYTES],
    len: u64,
}

impl PlainGate {
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn plain(&self) -> &[u8] {
        &self.gate.plain
    }

    pub fn decoded(&self) -> Result<Decoded, WireError> {
        decode_plain(
            self.gate.version,
            self.gate.flags,
            self.gate.epoch,
            self.gate.seq,
            self.gate.turn,
            self.gate.dictionary,
            &self.gate.plain,
        )
    }

    pub fn record(&self) -> Result<Vec<u8>, StoreError> {
        let record = if self.gate.level == 0 {
            rewrap_plain_gate(self.session_key, &self.gate)
        } else {
            rewrap_compressed_gate(self.session_key, &self.gate).map_err(|error| {
                invalid(format!(
                    "delta gate {} does not rebuild: {error}",
                    self.gate.seq
                ))
            })?
        };
        if record[record.len() - CHECK_BYTES..] != self.check || record.len() as u64 != self.len {
            return Err(invalid(format!(
                "delta gate {} rebuilds a record that fails its check",
                self.gate.seq
            )));
        }
        Ok(record)
    }
}

pub struct Delta {
    pub row: Option<Vec<u8>>,
    pub plain: Option<Vec<u8>>,
}

pub fn encode(
    session_key: u64,
    record: &[u8],
    known_plain: Option<(u8, &[u8])>,
    previous: Option<(&[u8], &[u8])>,
) -> Delta {
    let Some((last_plain, window)) = previous else {
        return Delta {
            row: None,
            plain: known_plain
                .map(|(_, p)| p.to_vec())
                .or_else(|| record_plain(session_key, record)),
        };
    };
    let Some(gate) = known_plain
        .and_then(|(level, plain)| unwrap_compressed_gate_known(record, level, plain))
        .or_else(|| unwrap_compressed_gate(session_key, record))
        .or_else(|| unwrap_plain_gate(session_key, record))
    else {
        return Delta {
            row: None,
            plain: known_plain
                .map(|(_, p)| p.to_vec())
                .or_else(|| record_plain(session_key, record)),
        };
    };
    if crate::sim::sections_verified() {
        assert!(
            !keyframed(gate.seq),
            "gates_delta_keyframe: gate {} is offered as a delta where a whole record belongs",
            gate.seq
        );
        assert!(
            flags_kind(gate.flags) != Some(Kind::Compaction),
            "gates_delta_compaction: compaction gate {} is offered as a delta",
            gate.seq
        );
    }
    let use_window = crate::formats::gate_delta_default()
        >= Some(crate::formats::GATE_DELTA_WINDOW_VERSION);
    let build_row = |mark: u8, frame: Vec<u8>| -> Vec<u8> {
        let mut row = Vec::with_capacity(frame.len() + 56);
        row.extend_from_slice(&[mark, gate.version, gate.flags, gate.level]);
        put_var(&mut row, gate.epoch);
        put_var(&mut row, gate.seq);
        put_var(&mut row, gate.turn);
        put_var(&mut row, gate.dictionary);
        put_var(&mut row, gate.plain.len() as u64);
        put_var(&mut row, record.len() as u64);
        put_var(&mut row, frame.len() as u64);
        row.extend_from_slice(&frame);
        row.extend_from_slice(&plain_check(session_key, &gate.plain).to_le_bytes());
        row.extend_from_slice(&record[record.len() - CHECK_BYTES..]);
        row
    };
    // Fast path: compress against only the previous gate at level 1 (~6 us).
    // If it already compresses to <= FAST_DELTA_MAX bytes (repetitive sessions),
    // skip priming the 64 KiB rolling window completely!
    let fast = with_joined(gate.dictionary, last_plain, |dictionary| {
        nanocode_zstd::compress_with_dictionary(&gate.plain, dictionary, 1)
    })
        .ok()
        .and_then(Result::ok)
        .map(|frame| build_row(DELTA_MARK, frame))
        .filter(|row| row.len() < record.len());
    let (row, used_dict) = if fast.as_ref().is_some_and(|r| r.len() <= FAST_DELTA_MAX) {
        (fast, last_plain)
    } else if use_window && window.len() > last_plain.len() {
        let deep = with_joined(gate.dictionary, window, |dictionary| {
            nanocode_zstd::compress_with_dictionary(&gate.plain, dictionary, DELTA_LEVEL)
        })
        .ok()
        .and_then(Result::ok)
        .map(|frame| build_row(DELTA_WINDOW_MARK, frame))
        .filter(|row| row.len() < record.len());
        match (deep, fast) {
            (Some(d), Some(f)) if d.len() < f.len() => (Some(d), window),
            (Some(d), None) => (Some(d), window),
            (_, f) => (f, last_plain),
        }
    } else {
        (fast, last_plain)
    };
    if crate::sim::sections_verified()
        && let Some(row) = &row
    {
        refuses_stale(session_key, record, row, used_dict, &gate.plain);
    }
    Delta {
        row,
        plain: Some(gate.plain),
    }
}

fn refuses_stale(session_key: u64, record: &[u8], row: &[u8], previous: &[u8], plain: &[u8]) {
    let rebuilt = decode(session_key, row, previous)
        .ok()
        .and_then(|gate| gate.record().ok());
    assert_eq!(
        rebuilt.as_deref(),
        Some(record),
        "gates_delta_roundtrip: a delta gate row rebuilds its record"
    );
    let stale: Vec<u8> = previous.iter().map(|byte| !byte).collect();
    if let Ok(misread) = decode(session_key, row, &stale) {
        assert_eq!(
            misread.plain(),
            plain,
            "gates_delta_check_skipped: a delta gate row read against another predecessor rebuilds other bytes"
        );
    }
}

pub(crate) fn decode(
    session_key: u64,
    row: &[u8],
    previous: &[u8],
) -> Result<PlainGate, WireError> {
    let [mark, version, flags, level] = row
        .get(..4)
        .and_then(|head| <[u8; 4]>::try_from(head).ok())
        .ok_or(WireError::Truncated)?;
    if mark != DELTA_MARK && mark != DELTA_WINDOW_MARK {
        return Err(WireError::Tag {
            what: "delta gate row",
            byte: mark,
        });
    }
    let mut at = 4;
    let mut var = || take_var(row, &mut at).ok_or(WireError::Truncated);
    let epoch = var()?;
    let seq = var()?;
    let turn = var()?;
    let dictionary = var()?;
    let plain_len = var()?;
    let len = var()?;
    let frame_len = usize::try_from(var()?).map_err(|_| WireError::Truncated)?;
    let end = at.checked_add(frame_len).ok_or(WireError::Truncated)?;
    let frame = row.get(at..end).ok_or(WireError::Truncated)?;
    let checks = row.get(end..).ok_or(WireError::Truncated)?;
    if checks.len() != 2 * CHECK_BYTES {
        return Err(WireError::Trailing(checks.len()));
    }
    let plain = dictionary::decompress_bytes(
        frame,
        std::borrow::Cow::Owned(joined(dictionary, previous)?),
        Some(plain_len),
    )?;
    let mut stored = [0; CHECK_BYTES];
    stored.copy_from_slice(&checks[..CHECK_BYTES]);
    let stored = u64::from_le_bytes(stored);
    let computed = plain_check(session_key, &plain);
    if stored != computed && !crate::sim::mutated(crate::sim::Mutation::DeltaCheckSkipped) {
        return Err(WireError::Checksum { stored, computed });
    }
    let mut check = [0; CHECK_BYTES];
    check.copy_from_slice(&checks[CHECK_BYTES..]);
    Ok(PlainGate {
        session_key,
        gate: UnwrappedGate {
            version,
            flags,
            level,
            epoch,
            seq,
            turn,
            dictionary,
            plain,
        },
        check,
        len,
    })
}

#[must_use]
pub fn rebuild_gate_rows(
    session_key: u64,
    rows: &[(u64, &[u8])],
) -> Vec<Result<Vec<u8>, StoreError>> {
    let mut undelta = Undelta::new(session_key);
    rows.iter()
        .map(|(seq, body)| match undelta.gate(*seq, body)? {
            Undone::Record(record) => Ok(record.to_vec()),
            Undone::Plain(gate) => gate.record(),
        })
        .collect()
}

pub(crate) enum Undone<'a> {
    Record(&'a [u8]),
    Plain(&'a PlainGate),
}

enum Previous {
    None,
    Record(Vec<u8>),
    Plain(PlainGate),
}

pub(crate) struct Undelta {
    session_key: u64,
    previous: Previous,
    window: Vec<u8>,
    seq: u64,
    chain: u64,
    orphan: bool,
}

impl Undelta {
    pub(crate) const fn new(session_key: u64) -> Self {
        Self {
            session_key,
            previous: Previous::None,
            window: Vec::new(),
            seq: 0,
            chain: 0,
            orphan: false,
        }
    }

    pub(crate) const fn orphaned(&self) -> bool {
        self.orphan
    }

    pub(crate) fn gate<'s, 'b: 's>(
        &'s mut self,
        seq: u64,
        body: &'b [u8],
    ) -> Result<Undone<'s>, StoreError> {
        if !is_delta(body) {
            match &mut self.previous {
                Previous::Record(held) => {
                    held.clear();
                    held.extend_from_slice(body);
                }
                previous => *previous = Previous::Record(body.to_vec()),
            }
            self.window.clear();
            self.seq = seq;
            self.chain = 0;
            return Ok(Undone::Record(body));
        }
        let follows = self.seq.checked_add(1) == Some(seq);
        let windowed = body.first() == Some(&DELTA_WINDOW_MARK);
        let decoded = match &self.previous {
            Previous::Record(record) if follows => {
                let previous = record_plain(self.session_key, record).ok_or_else(|| {
                    invalid(format!(
                        "delta gate {seq} follows a gate that does not read as a record"
                    ))
                })?;
                self.window.clear();
                push_window(&mut self.window, &previous);
                let dict = if windowed { &self.window[..] } else { &previous[..] };
                decode(self.session_key, body, dict)
            }
            Previous::Plain(previous) if follows => {
                let dict = if windowed { &self.window[..] } else { previous.plain() };
                decode(self.session_key, body, dict)
            }
            _ => {
                self.orphan = matches!(self.previous, Previous::None);
                return Err(invalid(format!(
                    "delta gate {seq} arrived without its predecessor"
                )));
            }
        }
        .map_err(|error| invalid(format!("delta gate {seq} does not decode: {error}")))?;
        self.chain += 1;
        if crate::sim::sections_verified() {
            assert!(
                !keyframed(seq),
                "gates_delta_keyframe: gate {seq} is stored as a delta where a whole record belongs"
            );
            assert!(
                self.chain <= CHAIN_MAX,
                "gates_delta_chain: delta gate {seq} is {} deltas from its keyframe",
                self.chain
            );
            assert!(
                flags_kind(decoded.gate.flags) != Some(Kind::Compaction),
                "gates_delta_compaction: compaction gate {seq} is stored as a delta"
            );
        }
        push_window(&mut self.window, decoded.plain());
        self.previous = Previous::Plain(decoded);
        self.seq = seq;
        let Previous::Plain(gate) = &self.previous else {
            unreachable!("a decoded delta gate is held as the previous gate")
        };
        Ok(Undone::Plain(gate))
    }
}
