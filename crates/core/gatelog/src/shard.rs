use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use nanocode_durability_core::{
    Migration, Schema, Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, SqlSink, StoreError,
    StoreFuture, migrate_format,
};
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::{Atom, Notify, OrdMap, OrdSet, Vector};

use crate::dictionary::{self, Dictionary, LEVEL_MAX, Level};
use crate::formats::SHARD_FAMILY;
use crate::sim::{self, Mutation};
use crate::sql::{Rows, invalid, present, signed, unsigned};
use crate::sqlite::{SnapshotKeys, SnapshotSql, blob, int, snapshot_row};
use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Session, SnapshotRows, SnapshotSink,
    Tip, check, snapshot_key, snapshot_rows_range,
};
use crate::wire::{
    Encoded, GateChunks, HASH_BYTES, Hash, Kind, UnwrappedGate, pack_chunks, put_var,
    rewrap_chunks, rewrap_compressed_gate, take_var, unpack_chunks, unwrap_chunks,
    unwrap_compressed_gate, var_len,
};

macro_rules! shard_table {
    ($create:literal, $n:literal) => {
        concat!(
            $create,
            " mws_shard_",
            $n,
            " (id INTEGER PRIMARY KEY, body BLOB NOT NULL, dir TEXT NOT NULL, tips BLOB)"
        )
    };
}

macro_rules! spill_table {
    ($create:literal, $n:literal) => {
        concat!(
            $create,
            " mws_shard_spill_",
            $n,
            " (row INTEGER NOT NULL, session INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (row, session, piece)) WITHOUT ROWID"
        )
    };
}

const SCHEMA_V1: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_shard (id INTEGER PRIMARY KEY, body BLOB NOT NULL, dir TEXT NOT NULL, tips BLOB)",
    "CREATE TABLE IF NOT EXISTS mws_shard_session (session INTEGER PRIMARY KEY, id TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_shard_spill (row INTEGER NOT NULL, session INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (row, session, piece)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BLOB PRIMARY KEY, body BLOB NOT NULL) WITHOUT ROWID",
];

const SCHEMA: &[&str] = &[
    "DROP TABLE IF EXISTS mws_shard",
    "DROP TABLE IF EXISTS mws_shard_spill",
    "CREATE TABLE IF NOT EXISTS mws_shard_segment (seg INTEGER PRIMARY KEY, first INTEGER NOT NULL, opened INTEGER NOT NULL, state INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_shard_pack (first INTEGER PRIMARY KEY, last INTEGER NOT NULL, seg INTEGER NOT NULL, name TEXT NOT NULL, at INTEGER NOT NULL, length INTEGER NOT NULL)",
    shard_table!("CREATE TABLE IF NOT EXISTS", "1"),
    spill_table!("CREATE TABLE IF NOT EXISTS", "1"),
];

const MIGRATIONS: [Migration; 2] = [
    Migration {
        statements: [SCHEMA_V1, &[]],
        adopt: None,
    },
    Migration {
        statements: [SCHEMA, &[]],
        adopt: None,
    },
];

macro_rules! walk {
    ($n:literal) => {
        concat!(
            "WITH RECURSIVE w(id) AS (SELECT CAST(?2 AS INTEGER) UNION ALL SELECT json_extract(s.dir, ?1 || '[0]') FROM w JOIN mws_shard_",
            $n,
            " s ON s.id = w.id WHERE json_extract(s.dir, ?1 || '[1]') > CAST(?3 AS INTEGER)) "
        )
    };
}

macro_rules! table {
    ($n:literal, $oo:literal, $oc:literal, $io:literal, $ic:literal) => {
        Table {
            chunked: concat!(
                walk!($n),
                "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ",
                $oo,
                "substr(s.body, json_extract(s.dir, ?1 || '[6]'), json_extract(s.dir, ?1 || '[7]'))",
                $oc,
                " FROM mws_shard_",
                $n,
                " s WHERE s.id IN (SELECT id FROM w) AND json_extract(s.dir, ?1 || '[6]') > 0 AND json_extract(s.dir, ?1 || '[1]') IN (SELECT value FROM json_each(?4)) ORDER BY s.id"
            ),
            clear_shard: concat!("DELETE FROM mws_shard_", $n),
            clear_spill: concat!("DELETE FROM mws_shard_spill_", $n),
            create_shard: shard_table!("CREATE TABLE", $n),
            create_spill: spill_table!("CREATE TABLE", $n),
            drop_shard: concat!("DROP TABLE mws_shard_", $n),
            drop_spill: concat!("DROP TABLE mws_shard_spill_", $n),
            flush: concat!(
                "INSERT INTO mws_shard_",
                $n,
                " (id, body, dir, tips) VALUES (CAST(?1 AS INTEGER), ",
                $io,
                "?2",
                $ic,
                ", ?3, nullif(",
                $io,
                "?4",
                $ic,
                ", x''))"
            ),
            frames: concat!(
                "SELECT CAST(s.id AS TEXT), j.key, CAST(json_extract(j.value, '$[1]') AS TEXT), CAST(json_extract(j.value, '$[2]') AS TEXT), CAST(json_extract(j.value, '$[3]') AS TEXT) FROM mws_shard_",
                $n,
                " s, json_each(s.dir) j WHERE s.id > (SELECT coalesce(max(id), 0) FROM mws_shard_",
                $n,
                ") - CAST(?1 AS INTEGER) ORDER BY s.id"
            ),
            indexed: concat!(
                "SELECT ",
                $oo,
                "substr(s.body, json_extract(j.value, '$[1]'), json_extract(j.value, '$[2]'))",
                $oc,
                " FROM json_each(?1) j JOIN mws_shard_",
                $n,
                " s ON s.id = json_extract(j.value, '$[0]') ORDER BY j.key"
            ),
            last: concat!("SELECT CAST(coalesce(max(id), 0) AS TEXT) FROM mws_shard_", $n),
            live: concat!(
                walk!($n),
                "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ",
                $oo,
                "substr(s.body, json_extract(s.dir, ?1 || '[4]'), json_extract(s.dir, ?1 || '[5]'))",
                $oc,
                ", CAST(s.id AS TEXT), CAST(json_extract(s.dir, ?1 || '[4]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[5]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[0]') AS TEXT) FROM mws_shard_",
                $n,
                " s WHERE s.id IN (SELECT id FROM w) ORDER BY s.id"
            ),
            bound: concat!(
                "WITH c AS (SELECT s.id AS id, sum(length(s.body) + coalesce((SELECT sum(length(p.body)) FROM mws_shard_spill_",
                $n,
                " p WHERE p.row = s.id), 0)) OVER (ORDER BY s.id) AS run FROM mws_shard_",
                $n,
                " s WHERE s.id > CAST(?1 AS INTEGER)) SELECT CAST(id AS TEXT) FROM c WHERE run >= CAST(?2 AS INTEGER) OR id = (SELECT max(id) FROM c) ORDER BY id LIMIT 1"
            ),
            packed: concat!(
                "SELECT j.key, CAST(json_extract(j.value, '$[1]') AS TEXT), CAST(json_extract(j.value, '$[0]') AS TEXT), CAST(s.id AS TEXT), ",
                $oo,
                "substr(s.body, json_extract(j.value, '$[4]'), json_extract(j.value, '$[5]'))",
                $oc,
                ", ",
                $oo,
                "substr(s.body, json_extract(j.value, '$[6]'), json_extract(j.value, '$[7]'))",
                $oc,
                ", CAST(json_extract(j.value, '$[6]') AS TEXT), CAST(json_extract(j.value, '$[7]') AS TEXT) FROM mws_shard_",
                $n,
                " s, json_each(s.dir) j WHERE s.id > CAST(?1 AS INTEGER) AND s.id <= CAST(?2 AS INTEGER) ORDER BY s.id"
            ),
            pieces: concat!(
                "SELECT CAST(row AS TEXT), CAST(session AS TEXT), ",
                $oo,
                "body",
                $oc,
                " FROM mws_shard_spill_",
                $n,
                " WHERE row > CAST(?1 AS INTEGER) AND row <= CAST(?2 AS INTEGER) ORDER BY session, row, piece"
            ),
            spill: concat!(
                "INSERT INTO mws_shard_spill_",
                $n,
                " (row, session, piece, body) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), ",
                $io,
                "?4",
                $ic,
                ")"
            ),
            spilled: concat!(
                walk!($n),
                "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ",
                $oo,
                "p.body",
                $oc,
                " FROM mws_shard_",
                $n,
                " s JOIN mws_shard_spill_",
                $n,
                " p ON p.row = s.id AND p.session = CAST(?5 AS INTEGER) WHERE s.id IN (SELECT id FROM w) AND json_extract(s.dir, ?1 || '[6]') = 0 AND json_extract(s.dir, ?1 || '[1]') IN (SELECT value FROM json_each(?4)) ORDER BY s.id, p.piece"
            ),
            steps: concat!(
                walk!($n),
                "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[0]') AS TEXT) FROM mws_shard_",
                $n,
                " s WHERE s.id IN (SELECT id FROM w) ORDER BY s.id LIMIT 1"
            ),
            tips: concat!(
                "SELECT CAST(id AS TEXT), ",
                $oo,
                "tips",
                $oc,
                " FROM mws_shard_",
                $n,
                " WHERE id > (SELECT coalesce(max(id), 0) FROM mws_shard_",
                $n,
                ") - CAST(?1 AS INTEGER) AND tips IS NOT NULL ORDER BY id DESC LIMIT 1"
            ),
        }
    };
}

const ENROL: &str = "INSERT INTO mws_shard_session (session, id) VALUES (CAST(?1 AS INTEGER), ?2) ON CONFLICT (session) DO NOTHING";

const SESSION: &str = "SELECT id FROM mws_shard_session WHERE session = CAST(?1 AS INTEGER)";

const SEGMENTS: &str = "SELECT CAST(seg AS TEXT), CAST(first AS TEXT), CAST(state AS TEXT) FROM mws_shard_segment ORDER BY seg";

const FIRST_SEGMENT: &str = "INSERT INTO mws_shard_segment (seg, first, opened, state) VALUES (1, 1, CAST(?1 AS INTEGER), 0) ON CONFLICT (seg) DO NOTHING";

const OPEN_SEGMENT: &str = "INSERT INTO mws_shard_segment (seg, first, opened, state) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), 0)";

const PACKED: &str =
    "UPDATE mws_shard_segment SET state = 1 WHERE seg = CAST(?1 AS INTEGER) AND state = 0";

const EXPIRED: &str = "UPDATE mws_shard_segment SET state = 2 WHERE seg = CAST(?1 AS INTEGER)";

const PUT_PACK: &str = "INSERT INTO mws_shard_pack (first, last, seg, name, at, length) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), ?4, CAST(?5 AS INTEGER), CAST(?6 AS INTEGER))";

const PACK: &str = "SELECT name, CAST(at AS TEXT), CAST(length AS TEXT), CAST(last AS TEXT) FROM mws_shard_pack WHERE first <= CAST(?1 AS INTEGER) ORDER BY first DESC LIMIT 1";

const PACKS: &str =
    "SELECT name FROM mws_shard_pack WHERE seg = CAST(?1 AS INTEGER) ORDER BY first";

const FORGET: &str = "DELETE FROM mws_shard_pack WHERE seg = CAST(?1 AS INTEGER)";

struct Table {
    bound: &'static str,
    chunked: &'static str,
    clear_shard: &'static str,
    clear_spill: &'static str,
    create_shard: &'static str,
    create_spill: &'static str,
    drop_shard: &'static str,
    drop_spill: &'static str,
    flush: &'static str,
    frames: &'static str,
    indexed: &'static str,
    last: &'static str,
    live: &'static str,
    packed: &'static str,
    pieces: &'static str,
    spill: &'static str,
    spilled: &'static str,
    steps: &'static str,
    tips: &'static str,
}

struct Statements {
    even: Table,
    odd: Table,
    put_snapshot: &'static str,
    drop_snapshot_row: &'static str,
    drop_snapshot_rows: &'static str,
    snapshot_rows: &'static str,
    put_template: &'static str,
    template: &'static str,
    per_byte: u64,
}

const HEX: Statements = Statements {
    even: table!("0", "hex(", ")", "unhex(", ")"),
    odd: table!("1", "hex(", ")", "unhex(", ")"),
    put_snapshot: "INSERT OR REPLACE INTO mws_template (digest, body) VALUES (unhex(?1), unhex(?2))",
    drop_snapshot_row: "DELETE FROM mws_template WHERE digest = unhex(?1)",
    drop_snapshot_rows: "DELETE FROM mws_template WHERE digest >= unhex(?1) AND digest < unhex(?2)",
    snapshot_rows: "SELECT hex(digest), hex(body) FROM mws_template WHERE digest >= unhex(?1) AND digest < unhex(?2) ORDER BY digest",
    put_template: "INSERT INTO mws_template (digest, body) VALUES (unhex(?1), unhex(?2)) ON CONFLICT (digest) DO NOTHING",
    template: "SELECT hex(body) FROM mws_template WHERE digest = unhex(?1)",
    per_byte: HEX_DIGITS,
};

const RAW: Statements = Statements {
    even: table!("0", "", "", "", ""),
    odd: table!("1", "", "", "", ""),
    put_snapshot: "INSERT OR REPLACE INTO mws_template (digest, body) VALUES (?1, ?2)",
    drop_snapshot_row: "DELETE FROM mws_template WHERE digest = ?1",
    drop_snapshot_rows: "DELETE FROM mws_template WHERE digest >= ?1 AND digest < ?2",
    snapshot_rows: "SELECT digest, body FROM mws_template WHERE digest >= ?1 AND digest < ?2 ORDER BY digest",
    put_template: "INSERT INTO mws_template (digest, body) VALUES (?1, ?2) ON CONFLICT (digest) DO NOTHING",
    template: "SELECT body FROM mws_template WHERE digest = ?1",
    per_byte: 1,
};

const EPOCH: u64 = 1;

const HEX_DIGITS: u64 = 2;

const WORD_BYTES: usize = size_of::<u64>();

const I64_TEXT_MAX: usize = "-9223372036854775808".len();

const DIR_FIELDS: usize = 8;

const DIR_ENTRY_MAX: usize =
    I64_TEXT_MAX + "\"\":[]".len() + DIR_FIELDS * I64_TEXT_MAX + (DIR_FIELDS - 1) + ",".len();

const ROW_FIXED_MAX: usize = I64_TEXT_MAX + "{}".len();

const PACK_SLICE_MAGIC: [u8; 5] = [0x00, b'N', b'C', b'P', 1];
const PACK_GROUP_MAGIC: [u8; 5] = [0x00, b'N', b'C', b'B', 1];
const PACK_GATE_RAW: u8 = 0;
const PACK_GATE_UNWRAPPED: u8 = 1;
const PACK_CHUNKS_EMPTY: u8 = 0;
const PACK_CHUNKS_RAW: u8 = 1;
const PACK_CHUNKS_UNWRAPPED: u8 = 2;
const PACK_GROUP_SLICE_MAX: usize = 8 * 1024;
const PACK_GROUP_BLOCK_MAX: usize = 128 * 1024;
const PACK_MUTATION_NONE: u8 = 0;
const PACK_MUTATION_SKIP_COMPRESS: u8 = 1;
const PACK_MUTATION_CORRUPT_GATE: u8 = 2;
const PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR: u8 = 3;
const PACK_MUTATION_SNAPSHOT_DROPPED: u8 = 4;

static PACK_MUTATION: AtomicU8 = AtomicU8::new(PACK_MUTATION_NONE);

fn pack_mutated(code: u8) -> bool {
    PACK_MUTATION.load(Ordering::Relaxed) == code
}

pub trait PackStore: MaybeSend + MaybeSync {
    fn put<'a>(&'a self, name: &'a str, bytes: &'a [u8])
    -> StoreFuture<'a, Result<(), StoreError>>;

    fn get<'a>(
        &'a self,
        name: &'a str,
        at: u64,
        length: u64,
    ) -> StoreFuture<'a, Result<Vec<u8>, StoreError>>;

    fn delete<'a>(&'a self, name: &'a str) -> StoreFuture<'a, Result<(), StoreError>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardPolicy {
    pub tips_every: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flushed {
    pub bytes: u64,
    pub frames: u64,
    pub rolled: bool,
    pub rows: u64,
    pub spilled: u64,
    pub tips: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spilled {
    pub bytes: u64,
    pub frames: u64,
    pub packs: u64,
    pub slices: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AgentTip {
    check: u64,
    last: u64,
    root: u64,
    row: u64,
}

impl AgentTip {
    const fn head(self) -> Head {
        Head {
            epoch: EPOCH,
            last: self.last,
            root: self.root,
            deferred_base: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Live,
    Packed,
    Expired,
}

impl Stage {
    fn parse(code: i64) -> Result<Self, StoreError> {
        match code {
            0 => Ok(Self::Live),
            1 => Ok(Self::Packed),
            2 => Ok(Self::Expired),
            other => Err(invalid(format!("a shard segment has state {other}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    first: u64,
    stage: Stage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    len: u64,
    off: u64,
    row: u64,
    seg: u64,
}

#[derive(Clone)]
struct Frame {
    check: u64,
    chunks: Arc<[u8]>,
    gate: Arc<[u8]>,
    root: u64,
    seq: u64,
    spilled: bool,
}

#[derive(Clone, Default)]
struct Warm {
    flushing: bool,
    flying: OrdSet<u64>,
    index: OrdMap<u64, Vector<Spot>>,
    last_row: u64,
    pending: OrdMap<u64, Frame>,
    segments: OrdMap<u64, Segment>,
    tips: OrdMap<u64, AgentTip>,
    tips_row: u64,
}

impl Warm {
    fn current(&self) -> Result<(u64, Segment), StoreError> {
        segment_current(&self.segments)
    }
}

#[derive(Clone)]
enum Loaded {
    Cold(u64),
    Warm(Warm),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Landed,
    Lost,
}

#[derive(Clone)]
struct State {
    batch: u64,
    generation: u64,
    layout: u64,
    loaded: Loaded,
    maintaining: bool,
    outcomes: OrdMap<u64, Outcome>,
    rolling: Option<(u64, u64)>,
    waiters: OrdMap<u64, u64>,
}

impl State {
    fn lose(&mut self) {
        let open = self.batch;
        if self.waiters.contains_key(&open) {
            self.outcomes.insert(open, Outcome::Lost);
        }
        self.batch += 1;
        self.generation += 1;
        self.layout += 1;
        self.loaded = Loaded::Cold(self.generation);
    }
}

struct Row {
    body: Vec<u8>,
    dir: String,
    id: u64,
    seg: u64,
    spills: Vec<(u64, Arc<[u8]>)>,
    tips: Vec<u8>,
}

struct Built {
    flushed: Flushed,
    last_row: u64,
    opened: Option<u64>,
    rows: Vec<Row>,
    seg: u64,
    spots: Vec<(u64, Spot, bool)>,
    tips: OrdMap<u64, AgentTip>,
    tips_row: u64,
}

struct Pack {
    at: u64,
    bytes: Vec<u8>,
    first: u64,
    last: u64,
    length: u64,
    name: String,
    slices: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    first: u64,
    key: u64,
    last: u64,
    length: u64,
    offset: u64,
    prev: u64,
}

struct Slice {
    entry: Entry,
    name: String,
}

enum Hop {
    Live { seg: u64, row: u64 },
    Packed(Slice),
}

struct PackFrame<'b> {
    chunks: &'b [u8],
    gate: &'b [u8],
    seq: u64,
}

struct OwnedPackFrame {
    chunks: Vec<u8>,
    gate: Vec<u8>,
    seq: u64,
}

struct SpillFrame {
    chunks: Vec<u8>,
    gate: Vec<u8>,
    prev: u64,
    seq: u64,
}

pub struct ShardGates<H: ?Sized> {
    flushed: Notify,
    host: Arc<H>,
    packs: Arc<dyn PackStore>,
    policy: ShardPolicy,
    rows: Rows,
    state: Atom<State>,
}

impl<H: ?Sized> ShardGates<H> {
    pub const SCHEMA: Schema = Schema {
        component: SHARD_FAMILY,
        migrations: &MIGRATIONS,
    };
}

impl ShardGates<()> {
    pub fn set_pack_mutation(code: u8) {
        PACK_MUTATION.store(code, Ordering::SeqCst);
    }

    pub fn pack_cold_slice(
        session_key: u64,
        first: u64,
        frames: &[(u64, &[u8], &[u8])],
    ) -> Result<Vec<u8>, StoreError> {
        let spill: Vec<SpillFrame> = frames
            .iter()
            .map(|(seq, gate, chunks)| SpillFrame {
                chunks: chunks.to_vec(),
                gate: gate.to_vec(),
                prev: 0,
                seq: *seq,
            })
            .collect();
        if spill.is_empty() {
            return Err(invalid("a cold pack slice must hold at least one frame"));
        }
        if spill[0].seq != first {
            return Err(invalid(format!(
                "cold pack slice starts at {} instead of {first}",
                spill[0].seq
            )));
        }
        let raw_len = raw_slice_len(&spill);
        if !pack_mutated(PACK_MUTATION_SKIP_COMPRESS) {
            let inner = encode_session_inner(session_key, &spill)?;
            let compressed = compress_pack_payload(PACK_SLICE_MAGIC, &inner)?;
            if compressed.len() < raw_len {
                return Ok(compressed);
            }
        }
        let mut out = Vec::with_capacity(raw_len);
        write_raw_slice(&mut out, &spill);
        Ok(out)
    }

    pub fn unpack_cold_slice(
        session_key: u64,
        first: u64,
        last: u64,
        bytes: &[u8],
    ) -> Result<Vec<(u64, Vec<u8>, Vec<u8>)>, StoreError> {
        let entry = Entry {
            first,
            key: session_key,
            last,
            length: bytes.len() as u64,
            offset: 0,
            prev: 0,
        };
        Ok(decode_pack_slice(bytes, &entry)?
            .into_iter()
            .map(|frame| (frame.seq, frame.gate, frame.chunks))
            .collect())
    }

    pub fn pack_cold_segment(
        sessions: &[(u64, u64, Vec<(u64, Vec<u8>, Vec<u8>)>)],
    ) -> Result<(Vec<u8>, u64, u64), StoreError> {
        let mut map: BTreeMap<i64, Vec<SpillFrame>> = BTreeMap::new();
        for (session_key, prev, frames) in sessions {
            let mut list = Vec::with_capacity(frames.len());
            for (at, (seq, gate, chunks)) in frames.iter().enumerate() {
                list.push(SpillFrame {
                    chunks: chunks.clone(),
                    gate: gate.clone(),
                    prev: if at == 0 { *prev } else { 0 },
                    seq: *seq,
                });
            }
            if !list.is_empty() {
                map.insert(signed(*session_key), list);
            }
        }
        let pack = build_pack(String::new(), 1, 1, &map)?;
        Ok((pack.bytes, pack.at, pack.length))
    }

    pub fn unpack_cold_segment_slice(
        pack: &[u8],
        index_at: u64,
        index_len: u64,
        session_key: u64,
    ) -> Result<Vec<(u64, Vec<u8>, Vec<u8>)>, StoreError> {
        let at = usize::try_from(index_at).map_err(|_| invalid("pack index offset overflow"))?;
        let len = usize::try_from(index_len).map_err(|_| invalid("pack index length overflow"))?;
        let end = at
            .checked_add(len)
            .ok_or_else(|| invalid("pack index range overflow"))?;
        let index_bytes = pack
            .get(at..end)
            .ok_or_else(|| invalid("pack index range lies outside pack"))?;
        let entries = decode_index(index_bytes)?;
        let entry = entries
            .into_iter()
            .find(|entry| entry.key == session_key)
            .ok_or_else(|| invalid(format!("pack holds no slice for session {session_key}")))?;
        let off = usize::try_from(entry.offset).map_err(|_| invalid("slice offset overflow"))?;
        let slen = usize::try_from(entry.length).map_err(|_| invalid("slice length overflow"))?;
        let send = off
            .checked_add(slen)
            .ok_or_else(|| invalid("slice range overflow"))?;
        let slice = pack
            .get(off..send)
            .ok_or_else(|| invalid("slice range lies outside pack"))?;
        Ok(decode_pack_slice(slice, &entry)?
            .into_iter()
            .map(|frame| (frame.seq, frame.gate, frame.chunks))
            .collect())
    }
}

fn segment_current(segments: &OrdMap<u64, Segment>) -> Result<(u64, Segment), StoreError> {
    segments
        .get_max()
        .copied()
        .ok_or_else(|| invalid("the shard holds no segment"))
}

fn segment_of(segments: &OrdMap<u64, Segment>, row: u64) -> Result<(u64, Segment), StoreError> {
    segments
        .iter()
        .rev()
        .find(|(_, segment)| segment.first <= row)
        .map(|(seg, segment)| (*seg, *segment))
        .ok_or_else(|| invalid(format!("no shard segment holds row {row}")))
}

fn path(key: u64) -> String {
    format!("$.\"{}\"", signed(key))
}

fn digits(value: u64) -> u64 {
    value.to_string().len() as u64
}

fn encode_tips(tips: &OrdMap<u64, AgentTip>) -> Vec<u8> {
    let mut out = Vec::new();
    put_var(&mut out, tips.len() as u64);
    for (key, tip) in tips.iter() {
        out.extend_from_slice(&key.to_le_bytes());
        put_var(&mut out, tip.last);
        put_var(&mut out, tip.root);
        put_var(&mut out, tip.row);
        out.extend_from_slice(&tip.check.to_le_bytes());
    }
    out
}

fn word(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let end = at.checked_add(WORD_BYTES)?;
    let word = <[u8; WORD_BYTES]>::try_from(bytes.get(*at..end)?).ok()?;
    *at = end;
    Some(u64::from_le_bytes(word))
}

fn decode_tips(bytes: &[u8]) -> Result<OrdMap<u64, AgentTip>, StoreError> {
    let truncated = || invalid("a shard tips cell is truncated");
    let mut at = 0;
    let count = take_var(bytes, &mut at).ok_or_else(truncated)?;
    let mut tips = OrdMap::default();
    for _ in 0..count {
        let key = word(bytes, &mut at).ok_or_else(truncated)?;
        let last = take_var(bytes, &mut at).ok_or_else(truncated)?;
        let root = take_var(bytes, &mut at).ok_or_else(truncated)?;
        let row = take_var(bytes, &mut at).ok_or_else(truncated)?;
        let check = word(bytes, &mut at).ok_or_else(truncated)?;
        tips.insert(
            key,
            AgentTip {
                check,
                last,
                root,
                row,
            },
        );
    }
    if at != bytes.len() {
        return Err(invalid(format!(
            "{} bytes follow a shard tips cell",
            bytes.len() - at
        )));
    }
    Ok(tips)
}

fn encode_index(entries: &[Entry]) -> Vec<u8> {
    let shift = u64::from(sim::mutated(Mutation::PackIndexOffByOne));
    let mut out = Vec::new();
    put_var(&mut out, entries.len() as u64);
    for entry in entries {
        out.extend_from_slice(&entry.key.to_le_bytes());
        put_var(&mut out, entry.offset + shift);
        put_var(&mut out, entry.length);
        put_var(&mut out, entry.first);
        put_var(&mut out, entry.last);
        put_var(&mut out, entry.prev);
    }
    out
}

fn decode_index(bytes: &[u8]) -> Result<Vec<Entry>, StoreError> {
    let truncated = || invalid("a shard pack index is truncated");
    let mut at = 0;
    let count = take_var(bytes, &mut at).ok_or_else(truncated)?;
    let mut entries = Vec::new();
    for _ in 0..count {
        entries.push(Entry {
            key: word(bytes, &mut at).ok_or_else(truncated)?,
            offset: take_var(bytes, &mut at).ok_or_else(truncated)?,
            length: take_var(bytes, &mut at).ok_or_else(truncated)?,
            first: take_var(bytes, &mut at).ok_or_else(truncated)?,
            last: take_var(bytes, &mut at).ok_or_else(truncated)?,
            prev: take_var(bytes, &mut at).ok_or_else(truncated)?,
        });
    }
    if at != bytes.len() {
        return Err(invalid(format!(
            "{} bytes follow a shard pack index",
            bytes.len() - at
        )));
    }
    Ok(entries)
}

fn take_bytes<'b>(bytes: &'b [u8], at: &mut usize) -> Option<&'b [u8]> {
    let len = usize::try_from(take_var(bytes, at)?).ok()?;
    let end = at.checked_add(len)?;
    let taken = bytes.get(*at..end)?;
    *at = end;
    Some(taken)
}

fn take_u8(bytes: &[u8], at: &mut usize) -> Option<u8> {
    let byte = *bytes.get(*at)?;
    *at += 1;
    Some(byte)
}

fn take_slice<'b>(bytes: &'b [u8], at: &mut usize, len: u64) -> Option<&'b [u8]> {
    let len = usize::try_from(len).ok()?;
    let end = at.checked_add(len)?;
    let taken = bytes.get(*at..end)?;
    *at = end;
    Some(taken)
}

fn take_hash(bytes: &[u8], at: &mut usize) -> Option<Hash> {
    let taken = take_slice(bytes, at, HASH_BYTES as u64)?;
    let mut digest = [0_u8; HASH_BYTES];
    digest.copy_from_slice(taken);
    Some(digest)
}

fn pack_frames<'b>(bytes: &'b [u8], entry: &Entry) -> Result<Vec<PackFrame<'b>>, StoreError> {
    let truncated = || invalid("a shard pack slice is truncated");
    let mut at = 0;
    let mut frames = Vec::new();
    let mut expected = entry.first;
    while at < bytes.len() {
        let seq = take_var(bytes, &mut at).ok_or_else(truncated)?;
        if seq != expected {
            return Err(invalid(format!(
                "a shard pack slice skips from {expected} to {seq}"
            )));
        }
        let gate = take_bytes(bytes, &mut at).ok_or_else(truncated)?;
        let chunks = take_bytes(bytes, &mut at).ok_or_else(truncated)?;
        frames.push(PackFrame { chunks, gate, seq });
        expected += 1;
    }
    if expected != entry.last + 1 {
        return Err(invalid(format!(
            "a shard pack slice ends at {} below its last {}",
            expected - 1,
            entry.last
        )));
    }
    Ok(frames)
}

fn raw_slice_len(frames: &[SpillFrame]) -> usize {
    frames
        .iter()
        .map(|frame| {
            var_len(frame.seq)
                + var_len(frame.gate.len() as u64)
                + frame.gate.len()
                + var_len(frame.chunks.len() as u64)
                + frame.chunks.len()
        })
        .sum()
}

fn write_raw_slice(out: &mut Vec<u8>, frames: &[SpillFrame]) {
    for frame in frames {
        put_var(out, frame.seq);
        put_var(out, frame.gate.len() as u64);
        out.extend_from_slice(&frame.gate);
        put_var(out, frame.chunks.len() as u64);
        out.extend_from_slice(&frame.chunks);
    }
}

fn encode_session_inner(session_key: u64, frames: &[SpillFrame]) -> Result<Vec<u8>, StoreError> {
    let Some(head) = frames.first() else {
        return Err(invalid("a cold pack slice holds no frames"));
    };
    let first_seq = head.seq;
    let mut expected = first_seq;
    let mut meta = Vec::with_capacity(frames.len() * 12);
    let mut gate_bodies = Vec::new();
    let mut chunk_bodies = Vec::new();
    let mut prev_epoch = 0_u64;
    let mut prev_turn = 0_u64;
    let mut prev_dict = 0_u64;
    for frame in frames {
        if frame.seq != expected {
            return Err(invalid(format!(
                "a cold pack slice skips from {expected} to {}",
                frame.seq
            )));
        }
        expected += 1;
        if let Some(unwrapped) = unwrap_compressed_gate(session_key, &frame.gate)
            && unwrapped.seq == frame.seq
        {
            meta.push(PACK_GATE_UNWRAPPED);
            meta.push(unwrapped.version);
            meta.push(unwrapped.flags);
            meta.push(unwrapped.level);
            put_var(&mut meta, unwrapped.epoch ^ prev_epoch);
            prev_epoch = unwrapped.epoch;
            put_var(&mut meta, unwrapped.turn.wrapping_sub(prev_turn));
            prev_turn = unwrapped.turn;
            put_var(&mut meta, unwrapped.dictionary ^ prev_dict);
            prev_dict = unwrapped.dictionary;
            put_var(&mut meta, unwrapped.plain.len() as u64);
            gate_bodies.extend_from_slice(&unwrapped.plain);
            if frame.chunks.is_empty() {
                meta.push(PACK_CHUNKS_EMPTY);
            } else if let (Some(dictionary), Some(level)) = (
                dictionary::shipped(unwrapped.dictionary),
                Level::new(i32::from(unwrapped.level)),
            ) && let Some(plain_chunks) = unwrap_chunks(&frame.chunks, dictionary, level)
            {
                meta.push(PACK_CHUNKS_UNWRAPPED);
                put_var(&mut meta, plain_chunks.len() as u64);
                for (digest, plain_chunk) in plain_chunks {
                    meta.extend_from_slice(&digest);
                    put_var(&mut meta, plain_chunk.len() as u64);
                    chunk_bodies.extend_from_slice(&plain_chunk);
                }
            } else {
                meta.push(PACK_CHUNKS_RAW);
                put_var(&mut meta, frame.chunks.len() as u64);
                chunk_bodies.extend_from_slice(&frame.chunks);
            }
        } else {
            meta.push(PACK_GATE_RAW);
            put_var(&mut meta, frame.gate.len() as u64);
            gate_bodies.extend_from_slice(&frame.gate);
            if frame.chunks.is_empty() {
                meta.push(PACK_CHUNKS_EMPTY);
            } else {
                meta.push(PACK_CHUNKS_RAW);
                put_var(&mut meta, frame.chunks.len() as u64);
                chunk_bodies.extend_from_slice(&frame.chunks);
            }
        }
    }
    if pack_mutated(PACK_MUTATION_CORRUPT_GATE) && !gate_bodies.is_empty() {
        gate_bodies[0] ^= 0x01;
    }
    let mut inner = Vec::with_capacity(
        var_len(first_seq)
            + var_len(frames.len() as u64)
            + var_len(meta.len() as u64)
            + var_len(gate_bodies.len() as u64)
            + var_len(chunk_bodies.len() as u64)
            + meta.len()
            + gate_bodies.len()
            + chunk_bodies.len(),
    );
    put_var(&mut inner, first_seq);
    put_var(&mut inner, frames.len() as u64);
    put_var(&mut inner, meta.len() as u64);
    put_var(&mut inner, gate_bodies.len() as u64);
    put_var(&mut inner, chunk_bodies.len() as u64);
    inner.extend_from_slice(&meta);
    inner.extend_from_slice(&gate_bodies);
    inner.extend_from_slice(&chunk_bodies);
    Ok(inner)
}

fn compress_pack_payload(magic: [u8; 5], inner: &[u8]) -> Result<Vec<u8>, StoreError> {
    let level = Level::new(LEVEL_MAX).ok_or_else(|| invalid("invalid zstd level"))?;
    let dictionary = Dictionary::GATELOG_V1;
    let frame = dictionary::compress(inner, dictionary, level)
        .map_err(|error| invalid(error.to_string()))?;
    let mut out = Vec::with_capacity(
        magic.len() + var_len(dictionary.id()) + var_len(inner.len() as u64) + frame.len(),
    );
    out.extend_from_slice(&magic);
    put_var(&mut out, dictionary.id());
    put_var(&mut out, inner.len() as u64);
    out.extend_from_slice(&frame);
    Ok(out)
}

fn decompress_pack_payload(bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
    let truncated = || invalid("a compressed shard pack slice is truncated");
    let mut at = PACK_SLICE_MAGIC.len();
    let dict_id = take_var(bytes, &mut at).ok_or_else(truncated)?;
    let plain_len = take_var(bytes, &mut at).ok_or_else(truncated)?;
    let dictionary = dictionary::shipped(dict_id)
        .ok_or_else(|| invalid(format!("a shard pack names unknown dictionary {dict_id}")))?;
    let frame = bytes.get(at..).ok_or_else(truncated)?;
    let plain = dictionary::decompress(frame, dictionary, Some(plain_len))
        .map_err(|error| invalid(error.to_string()))?;
    if plain.len() as u64 != plain_len {
        return Err(invalid("a compressed shard pack slice length mismatches"));
    }
    Ok(plain)
}

fn decode_session_inner(
    session_key: u64,
    inner: &[u8],
    entry: &Entry,
) -> Result<Vec<OwnedPackFrame>, StoreError> {
    let truncated = || invalid("a compressed shard pack session payload is truncated");
    let mut at = 0;
    let first_seq = take_var(inner, &mut at).ok_or_else(truncated)?;
    let count = take_var(inner, &mut at).ok_or_else(truncated)?;
    let meta_len = take_var(inner, &mut at).ok_or_else(truncated)?;
    let gates_len = take_var(inner, &mut at).ok_or_else(truncated)?;
    let chunks_len = take_var(inner, &mut at).ok_or_else(truncated)?;
    if first_seq != entry.first {
        return Err(invalid(format!(
            "a shard pack slice starts at {first_seq} instead of {}",
            entry.first
        )));
    }
    if first_seq.checked_add(count) != Some(entry.last + 1) {
        return Err(invalid(format!(
            "a shard pack slice covers {count} frames from {first_seq}, not ending at {}",
            entry.last
        )));
    }
    let meta = take_slice(inner, &mut at, meta_len).ok_or_else(truncated)?;
    let gate_bodies = take_slice(inner, &mut at, gates_len).ok_or_else(truncated)?;
    let chunk_bodies = take_slice(inner, &mut at, chunks_len).ok_or_else(truncated)?;
    if at != inner.len() {
        return Err(invalid(
            "trailing bytes follow a compressed shard pack slice",
        ));
    }
    let mut meta_at = 0;
    let mut gate_at = 0;
    let mut chunk_at = 0;
    let mut prev_epoch = 0_u64;
    let mut prev_turn = 0_u64;
    let mut prev_dict = 0_u64;
    let count_usize = usize::try_from(count).map_err(|_| truncated())?;
    let mut frames = Vec::with_capacity(count_usize);
    for offset in 0..count {
        let seq = first_seq + offset;
        let gate_mode = take_u8(meta, &mut meta_at).ok_or_else(truncated)?;
        let (gate, unwrapped_codec) = match gate_mode {
            PACK_GATE_RAW => {
                let len = take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                let raw = take_slice(gate_bodies, &mut gate_at, len).ok_or_else(truncated)?;
                (raw.to_vec(), None)
            }
            PACK_GATE_UNWRAPPED => {
                let version = take_u8(meta, &mut meta_at).ok_or_else(truncated)?;
                let flags = take_u8(meta, &mut meta_at).ok_or_else(truncated)?;
                let level = take_u8(meta, &mut meta_at).ok_or_else(truncated)?;
                let epoch = prev_epoch ^ take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                prev_epoch = epoch;
                let turn =
                    prev_turn.wrapping_add(take_var(meta, &mut meta_at).ok_or_else(truncated)?);
                prev_turn = turn;
                let dictionary = prev_dict ^ take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                prev_dict = dictionary;
                let plain_len = take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                let plain =
                    take_slice(gate_bodies, &mut gate_at, plain_len).ok_or_else(truncated)?;
                let unwrapped = UnwrappedGate {
                    version,
                    flags,
                    level,
                    epoch,
                    seq,
                    turn,
                    dictionary,
                    plain: plain.to_vec(),
                };
                let gate = rewrap_compressed_gate(session_key, &unwrapped)
                    .map_err(|error| invalid(error.to_string()))?;
                (gate, Some((dictionary, level)))
            }
            other => {
                return Err(invalid(format!(
                    "a compressed shard pack slice has gate mode {other}"
                )));
            }
        };
        let chunks_mode = take_u8(meta, &mut meta_at).ok_or_else(truncated)?;
        let chunks = match chunks_mode {
            PACK_CHUNKS_EMPTY => Vec::new(),
            PACK_CHUNKS_RAW => {
                let len = take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                take_slice(chunk_bodies, &mut chunk_at, len)
                    .ok_or_else(truncated)?
                    .to_vec()
            }
            PACK_CHUNKS_UNWRAPPED => {
                let (dict_id, level_byte) = unwrapped_codec.ok_or_else(|| {
                    invalid("unwrapped pack chunks require an unwrapped gate codec")
                })?;
                let dictionary = dictionary::shipped(dict_id)
                    .ok_or_else(|| invalid(format!("unknown chunk dictionary {dict_id}")))?;
                let level = Level::new(i32::from(level_byte))
                    .ok_or_else(|| invalid(format!("unknown chunk zstd level {level_byte}")))?;
                let chunk_count =
                    usize::try_from(take_var(meta, &mut meta_at).ok_or_else(truncated)?)
                        .map_err(|_| truncated())?;
                let mut plain_rows = Vec::with_capacity(chunk_count);
                for _ in 0..chunk_count {
                    let digest = take_hash(meta, &mut meta_at).ok_or_else(truncated)?;
                    let len = take_var(meta, &mut meta_at).ok_or_else(truncated)?;
                    let body =
                        take_slice(chunk_bodies, &mut chunk_at, len).ok_or_else(truncated)?;
                    plain_rows.push((digest, body));
                }
                rewrap_chunks(&plain_rows, dictionary, level)
                    .map_err(|error| invalid(error.to_string()))?
            }
            other => {
                return Err(invalid(format!(
                    "a compressed shard pack slice has chunks mode {other}"
                )));
            }
        };
        frames.push(OwnedPackFrame { chunks, gate, seq });
    }
    if meta_at != meta.len() || gate_at != gate_bodies.len() || chunk_at != chunk_bodies.len() {
        return Err(invalid(
            "trailing bytes follow frames in a compressed shard pack slice",
        ));
    }
    Ok(frames)
}

fn decode_pack_slice(bytes: &[u8], entry: &Entry) -> Result<Vec<OwnedPackFrame>, StoreError> {
    if bytes.first() != Some(&0) {
        return Ok(pack_frames(bytes, entry)?
            .into_iter()
            .map(|frame| OwnedPackFrame {
                chunks: frame.chunks.to_vec(),
                gate: frame.gate.to_vec(),
                seq: frame.seq,
            })
            .collect());
    }
    if bytes.starts_with(&PACK_SLICE_MAGIC) {
        let inner = decompress_pack_payload(bytes)?;
        return decode_session_inner(entry.key, &inner, entry);
    }
    if bytes.starts_with(&PACK_GROUP_MAGIC) {
        let truncated = || invalid("a compressed shard pack group is truncated");
        let group = decompress_pack_payload(bytes)?;
        let mut at = 0;
        let count = take_var(&group, &mut at).ok_or_else(truncated)?;
        let mut found = None;
        for _ in 0..count {
            let key = word(&group, &mut at).ok_or_else(truncated)?;
            let offset = take_var(&group, &mut at).ok_or_else(truncated)?;
            let length = take_var(&group, &mut at).ok_or_else(truncated)?;
            if key == entry.key {
                found = Some((offset, length));
            }
        }
        let body = group.get(at..).ok_or_else(truncated)?;
        let (offset, length) = found.ok_or_else(|| {
            invalid(format!(
                "a compressed shard pack group holds no session {}",
                entry.key
            ))
        })?;
        let start = usize::try_from(offset).map_err(|_| truncated())?;
        let end = start
            .checked_add(usize::try_from(length).map_err(|_| truncated())?)
            .ok_or_else(truncated)?;
        let inner = body.get(start..end).ok_or_else(truncated)?;
        return decode_session_inner(entry.key, inner, entry);
    }
    Err(invalid("a shard pack slice has an unknown header"))
}

fn flush_small_group(
    bytes: &mut Vec<u8>,
    group: &[(u64, u64, u64, u64, usize, Vec<u8>, &[SpillFrame])],
    entries: &mut BTreeMap<i64, Entry>,
) -> Result<(), StoreError> {
    if group.is_empty() {
        return Ok(());
    }
    let raw_sum: usize = group.iter().map(|item| item.4).sum();
    if group.len() == 1 {
        let (key, first, last, prev, raw_len, inner, slice_frames) = &group[0];
        let offset = bytes.len() as u64;
        let compressed = compress_pack_payload(PACK_SLICE_MAGIC, inner)?;
        if compressed.len() < *raw_len {
            bytes.extend_from_slice(&compressed);
        } else {
            write_raw_slice(bytes, slice_frames);
        }
        entries.insert(
            signed(*key),
            Entry {
                first: *first,
                key: *key,
                last: *last,
                length: bytes.len() as u64 - offset,
                offset,
                prev: *prev,
            },
        );
        return Ok(());
    }
    let body_total: usize = group.iter().map(|item| item.5.len()).sum();
    let mut group_inner = Vec::with_capacity(group.len() * 16 + body_total + 8);
    put_var(&mut group_inner, group.len() as u64);
    let mut rel = 0_u64;
    for (key, _, _, _, _, inner, _) in group {
        group_inner.extend_from_slice(&key.to_le_bytes());
        put_var(&mut group_inner, rel);
        put_var(&mut group_inner, inner.len() as u64);
        rel += inner.len() as u64;
    }
    for (_, _, _, _, _, inner, _) in group {
        group_inner.extend_from_slice(inner);
    }
    let compressed = compress_pack_payload(PACK_GROUP_MAGIC, &group_inner)?;
    if compressed.len() < raw_sum {
        let offset = bytes.len() as u64;
        let length = compressed.len() as u64;
        bytes.extend_from_slice(&compressed);
        for (key, first, last, prev, _, _, _) in group {
            entries.insert(
                signed(*key),
                Entry {
                    first: *first,
                    key: *key,
                    last: *last,
                    length,
                    offset,
                    prev: *prev,
                },
            );
        }
    } else {
        for (key, first, last, prev, _, _, slice_frames) in group {
            let offset = bytes.len() as u64;
            write_raw_slice(bytes, slice_frames);
            entries.insert(
                signed(*key),
                Entry {
                    first: *first,
                    key: *key,
                    last: *last,
                    length: bytes.len() as u64 - offset,
                    offset,
                    prev: *prev,
                },
            );
        }
    }
    Ok(())
}

fn build_pack(
    name: String,
    first: u64,
    last: u64,
    frames: &BTreeMap<i64, Vec<SpillFrame>>,
) -> Result<Pack, StoreError> {
    let mut bytes = Vec::new();
    if pack_mutated(PACK_MUTATION_SKIP_COMPRESS) {
        let mut entries = Vec::with_capacity(frames.len());
        for (key, slice_frames) in frames {
            let (Some(head), Some(tail)) = (slice_frames.first(), slice_frames.last()) else {
                continue;
            };
            let offset = bytes.len() as u64;
            write_raw_slice(&mut bytes, slice_frames);
            entries.push(Entry {
                first: head.seq,
                key: unsigned(*key),
                last: tail.seq,
                length: bytes.len() as u64 - offset,
                offset,
                prev: head.prev,
            });
        }
        let at = bytes.len() as u64;
        let index = encode_index(&entries);
        bytes.extend_from_slice(&index);
        return Ok(Pack {
            at,
            bytes,
            first,
            last,
            length: index.len() as u64,
            name,
            slices: entries.len() as u64,
        });
    }
    let mut ordered_entries: BTreeMap<i64, Entry> = BTreeMap::new();
    let mut small_group: Vec<(u64, u64, u64, u64, usize, Vec<u8>, &[SpillFrame])> = Vec::new();
    let mut small_inner_bytes = 0_usize;
    for (raw_key, slice_frames) in frames {
        let (Some(head), Some(tail)) = (slice_frames.first(), slice_frames.last()) else {
            continue;
        };
        let key = unsigned(*raw_key);
        let raw_len = raw_slice_len(slice_frames);
        let inner = encode_session_inner(key, slice_frames)?;
        if frames.len() > 1 && raw_len < PACK_GROUP_SLICE_MAX {
            if !small_group.is_empty() && small_inner_bytes + inner.len() > PACK_GROUP_BLOCK_MAX {
                flush_small_group(&mut bytes, &small_group, &mut ordered_entries)?;
                small_group.clear();
                small_inner_bytes = 0;
            }
            small_inner_bytes += inner.len();
            small_group.push((
                key,
                head.seq,
                tail.seq,
                head.prev,
                raw_len,
                inner,
                slice_frames.as_slice(),
            ));
        } else {
            let offset = bytes.len() as u64;
            let compressed = compress_pack_payload(PACK_SLICE_MAGIC, &inner)?;
            if compressed.len() < raw_len {
                bytes.extend_from_slice(&compressed);
            } else {
                write_raw_slice(&mut bytes, slice_frames);
            }
            ordered_entries.insert(
                *raw_key,
                Entry {
                    first: head.seq,
                    key,
                    last: tail.seq,
                    length: bytes.len() as u64 - offset,
                    offset,
                    prev: head.prev,
                },
            );
        }
    }
    flush_small_group(&mut bytes, &small_group, &mut ordered_entries)?;
    let entries: Vec<Entry> = ordered_entries.into_values().collect();
    let at = bytes.len() as u64;
    let index = encode_index(&entries);
    bytes.extend_from_slice(&index);
    Ok(Pack {
        at,
        bytes,
        first,
        last,
        length: index.len() as u64,
        name,
        slices: entries.len() as u64,
    })
}

impl Row {
    fn open(
        id: u64,
        seg: u64,
        tips: &OrdMap<u64, AgentTip>,
        tips_row: &mut u64,
        every: u64,
        first: bool,
    ) -> Self {
        let due = first || id - *tips_row >= every;
        if due {
            *tips_row = id;
        }
        Self {
            body: Vec::new(),
            dir: String::new(),
            id,
            seg,
            spills: Vec::new(),
            tips: if due { encode_tips(tips) } else { Vec::new() },
        }
    }

    const fn is_empty(&self) -> bool {
        self.dir.is_empty() && self.tips.is_empty()
    }

    const fn bound(&self, per_byte: u64) -> u64 {
        per_byte * (self.body.len() + self.tips.len()) as u64
            + self.dir.len() as u64
            + ROW_FIXED_MAX as u64
    }

    fn entry(&self, key: u64, frame: &Frame, prev: u64) -> String {
        let off = self.body.len() + 1;
        let len = frame.gate.len();
        let (coff, clen) = match (frame.spilled, frame.chunks.len()) {
            (_, 0) => (0, 0),
            (true, clen) => (0, clen),
            (false, clen) => (off + len, clen),
        };
        let separator = if self.dir.is_empty() { "" } else { "," };
        format!(
            "{separator}\"{}\":[{prev},{},{},{},{off},{len},{coff},{clen}]",
            signed(key),
            frame.seq,
            frame.root,
            signed(frame.check)
        )
    }

    fn place(
        &mut self,
        key: u64,
        frame: &Frame,
        entry: &str,
        tips: &mut OrdMap<u64, AgentTip>,
    ) -> Spot {
        let spot = Spot {
            len: frame.gate.len() as u64,
            off: self.body.len() as u64 + 1,
            row: self.id,
            seg: self.seg,
        };
        self.body.extend_from_slice(&frame.gate);
        if frame.spilled {
            self.spills.push((key, Arc::clone(&frame.chunks)));
        } else {
            self.body.extend_from_slice(&frame.chunks);
        }
        self.dir.push_str(entry);
        tips.insert(
            key,
            AgentTip {
                check: frame.check,
                last: frame.seq,
                root: frame.root,
                row: self.id,
            },
        );
        spot
    }

    fn dir(&self) -> String {
        format!("{{{}}}", self.dir)
    }
}

impl<H: Sql + ?Sized> ShardGates<H> {
    pub async fn open(
        host: Arc<H>,
        packs: Arc<dyn PackStore>,
        policy: ShardPolicy,
        opened: u64,
    ) -> Result<Self, StoreError> {
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid("a gate shard runs only on SQLite"));
        }
        migrate_format(host.as_ref(), SHARD_FAMILY, &MIGRATIONS).await?;
        let statements = [SqlQuery {
            sql: FIRST_SEGMENT,
            params: vec![SqlParam::Int(signed(opened))],
        }];
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        host.stream(
            SqlAccess::Write,
            Settle::Durable,
            "mws_shard_open",
            &statements,
            &mut sink,
        )
        .await?;
        let rows = if host.binary_rows() {
            Rows::Binary
        } else {
            Rows::Text
        };
        Ok(Self {
            flushed: Notify::new(),
            host,
            packs,
            policy,
            rows,
            state: Atom::new(State {
                batch: 0,
                generation: 0,
                layout: 0,
                loaded: Loaded::Cold(0),
                maintaining: false,
                outcomes: OrdMap::default(),
                rolling: None,
                waiters: OrdMap::default(),
            }),
        })
    }

    #[must_use]
    pub fn waiting(&self) -> u64 {
        self.state.read(|state| match &state.loaded {
            Loaded::Warm(warm) => warm.pending.len() as u64,
            Loaded::Cold(_) => 0,
        })
    }

    const fn statements(&self) -> &'static Statements {
        match self.rows {
            Rows::Text => &HEX,
            Rows::Binary => &RAW,
        }
    }

    const fn table(&self, seg: u64) -> &'static Table {
        let statements = self.statements();
        if seg.is_multiple_of(2) {
            &statements.even
        } else {
            &statements.odd
        }
    }

    fn layout(&self) -> u64 {
        self.state.read(|state| state.layout)
    }

    async fn stream(
        &self,
        access: SqlAccess,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
        sink: &mut dyn SqlSink,
    ) -> Result<(), StoreError> {
        self.host
            .stream(access, Settle::Durable, operation, statements, sink)
            .await
    }

    async fn segments(&self) -> Result<OrdMap<u64, Segment>, StoreError> {
        let mut segments = OrdMap::default();
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            segments.insert(
                unsigned(int(columns, 0)?),
                Segment {
                    first: unsigned(int(columns, 1)?),
                    stage: Stage::parse(int(columns, 2)?)?,
                },
            );
            Ok(())
        };
        let statements = [SqlQuery {
            sql: SEGMENTS,
            params: Vec::new(),
        }];
        self.stream(
            SqlAccess::Read,
            "mws_shard_segments",
            &statements,
            &mut sink,
        )
        .await?;
        Ok(segments)
    }

    async fn load(&self) -> Result<Warm, StoreError> {
        let segments = self.segments().await?;
        let (seg, current) = segment_current(&segments)?;
        if current.stage != Stage::Live {
            return Err(invalid(format!(
                "the shard's newest segment {seg} is not live"
            )));
        }
        let table = self.table(seg);
        let every = self.policy.tips_every.get();
        let window = signed(every);
        let statements = [
            SqlQuery {
                sql: table.last,
                params: Vec::new(),
            },
            SqlQuery {
                sql: table.tips,
                params: vec![SqlParam::Int(window)],
            },
            SqlQuery {
                sql: table.frames,
                params: vec![SqlParam::Int(window)],
            },
        ];
        let rows = self.rows;
        let mut last = None;
        let mut tipped = None;
        let mut frames = Vec::new();
        let mut sink = |statement: usize, columns: &[Option<&[u8]>]| {
            match statement {
                0 => last = Some(unsigned(int(columns, 0)?)),
                1 => {
                    tipped = Some((
                        unsigned(int(columns, 0)?),
                        decode_tips(&blob(rows, columns, 1)?)?,
                    ));
                }
                _ => {
                    let row = unsigned(int(columns, 0)?);
                    let key = unsigned(int(columns, 1)?);
                    frames.push((
                        key,
                        AgentTip {
                            check: unsigned(int(columns, 4)?),
                            last: unsigned(int(columns, 2)?),
                            root: unsigned(int(columns, 3)?),
                            row,
                        },
                    ));
                }
            }
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_load", &statements, &mut sink)
            .await?;
        let last_row = match last {
            Some(0) => current.first - 1,
            Some(row) => row,
            None => return Err(invalid("mws_shard_load answered no last row")),
        };
        let (tips_row, mut tips) = match tipped {
            Some(tipped) => tipped,
            None if current.first == 1 && last_row < every => (0, OrdMap::default()),
            None => {
                return Err(invalid(format!(
                    "segment {seg} holds no tips within its last {every} rows of {last_row}"
                )));
            }
        };
        for (key, tip) in frames {
            if tip.row >= tips_row {
                tips.insert(key, tip);
            }
        }
        Ok(Warm {
            last_row,
            segments,
            tips,
            tips_row,
            ..Warm::default()
        })
    }

    async fn warm(&self) -> Result<(), StoreError> {
        loop {
            let cold = self.state.read(|state| match state.loaded {
                Loaded::Warm(_) => None,
                Loaded::Cold(generation) => Some(generation),
            });
            let Some(generation) = cold else {
                return Ok(());
            };
            let warm = self.load().await?;
            self.state.update(|state| {
                if matches!(state.loaded, Loaded::Cold(at) if at == generation) {
                    state.loaded = Loaded::Warm(warm.clone());
                }
            });
        }
    }

    async fn durable(&self, key: u64) -> Result<Option<AgentTip>, StoreError> {
        loop {
            self.warm().await?;
            let read = self.state.read(|state| match &state.loaded {
                Loaded::Warm(warm) => Some(warm.tips.get(&key).copied()),
                Loaded::Cold(_) => None,
            });
            if let Some(tip) = read {
                return Ok(tip);
            }
        }
    }

    async fn view(
        &self,
        key: u64,
    ) -> Result<(OrdMap<u64, Segment>, u64, Option<Vector<Spot>>), StoreError> {
        loop {
            self.warm().await?;
            let read = self.state.read(|state| match &state.loaded {
                Loaded::Warm(warm) => Some((
                    warm.segments.clone(),
                    state.layout,
                    warm.index.get(&key).cloned(),
                )),
                Loaded::Cold(_) => None,
            });
            if let Some(view) = read {
                return Ok(view);
            }
        }
    }

    async fn exclusive<T>(
        &self,
        check: impl Fn(&Warm) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        loop {
            self.warm().await?;
            let notified = self.flushed.notified();
            let taken = self.state.modify(|state| {
                let Loaded::Warm(warm) = &state.loaded else {
                    return Err(None);
                };
                if state.maintaining {
                    return Err(Some(None));
                }
                let checked = check(warm).map_err(|error| Some(Some(error)))?;
                state.maintaining = true;
                Ok(checked)
            });
            match taken {
                Ok(taken) => return Ok(taken),
                Err(Some(Some(error))) => return Err(error),
                Err(Some(None)) => notified.await,
                Err(None) => {}
            }
        }
    }

    async fn owner(&self, session: &Session) -> Result<Option<String>, StoreError> {
        let mut owner = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            owner = Some(
                std::str::from_utf8(present(columns, 0)?)
                    .map_err(|_| invalid("a session id is not UTF-8"))?
                    .to_owned(),
            );
            Ok(())
        };
        let statements = [SqlQuery {
            sql: SESSION,
            params: vec![SqlParam::Int(signed(session.key()))],
        }];
        self.stream(SqlAccess::Read, "mws_shard_session", &statements, &mut sink)
            .await?;
        Ok(owner)
    }

    fn collides(session: &Session) -> StoreError {
        StoreError::NotCommitted(format!(
            "session {} shares its key with another session",
            session.id()
        ))
    }

    async fn claim_now(&self, session: &Session) -> Result<Head, StoreError> {
        let key = signed(session.key());
        let statements = [
            SqlQuery {
                sql: ENROL,
                params: vec![SqlParam::Int(key), SqlParam::Text(session.id())],
            },
            SqlQuery {
                sql: SESSION,
                params: vec![SqlParam::Int(key)],
            },
        ];
        let mut owner = None;
        let mut sink = |statement: usize, columns: &[Option<&[u8]>]| {
            if statement == 1 {
                owner = Some(
                    std::str::from_utf8(present(columns, 0)?)
                        .map_err(|_| invalid("a session id is not UTF-8"))?
                        .to_owned(),
                );
            }
            Ok(())
        };
        self.stream(SqlAccess::Write, "mws_shard_claim", &statements, &mut sink)
            .await?;
        if owner.as_deref() != Some(session.id()) {
            return Err(Self::collides(session));
        }
        Ok(self
            .durable(session.key())
            .await?
            .unwrap_or_default()
            .head())
    }

    async fn tip_now(&self, session: &Session) -> Result<Option<Tip>, StoreError> {
        if let Some(tip) = self.durable(session.key()).await? {
            return Ok(Some(Tip {
                head: tip.head(),
                check: Some(tip.check),
            }));
        }
        match self.owner(session).await? {
            None => Ok(None),
            Some(owner) if owner == session.id() => Ok(Some(Tip {
                head: AgentTip::default().head(),
                check: None,
            })),
            Some(_) => Err(Self::collides(session)),
        }
    }

    async fn fenced(&self, session: &Session) -> GateError {
        match self.tip_now(session).await {
            Ok(Some(tip)) => GateError::Fenced { head: tip.head },
            Ok(None) => GateError::Backend(StoreError::NotCommitted(
                "the session was never claimed".to_owned(),
            )),
            Err(error) => GateError::Backend(error),
        }
    }

    fn spills(&self, gate: usize, chunks: usize) -> Result<bool, StoreError> {
        let Some(limit) = self.host.row_bytes_max() else {
            return Ok(false);
        };
        let per_byte = self.statements().per_byte;
        let fixed = (ROW_FIXED_MAX + DIR_ENTRY_MAX) as u64;
        if fixed + per_byte * gate as u64 > limit {
            return Err(invalid(format!(
                "a gate of {gate} bytes exceeds the host's {limit}-byte row limit"
            )));
        }
        Ok(fixed + per_byte * (gate + chunks) as u64 > limit)
    }

    async fn append_now(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
    ) -> Result<Head, GateError> {
        let key = session.key();
        let seq = gate.header.seq;
        if gate.header.epoch != head.epoch || head.epoch != EPOCH || seq != head.next() {
            return Err(self.fenced(session).await);
        }
        let chunks = pack_chunks(&gate.chunks);
        let spilled = self
            .spills(gate.bytes.len(), chunks.len())
            .map_err(GateError::Backend)?;
        let gate_bytes: Arc<[u8]> = Arc::from(gate.bytes.as_slice());
        let chunks: Arc<[u8]> = Arc::from(chunks);
        let check = check(&gate.bytes)
            .ok_or_else(|| GateError::Backend(invalid("a gate is shorter than its check")))?;
        let acked = sim::mutated(Mutation::ShardAcksBeforeFlush);
        let batch = loop {
            self.warm().await.map_err(GateError::Backend)?;
            let queued = self.state.modify(|state| {
                let batch = state.batch;
                let Loaded::Warm(warm) = &mut state.loaded else {
                    return Err(None);
                };
                let tip = warm.tips.get(&key).copied().unwrap_or_default();
                if warm.pending.contains_key(&key)
                    || warm.flying.contains(&key)
                    || tip.last != head.last
                {
                    return Err(Some(tip.head()));
                }
                let root = if gate.header.kind == Kind::Compaction {
                    seq
                } else {
                    tip.root
                };
                warm.pending.insert(
                    key,
                    Frame {
                        check,
                        chunks: Arc::clone(&chunks),
                        gate: Arc::clone(&gate_bytes),
                        root,
                        seq,
                        spilled,
                    },
                );
                if !acked {
                    let waiting = state.waiters.get(&batch).copied().unwrap_or_default();
                    state.waiters.insert(batch, waiting + 1);
                }
                Ok(batch)
            });
            match queued {
                Ok(batch) => break batch,
                Err(Some(head)) => return Err(GateError::Fenced { head }),
                Err(None) => {}
            }
        };
        let next = head.after(gate.header.kind, seq);
        if acked {
            return Ok(next);
        }
        loop {
            let notified = self.flushed.notified();
            let outcome = self.state.modify(|state| {
                let outcome = *state.outcomes.get(&batch).ok_or(())?;
                let left = state.waiters.get(&batch).copied().unwrap_or_default();
                if left <= 1 {
                    state.waiters.remove(&batch);
                    state.outcomes.remove(&batch);
                } else {
                    state.waiters.insert(batch, left - 1);
                }
                Ok(outcome)
            });
            match outcome {
                Ok(Outcome::Landed) => return Ok(next),
                Ok(Outcome::Lost) => return Err(GateError::Uncertain),
                Err(()) => notified.await,
            }
        }
    }

    fn build(
        &self,
        frames: &OrdMap<u64, Frame>,
        warm: &Warm,
        opened: Option<u64>,
    ) -> Result<Built, StoreError> {
        let limit = self.host.row_bytes_max();
        let per_byte = self.statements().per_byte;
        let every = self.policy.tips_every.get();
        let (current, _) = warm.current()?;
        let seg = current + u64::from(opened.is_some());
        let fits =
            |row: &Row, extra: u64| limit.is_none_or(|limit| row.bound(per_byte) + extra <= limit);
        let mut tips = warm.tips.clone();
        let mut tips_row = warm.tips_row;
        let mut rows = Vec::new();
        let mut spots = Vec::with_capacity(frames.len());
        let mut row = Row::open(
            warm.last_row + 1,
            seg,
            &tips,
            &mut tips_row,
            every,
            opened.is_some(),
        );
        for (key, frame) in frames.iter() {
            let entry = loop {
                if !fits(&row, 0) {
                    return Err(invalid(format!(
                        "the shard's tips of {} sessions exceed the host's row limit",
                        tips.len()
                    )));
                }
                let prev = tips.get(key).map_or(0, |tip| tip.row);
                let entry = row.entry(*key, frame, prev);
                let bytes = frame.gate.len() + if frame.spilled { 0 } else { frame.chunks.len() };
                let split = sim::mutated(Mutation::ShardRowPerFrame) && !row.dir.is_empty();
                if row.is_empty()
                    || (!split && fits(&row, per_byte * bytes as u64 + entry.len() as u64))
                {
                    break entry;
                }
                let id = row.id + 1;
                rows.push(row);
                row = Row::open(id, seg, &tips, &mut tips_row, every, false);
            };
            let spot = row.place(*key, frame, &entry, &mut tips);
            spots.push((*key, spot, frame.root == frame.seq));
        }
        rows.push(row);
        let mut flushed = Flushed {
            frames: frames.len() as u64,
            rolled: opened.is_some(),
            rows: rows.len() as u64,
            ..Flushed::default()
        };
        for row in &rows {
            flushed.bytes += (row.body.len() + row.dir.len() + row.tips.len()) as u64;
            flushed.tips += u64::from(!row.tips.is_empty());
        }
        Ok(Built {
            flushed,
            last_row: rows.last().map_or(warm.last_row, |row| row.id),
            opened,
            rows,
            seg,
            spots,
            tips,
            tips_row,
        })
    }

    fn piece_room(&self, row: u64, key: u64) -> Result<usize, StoreError> {
        let limit = self
            .host
            .row_bytes_max()
            .ok_or_else(|| invalid("a chunk spills without a host row limit"))?;
        let fixed = digits(row) + I64_TEXT_MAX as u64 * 2 + digits(key);
        limit
            .checked_sub(fixed)
            .map(|room| room / self.statements().per_byte)
            .and_then(|room| usize::try_from(room).ok())
            .filter(|&room| room > 0)
            .ok_or_else(|| {
                invalid(format!(
                    "the host's {limit}-byte row limit leaves no room for a chunk piece"
                ))
            })
    }

    async fn write(&self, built: &mut Built) -> Result<(), StoreError> {
        let table = self.table(built.seg);
        let dirs: Vec<String> = built.rows.iter().map(Row::dir).collect();
        let mut pieces = Vec::new();
        for row in &built.rows {
            for (key, chunks) in &row.spills {
                let room = self.piece_room(row.id, *key)?;
                for (piece, bytes) in chunks.chunks(room).enumerate() {
                    pieces.push((row.id, *key, piece as u64, bytes));
                }
            }
        }
        built.flushed.spilled = pieces.len() as u64;
        let mut statements = Vec::with_capacity(built.rows.len() + pieces.len() + 3);
        let first = built.rows.first().map_or(0, |row| row.id);
        if let Some(opened) = built.opened {
            statements.push(SqlQuery {
                sql: table.create_shard,
                params: Vec::new(),
            });
            statements.push(SqlQuery {
                sql: table.create_spill,
                params: Vec::new(),
            });
            statements.push(SqlQuery {
                sql: OPEN_SEGMENT,
                params: vec![
                    SqlParam::Int(signed(built.seg)),
                    SqlParam::Int(signed(first)),
                    SqlParam::Int(signed(opened)),
                ],
            });
        }
        for (row, dir) in built.rows.iter().zip(&dirs) {
            statements.push(SqlQuery {
                sql: table.flush,
                params: vec![
                    SqlParam::Int(signed(row.id)),
                    SqlParam::Bytes(&row.body),
                    SqlParam::Text(dir),
                    SqlParam::Bytes(&row.tips),
                ],
            });
        }
        for (row, key, piece, bytes) in &pieces {
            statements.push(SqlQuery {
                sql: table.spill,
                params: vec![
                    SqlParam::Int(signed(*row)),
                    SqlParam::Int(signed(*key)),
                    SqlParam::Int(signed(*piece)),
                    SqlParam::Bytes(bytes),
                ],
            });
        }
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.stream(SqlAccess::Write, "mws_shard_flush", &statements, &mut sink)
            .await
    }

    pub async fn flush(&self) -> Result<Flushed, StoreError> {
        let taken = self.state.modify(|state| {
            let batch = state.batch;
            let Loaded::Warm(warm) = &mut state.loaded else {
                return Err(());
            };
            let current = warm.current().map_or(0, |(seg, _)| seg);
            let rolling = state
                .rolling
                .filter(|(from, _)| *from == current)
                .map(|(_, opened)| opened);
            if warm.flushing || (warm.pending.is_empty() && rolling.is_none()) {
                return Err(());
            }
            let frames = std::mem::take(&mut warm.pending);
            warm.flying = frames.keys().copied().collect();
            warm.flushing = true;
            let snapshot = warm.clone();
            state.batch += 1;
            Ok((batch, frames, snapshot, rolling))
        });
        let Ok((batch, frames, warm, opened)) = taken else {
            return Ok(Flushed::default());
        };
        let written = match self.build(&frames, &warm, opened) {
            Ok(mut built) => self.write(&mut built).await.map(|()| built),
            Err(error) => Err(error),
        };
        self.state.update(|state| {
            let outcome = if written.is_ok() {
                Outcome::Landed
            } else {
                Outcome::Lost
            };
            if state.waiters.contains_key(&batch) {
                state.outcomes.insert(batch, outcome);
            }
            match (&written, &mut state.loaded) {
                (Ok(built), Loaded::Warm(warm)) => {
                    let stale = sim::mutated(Mutation::ShardIndexStale);
                    for (key, spot, root) in &built.spots {
                        if let Some(spots) = warm.index.get(key) {
                            let mut spots = if *root && !stale {
                                Vector::new()
                            } else {
                                spots.clone()
                            };
                            spots.push_back(*spot);
                            warm.index.insert(*key, spots);
                        }
                    }
                    if let (Some(_), Some(row)) = (built.opened, built.rows.first()) {
                        warm.segments.insert(
                            built.seg,
                            Segment {
                                first: row.id,
                                stage: Stage::Live,
                            },
                        );
                    }
                    if state.rolling.is_some_and(|(from, _)| from < built.seg) {
                        state.rolling = None;
                    }
                    warm.flushing = false;
                    warm.flying = OrdSet::default();
                    warm.last_row = built.last_row;
                    warm.tips = built.tips.clone();
                    warm.tips_row = built.tips_row;
                }
                (Ok(_), Loaded::Cold(_)) => {}
                (Err(_), _) => {
                    if opened.is_some() {
                        state.rolling = None;
                    }
                    state.lose();
                }
            }
        });
        self.flushed.notify_waiters();
        written.map(|built| built.flushed)
    }

    pub async fn roll(&self, opened: u64) -> Result<(), StoreError> {
        loop {
            self.warm().await?;
            let set = self.state.modify(|state| {
                let Loaded::Warm(warm) = &state.loaded else {
                    return Ok(false);
                };
                let (seg, _) = warm.current()?;
                if let Some(prior) = seg
                    .checked_sub(1)
                    .and_then(|prior| warm.segments.get(&prior))
                    && prior.stage == Stage::Live
                {
                    return Err(invalid(format!(
                        "segment {} still holds live tables: spill or expire it before rolling",
                        seg - 1
                    )));
                }
                state.rolling = Some((seg, opened));
                Ok(true)
            })?;
            if set {
                return Ok(());
            }
        }
    }

    fn closed(warm: &Warm, seg: u64) -> Result<Segment, StoreError> {
        let (current, _) = warm.current()?;
        match warm.segments.get(&seg) {
            Some(segment) if seg < current => Ok(*segment),
            Some(_) => Err(invalid(format!(
                "segment {seg} is the shard's current segment"
            ))),
            None => Err(invalid(format!("the shard holds no segment {seg}"))),
        }
    }

    async fn resync(&self) {
        let segments = self.segments().await;
        self.state.update(|state| {
            state.layout += 1;
            match (&segments, &mut state.loaded) {
                (Ok(segments), Loaded::Warm(warm)) => {
                    warm.segments = segments.clone();
                    warm.index = OrdMap::default();
                }
                (Ok(_), Loaded::Cold(_)) => {}
                (Err(_), _) => state.lose(),
            }
        });
    }

    async fn settle_layout(&self, seg: u64, stage: Stage, done: bool) {
        if done {
            self.state.update(|state| {
                state.layout += 1;
                state.maintaining = false;
                if let Loaded::Warm(warm) = &mut state.loaded
                    && let Some(segment) = warm.segments.get(&seg).copied()
                {
                    warm.segments.insert(seg, Segment { stage, ..segment });
                    warm.index = OrdMap::default();
                }
            });
        } else {
            self.resync().await;
            self.state.update(|state| state.maintaining = false);
        }
        self.flushed.notify_waiters();
    }

    pub async fn spill(&self, seg: u64, pack_bytes: NonZeroU64) -> Result<Spilled, StoreError> {
        let segment = self
            .exclusive(|warm| {
                let segment = Self::closed(warm, seg)?;
                match segment.stage {
                    Stage::Live => Ok(segment),
                    stage => Err(invalid(format!("segment {seg} is {stage:?}, not live"))),
                }
            })
            .await?;
        let spilled = self.spill_now(seg, segment.first, pack_bytes.get()).await;
        self.settle_layout(seg, Stage::Packed, spilled.is_ok())
            .await;
        spilled
    }

    async fn bound(
        &self,
        seg: u64,
        after: u64,
        pack_bytes: u64,
    ) -> Result<Option<u64>, StoreError> {
        let statements = [SqlQuery {
            sql: self.table(seg).bound,
            params: vec![
                SqlParam::Int(signed(after)),
                SqlParam::Int(signed(pack_bytes)),
            ],
        }];
        let mut last = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            last = Some(unsigned(int(columns, 0)?));
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_pack_bound",
            &statements,
            &mut sink,
        )
        .await?;
        Ok(last)
    }

    async fn spill_rows(
        &self,
        seg: u64,
        after: u64,
        last: u64,
    ) -> Result<BTreeMap<i64, Vec<SpillFrame>>, StoreError> {
        let table = self.table(seg);
        let range = || vec![SqlParam::Int(signed(after)), SqlParam::Int(signed(last))];
        let statements = [
            SqlQuery {
                sql: table.packed,
                params: range(),
            },
            SqlQuery {
                sql: table.pieces,
                params: range(),
            },
        ];
        let rows = self.rows;
        let mut read: Vec<(i64, u64, SpillFrame, Option<u64>)> = Vec::new();
        let mut pieces: BTreeMap<(u64, i64), Vec<u8>> = BTreeMap::new();
        let mut sink = |statement: usize, columns: &[Option<&[u8]>]| {
            if statement == 0 {
                let coff = unsigned(int(columns, 6)?);
                let clen = unsigned(int(columns, 7)?);
                read.push((
                    int(columns, 0)?,
                    unsigned(int(columns, 3)?),
                    SpillFrame {
                        chunks: blob(rows, columns, 5)?.into_owned(),
                        gate: blob(rows, columns, 4)?.into_owned(),
                        prev: unsigned(int(columns, 2)?),
                        seq: unsigned(int(columns, 1)?),
                    },
                    (coff == 0 && clen > 0).then_some(clen),
                ));
            } else {
                pieces
                    .entry((unsigned(int(columns, 0)?), int(columns, 1)?))
                    .or_default()
                    .extend_from_slice(&blob(rows, columns, 2)?);
            }
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_pack_read",
            &statements,
            &mut sink,
        )
        .await?;
        let mut frames: BTreeMap<i64, Vec<SpillFrame>> = BTreeMap::new();
        for (key, row, mut frame, spilled) in read {
            if let Some(clen) = spilled {
                frame.chunks = pieces.remove(&(row, key)).unwrap_or_default();
                if frame.chunks.len() as u64 != clen {
                    return Err(invalid(format!(
                        "row {row} spills {} of {clen} chunk bytes",
                        frame.chunks.len()
                    )));
                }
            }
            let slice = frames.entry(key).or_default();
            if let Some(before) = slice.last()
                && before.seq + 1 != frame.seq
            {
                return Err(invalid(format!(
                    "segment {seg} skips from {} to {} for a session",
                    before.seq + 1,
                    frame.seq
                )));
            }
            slice.push(frame);
        }
        if let Some(((row, _), _)) = pieces.first_key_value() {
            return Err(invalid(format!(
                "row {row} holds chunk pieces no frame of segment {seg} names"
            )));
        }
        Ok(frames)
    }

    async fn spill_commit(&self, seg: u64, packs: &[Pack]) -> Result<(), StoreError> {
        let table = self.table(seg);
        let mut statements = Vec::with_capacity(packs.len() + 3);
        for pack in packs {
            statements.push(SqlQuery {
                sql: PUT_PACK,
                params: vec![
                    SqlParam::Int(signed(pack.first)),
                    SqlParam::Int(signed(pack.last)),
                    SqlParam::Int(signed(seg)),
                    SqlParam::Text(&pack.name),
                    SqlParam::Int(signed(pack.at)),
                    SqlParam::Int(signed(pack.length)),
                ],
            });
        }
        statements.push(SqlQuery {
            sql: PACKED,
            params: vec![SqlParam::Int(signed(seg))],
        });
        let (shard, spill) = if sim::mutated(Mutation::SpillDeletesRows) {
            (table.clear_shard, table.clear_spill)
        } else {
            (table.drop_shard, table.drop_spill)
        };
        for sql in [shard, spill] {
            statements.push(SqlQuery {
                sql,
                params: Vec::new(),
            });
        }
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.stream(SqlAccess::Write, "mws_shard_spill", &statements, &mut sink)
            .await
    }

    async fn spill_now(
        &self,
        seg: u64,
        first: u64,
        pack_bytes: u64,
    ) -> Result<Spilled, StoreError> {
        let early = sim::mutated(Mutation::SpillDropsBeforePut);
        let mut packs: Vec<Pack> = Vec::new();
        let mut spilled = Spilled::default();
        let mut after = first - 1;
        while let Some(last) = self.bound(seg, after, pack_bytes).await? {
            let frames = self.spill_rows(seg, after, last).await?;
            if !frames.is_empty() {
                let mut pack =
                    build_pack(format!("{seg}-{}", packs.len()), after + 1, last, &frames)?;
                spilled.bytes += pack.bytes.len() as u64;
                spilled.frames += frames.values().map(|slice| slice.len() as u64).sum::<u64>();
                spilled.packs += 1;
                spilled.slices += pack.slices;
                if !early {
                    self.packs.put(&pack.name, &pack.bytes).await?;
                    pack.bytes = Vec::new();
                }
                packs.push(pack);
            }
            after = last;
        }
        self.spill_commit(seg, &packs).await?;
        if early {
            for pack in &packs {
                self.packs.put(&pack.name, &pack.bytes).await?;
            }
        }
        Ok(spilled)
    }

    pub async fn expire(&self, seg: u64) -> Result<u64, StoreError> {
        let segment = self.exclusive(|warm| Self::closed(warm, seg)).await?;
        let expired = self.expire_now(seg, segment.stage).await;
        self.settle_layout(seg, Stage::Expired, expired.is_ok())
            .await;
        expired
    }

    async fn expire_now(&self, seg: u64, stage: Stage) -> Result<u64, StoreError> {
        let table = self.table(seg);
        let id = signed(seg);
        let statements: Vec<SqlQuery<'_>> = match stage {
            Stage::Live => vec![
                SqlQuery {
                    sql: table.drop_shard,
                    params: Vec::new(),
                },
                SqlQuery {
                    sql: table.drop_spill,
                    params: Vec::new(),
                },
                SqlQuery {
                    sql: EXPIRED,
                    params: vec![SqlParam::Int(id)],
                },
            ],
            Stage::Packed => vec![
                SqlQuery {
                    sql: EXPIRED,
                    params: vec![SqlParam::Int(id)],
                },
                SqlQuery {
                    sql: PACKS,
                    params: vec![SqlParam::Int(id)],
                },
            ],
            Stage::Expired => vec![SqlQuery {
                sql: PACKS,
                params: vec![SqlParam::Int(id)],
            }],
        };
        let access = if stage == Stage::Expired {
            SqlAccess::Read
        } else {
            SqlAccess::Write
        };
        let mut names = Vec::new();
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if let Some(Some(name)) = columns.first() {
                names.push(
                    std::str::from_utf8(name)
                        .map_err(|_| invalid("a pack name is not UTF-8"))?
                        .to_owned(),
                );
            }
            Ok(())
        };
        self.stream(access, "mws_shard_expire", &statements, &mut sink)
            .await?;
        if stage == Stage::Live {
            return Ok(0);
        }
        for name in &names {
            self.packs.delete(name).await?;
        }
        let statements = [SqlQuery {
            sql: FORGET,
            params: vec![SqlParam::Int(id)],
        }];
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.stream(SqlAccess::Write, "mws_shard_forget", &statements, &mut sink)
            .await?;
        Ok(names.len() as u64)
    }

    async fn slice(
        &self,
        row: u64,
        key: u64,
        indexes: &mut BTreeMap<String, Vec<Entry>>,
    ) -> Result<Slice, StoreError> {
        let mut found = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            found = Some((
                std::str::from_utf8(present(columns, 0)?)
                    .map_err(|_| invalid("a pack name is not UTF-8"))?
                    .to_owned(),
                unsigned(int(columns, 1)?),
                unsigned(int(columns, 2)?),
                unsigned(int(columns, 3)?),
            ));
            Ok(())
        };
        let statements = [SqlQuery {
            sql: PACK,
            params: vec![SqlParam::Int(signed(row))],
        }];
        self.stream(SqlAccess::Read, "mws_shard_pack", &statements, &mut sink)
            .await?;
        let missing = || invalid(format!("no pack holds row {row} for session key {key}"));
        let (name, at, length, last) = found.ok_or_else(missing)?;
        if row > last {
            return Err(missing());
        }
        if !indexes.contains_key(&name) {
            let index = decode_index(&self.packs.get(&name, at, length).await?)?;
            indexes.insert(name.clone(), index);
        }
        let entry = indexes
            .get(&name)
            .and_then(|index| index.iter().find(|entry| entry.key == key))
            .copied()
            .ok_or_else(missing)?;
        Ok(Slice { entry, name })
    }

    async fn step(
        &self,
        seg: u64,
        key: u64,
        row: u64,
        first: u64,
    ) -> Result<(u64, u64), StoreError> {
        let path = path(key);
        let statements = [SqlQuery {
            sql: self.table(seg).steps,
            params: vec![
                SqlParam::Text(&path),
                SqlParam::Int(signed(row)),
                SqlParam::Int(signed(first)),
            ],
        }];
        let mut stepped = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            stepped = Some((unsigned(int(columns, 0)?), unsigned(int(columns, 1)?)));
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_steps", &statements, &mut sink)
            .await?;
        stepped.ok_or_else(|| invalid(format!("segment {seg} holds no row {row} for a session")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn walk_live(
        &self,
        seg: u64,
        key: u64,
        row: u64,
        first: u64,
        crossing: bool,
        expected: &mut u64,
        sink: &mut dyn LiveSink,
        spots: &mut Vector<Spot>,
        emitted: &mut u64,
    ) -> Result<Option<(u64, u64)>, StoreError> {
        let path = path(key);
        let statements = [SqlQuery {
            sql: self.table(seg).live,
            params: vec![
                SqlParam::Text(&path),
                SqlParam::Int(signed(row)),
                SqlParam::Int(signed(first)),
            ],
        }];
        let rows = self.rows;
        let mut started = false;
        let mut crossed = None;
        let mut gates = |_: usize, columns: &[Option<&[u8]>]| {
            let seq = unsigned(int(columns, 0)?);
            if !started {
                started = true;
                if crossing && seq > *expected {
                    crossed = Some((seq, unsigned(int(columns, 5)?)));
                }
            }
            if crossed.is_some() {
                return Ok(());
            }
            if seq != *expected {
                return Err(invalid(format!(
                    "the live gates skip from {expected} to {seq}"
                )));
            }
            sink.gate(seq, &blob(rows, columns, 1)?)?;
            spots.push_back(Spot {
                len: unsigned(int(columns, 4)?),
                off: unsigned(int(columns, 3)?),
                row: unsigned(int(columns, 2)?),
                seg,
            });
            *expected += 1;
            *emitted += 1;
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_live", &statements, &mut gates)
            .await?;
        if !started {
            return Err(invalid(format!(
                "segment {seg} holds no row {row} for a session"
            )));
        }
        Ok(crossed)
    }

    async fn live_indexed(
        &self,
        head: Head,
        spots: &Vector<Spot>,
        skip: usize,
        segments: &OrdMap<u64, Segment>,
        sink: &mut dyn LiveSink,
        emitted: &mut u64,
    ) -> Result<(), StoreError> {
        let mut groups: Vec<(u64, String)> = Vec::new();
        for spot in spots.iter().skip(skip) {
            match groups.last_mut() {
                Some((seg, list)) if *seg == spot.seg => {
                    let _ = write!(list, ",[{},{},{}]", spot.row, spot.off, spot.len);
                }
                _ => groups.push((
                    spot.seg,
                    format!("[[{},{},{}]", spot.row, spot.off, spot.len),
                )),
            }
        }
        let mut statements = Vec::with_capacity(groups.len());
        for (seg, list) in &mut groups {
            if segments.get(seg).map(|segment| segment.stage) != Some(Stage::Live) {
                return Err(invalid(format!(
                    "the gate index names segment {seg}, which is not live"
                )));
            }
            list.push(']');
        }
        for (seg, list) in &groups {
            statements.push(SqlQuery {
                sql: self.table(*seg).indexed,
                params: vec![SqlParam::Text(list)],
            });
        }
        let rows = self.rows;
        let mut seq = head.last + 1 - (spots.len() - skip) as u64;
        let mut gates = |_: usize, columns: &[Option<&[u8]>]| {
            sink.gate(seq, &blob(rows, columns, 0)?)?;
            seq += 1;
            *emitted += 1;
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_live", &statements, &mut gates)
            .await?;
        if seq != head.last + 1 {
            return Err(invalid(format!(
                "the indexed live gates end at {} below the head's {}",
                seq - 1,
                head.last
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn live_walk(
        &self,
        key: u64,
        tip: AgentTip,
        head: Head,
        first: u64,
        segments: &OrdMap<u64, Segment>,
        sink: &mut dyn LiveSink,
        emitted: &mut u64,
    ) -> Result<Option<Vector<Spot>>, StoreError> {
        let mut indexes = BTreeMap::new();
        let mut hops = Vec::new();
        let mut row = tip.row;
        let mut earliest = head.last + 1;
        let mut spots = Vector::new();
        let mut expected = first;
        loop {
            if row == 0 {
                return Err(invalid(format!(
                    "the live gates end at {earliest} above the session's first {first}"
                )));
            }
            let (seg, segment) = segment_of(segments, row)?;
            match segment.stage {
                Stage::Expired => {
                    return Err(StoreError::Compacted {
                        after: first - 1,
                        floor: earliest - 1,
                    });
                }
                Stage::Packed => {
                    let slice = self.slice(row, key, &mut indexes).await?;
                    let (start, prev) = (slice.entry.first, slice.entry.prev);
                    hops.push(Hop::Packed(slice));
                    if start <= first {
                        break;
                    }
                    earliest = start;
                    row = prev;
                }
                Stage::Live if hops.is_empty() => {
                    let crossed = self
                        .walk_live(
                            seg,
                            key,
                            row,
                            first,
                            true,
                            &mut expected,
                            sink,
                            &mut spots,
                            emitted,
                        )
                        .await?;
                    let Some((seq, prev)) = crossed else {
                        return Ok(Some(spots));
                    };
                    hops.push(Hop::Live { seg, row });
                    earliest = seq;
                    row = prev;
                }
                Stage::Live => {
                    let (seq, prev) = self.step(seg, key, row, first).await?;
                    hops.push(Hop::Live { seg, row });
                    if seq <= first {
                        break;
                    }
                    earliest = seq;
                    row = prev;
                }
            }
        }
        let mut indexable = true;
        for hop in hops.iter().rev() {
            match hop {
                Hop::Packed(slice) => {
                    indexable = false;
                    let bytes = self
                        .packs
                        .get(&slice.name, slice.entry.offset, slice.entry.length)
                        .await?;
                    for frame in decode_pack_slice(&bytes, &slice.entry)? {
                        if frame.seq < first {
                            continue;
                        }
                        if frame.seq != expected {
                            return Err(invalid(format!(
                                "the live gates skip from {expected} to {}",
                                frame.seq
                            )));
                        }
                        sink.gate(frame.seq, &frame.gate)?;
                        expected += 1;
                        *emitted += 1;
                    }
                }
                Hop::Live { seg, row } => {
                    self.walk_live(
                        *seg,
                        key,
                        *row,
                        first,
                        false,
                        &mut expected,
                        sink,
                        &mut spots,
                        emitted,
                    )
                    .await?;
                }
            }
        }
        if expected != head.last + 1 {
            return Err(invalid(format!(
                "the live gates end at {} below the head's {}",
                expected - 1,
                head.last
            )));
        }
        Ok(indexable.then_some(spots))
    }

    pub async fn live_after(
        &self,
        session: &Session,
        after: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let after = if pack_mutated(PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR) {
            0
        } else {
            after
        };
        let Some(tip) = self.durable(session.key()).await? else {
            return match self.owner(session).await? {
                Some(owner) if owner == session.id() => {
                    let head = AgentTip::default().head();
                    sink.head(head)?;
                    Ok(head)
                }
                Some(_) => Err(Self::collides(session)),
                None => Err(StoreError::NotCommitted(
                    "the session was never claimed".to_owned(),
                )),
            };
        };
        let head = tip.head();
        sink.head(head)?;
        if after >= head.last {
            return Ok(head);
        }
        let first = head.first().max(after.saturating_add(1));
        let full = first == head.first();
        let key = session.key();
        let live = head.last + 1 - head.first();
        let tail = head.last + 1 - first;
        loop {
            let (segments, layout, indexed) = self.view(key).await?;
            let mut emitted = 0;
            let indexed_skip = indexed.as_ref().and_then(|spots| {
                if spots.len() as u64 == live {
                    usize::try_from(live - tail).ok()
                } else if full && sim::mutated(Mutation::ShardIndexStale) {
                    Some(0)
                } else {
                    None
                }
            });
            let read = match (indexed.as_ref(), indexed_skip) {
                (Some(spots), Some(skip)) => self
                    .live_indexed(head, spots, skip, &segments, sink, &mut emitted)
                    .await
                    .map(|()| None),
                _ => {
                    self.live_walk(key, tip, head, first, &segments, sink, &mut emitted)
                        .await
                }
            };
            match read {
                Err(_) if emitted == 0 && self.layout() != layout => {}
                Err(error) => return Err(error),
                Ok(spots) => {
                    if full && let Some(spots) = spots {
                        self.state.update(|state| {
                            if let Loaded::Warm(warm) = &mut state.loaded
                                && warm.tips.get(&key).is_some_and(|now| now.last == head.last)
                            {
                                warm.index.insert(key, spots.clone());
                            }
                        });
                    }
                    return Ok(head);
                }
            }
        }
    }

    async fn live_now(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        self.live_after(session, 0, sink).await
    }

    async fn chunks_in(
        &self,
        seg: u64,
        key: u64,
        row: u64,
        first: u64,
        list: &str,
        packed: &mut BTreeMap<u64, Vec<u8>>,
    ) -> Result<(), StoreError> {
        let path = path(key);
        let table = self.table(seg);
        let params = || {
            vec![
                SqlParam::Text(&path),
                SqlParam::Int(signed(row)),
                SqlParam::Int(signed(first)),
                SqlParam::Text(list),
            ]
        };
        let mut spilled = params();
        spilled.push(SqlParam::Int(signed(key)));
        let statements = [
            SqlQuery {
                sql: table.chunked,
                params: params(),
            },
            SqlQuery {
                sql: table.spilled,
                params: spilled,
            },
        ];
        let rows = self.rows;
        let mut collect = |_: usize, columns: &[Option<&[u8]>]| {
            let seq = unsigned(int(columns, 0)?);
            packed
                .entry(seq)
                .or_default()
                .extend_from_slice(&blob(rows, columns, 1)?);
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_chunks",
            &statements,
            &mut collect,
        )
        .await
    }

    async fn chunks_read(
        &self,
        key: u64,
        tip: AgentTip,
        seqs: &[u64],
        list: &str,
        segments: &OrdMap<u64, Segment>,
    ) -> Result<BTreeMap<u64, Vec<u8>>, StoreError> {
        let first = tip.head().first();
        let mut packed: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut indexes = BTreeMap::new();
        let mut row = tip.row;
        let mut earliest = tip.last + 1;
        loop {
            let missing = |packed: &BTreeMap<u64, Vec<u8>>, below: u64| {
                seqs.iter()
                    .any(|seq| *seq >= first && *seq < below && !packed.contains_key(seq))
            };
            if row == 0 || !missing(&packed, earliest) {
                return Ok(packed);
            }
            let (seg, segment) = segment_of(segments, row)?;
            match segment.stage {
                Stage::Expired => {
                    return Err(StoreError::Compacted {
                        after: first - 1,
                        floor: earliest - 1,
                    });
                }
                Stage::Packed => {
                    let slice = self.slice(row, key, &mut indexes).await?;
                    let bytes = self
                        .packs
                        .get(&slice.name, slice.entry.offset, slice.entry.length)
                        .await?;
                    for frame in decode_pack_slice(&bytes, &slice.entry)? {
                        if frame.seq >= first
                            && !frame.chunks.is_empty()
                            && seqs.binary_search(&frame.seq).is_ok()
                        {
                            packed.insert(frame.seq, frame.chunks);
                        }
                    }
                    if slice.entry.first <= first {
                        return Ok(packed);
                    }
                    earliest = slice.entry.first;
                    row = slice.entry.prev;
                }
                Stage::Live => {
                    self.chunks_in(seg, key, row, first, list, &mut packed)
                        .await?;
                    if !missing(&packed, earliest) {
                        return Ok(packed);
                    }
                    let (seq, prev) = self.step(seg, key, row, first).await?;
                    if seq <= first {
                        return Ok(packed);
                    }
                    earliest = seq;
                    row = prev;
                }
            }
        }
    }

    async fn chunks_now(
        &self,
        session: &Session,
        keys: &[ChunkKey],
        sink: &mut dyn ChunkSink,
    ) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let key = session.key();
        let tip = self
            .durable(key)
            .await?
            .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
        let mut seqs: Vec<u64> = keys.iter().map(|chunk| chunk.seq).collect();
        seqs.sort_unstable();
        seqs.dedup();
        let mut list = String::from("[");
        for (at, seq) in seqs.iter().enumerate() {
            if at > 0 {
                list.push(',');
            }
            let _ = write!(list, "{seq}");
        }
        list.push(']');
        let packed = loop {
            let (segments, layout, _) = self.view(key).await?;
            match self.chunks_read(key, tip, &seqs, &list, &segments).await {
                Err(_) if self.layout() != layout => {}
                read => break read?,
            }
        };
        let mut gates: BTreeMap<u64, GateChunks<'_>> = BTreeMap::new();
        for (seq, bytes) in &packed {
            gates.insert(
                *seq,
                unpack_chunks(bytes)
                    .and_then(GateChunks::open)
                    .map_err(|error| invalid(error.to_string()))?,
            );
        }
        for chunk in keys {
            let (hash, body) = gates
                .get(&chunk.seq)
                .and_then(|gate| gate.get(usize::try_from(chunk.ord).ok()?))
                .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
            if hash != chunk.hash {
                return Err(invalid("a chunk row holds another hash"));
            }
            sink.chunk(*chunk, body)?;
        }
        Ok(())
    }

    async fn template_now(&self, digest: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.rows;
        let mut body = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid("mws_template answered more than one row"));
            }
            body = Some(blob(rows, columns, 0)?.into_owned());
            Ok(())
        };
        let statements = [SqlQuery {
            sql: self.statements().template,
            params: vec![SqlParam::Bytes(digest)],
        }];
        self.stream(SqlAccess::Read, "mws_template", &statements, &mut sink)
            .await?;
        Ok(body)
    }

    async fn put_template_now(&self, digest: &Hash, body: &[u8]) -> Result<(), StoreError> {
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        let statements = [SqlQuery {
            sql: self.statements().put_template,
            params: vec![SqlParam::Bytes(digest), SqlParam::Bytes(body)],
        }];
        self.stream(SqlAccess::Write, "mws_put_template", &statements, &mut sink)
            .await
    }

    async fn put_snapshot_now(&self, session: &Session, body: &[u8]) -> Result<(), StoreError> {
        if pack_mutated(PACK_MUTATION_SNAPSHOT_DROPPED) {
            return Ok(());
        }
        let key = snapshot_key(session);
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        let statements = [SqlQuery {
            sql: self.statements().put_snapshot,
            params: vec![SqlParam::Bytes(&key), SqlParam::Bytes(body)],
        }];
        self.stream(
            SqlAccess::Write,
            "mws_shard_put_snapshot",
            &statements,
            &mut sink,
        )
        .await
    }

    async fn put_snapshot_rows_now(
        &self,
        session: &Session,
        write: SnapshotRows<'_>,
    ) -> Result<bool, StoreError> {
        if pack_mutated(PACK_MUTATION_SNAPSHOT_DROPPED) {
            return Ok(false);
        }
        let statements = self.statements();
        let keys = SnapshotKeys::new(session, &write);
        if !write.fits(keys.key(), statements.per_byte, self.host.row_bytes_max()) {
            return Ok(false);
        }
        let sql = SnapshotSql {
            put: statements.put_snapshot,
            drop_one: statements.drop_snapshot_row,
            drop_range: statements.drop_snapshot_rows,
        };
        let bodies: Vec<_> = write.rows.iter().map(|(_, body)| body.read()).collect();
        let queries = keys.queries(write, &bodies, &sql);
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.stream(
            SqlAccess::Write,
            "mws_shard_put_snapshot",
            &queries,
            &mut sink,
        )
        .await?;
        Ok(true)
    }

    async fn snapshot_rows_now(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
    ) -> Result<(), StoreError> {
        let rows = self.rows;
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let mut each =
            |_: usize, columns: &[Option<&[u8]>]| snapshot_row(rows, prefix, columns, sink);
        let statements = [SqlQuery {
            sql: self.statements().snapshot_rows,
            params: vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
        }];
        self.stream(
            SqlAccess::Read,
            "mws_shard_snapshot",
            &statements,
            &mut each,
        )
        .await
    }

    async fn snapshot_now(&self, session: &Session) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.rows;
        let key = snapshot_key(session);
        let mut body = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid("mws_template answered more than one snapshot row"));
            }
            body = Some(blob(rows, columns, 0)?.into_owned());
            Ok(())
        };
        let statements = [SqlQuery {
            sql: self.statements().template,
            params: vec![SqlParam::Bytes(&key)],
        }];
        self.stream(
            SqlAccess::Read,
            "mws_shard_snapshot",
            &statements,
            &mut sink,
        )
        .await?;
        Ok(body)
    }
}

impl<H: Sql + ?Sized> GateStore for ShardGates<H> {
    fn keeps_snapshots(&self) -> bool {
        true
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(self.put_snapshot_now(session, body))
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(self.snapshot_now(session))
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(self.put_snapshot_rows_now(session, write))
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(self.snapshot_rows_now(session, sink))
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(self.claim_now(session))
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(self.tip_now(session))
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(self.append_now(session, head, gate))
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(self.live_now(session, sink))
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(self.live_after(session, after, sink))
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(self.chunks_now(session, keys, sink))
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(self.template_now(digest))
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(self.put_template_now(digest, body))
    }
}
