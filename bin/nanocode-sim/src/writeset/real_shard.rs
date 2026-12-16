use std::collections::BTreeMap;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
    StoreFuture,
};
use nanocode_gatelog::{self as gatelog, GateStore};
use nanocode_sync::{Atom, OrdMap, Slot, block_on};

use super::{
    Invariant, Run,
    disk::{Disk, Key},
    real_core,
    record::HASH_BYTES,
    store::{Appended, Audit, Chunk, Crashed, Fault, Head, Ops, Request, Side, Store, StoreMeter},
    workload::Workload,
};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    AcksBeforeFlush,
    RowPerFrame,
    IndexStale,
    SpillDropsBeforePut,
    PackIndexOffByOne,
    SpillDeletesRows,
}

pub const ALL: [Mutation; 6] = [
    Mutation::AcksBeforeFlush,
    Mutation::RowPerFrame,
    Mutation::IndexStale,
    Mutation::SpillDropsBeforePut,
    Mutation::PackIndexOffByOne,
    Mutation::SpillDeletesRows,
];

pub const COVERAGE: &[&str] = &[
    "shard_batched",
    "shard_cold_load",
    "shard_tips_loaded",
    "shard_spilled",
    "shard_split",
    "shard_flush_lost",
    "shard_flush_landed_unacked",
    "shard_binary",
    "shard_text",
    "shard_peers_matched",
    "shard_index_read",
    "shard_outlived_agent",
    "shard_rolled",
    "shard_spill",
    "shard_spill_packs",
    "shard_spill_failed",
    "shard_spill_retried",
    "shard_packed_read",
    "shard_expired",
    "shard_expire_retried",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        self.crate_mutation().name()
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::AcksBeforeFlush => Invariant::D1,
            Self::RowPerFrame => Invariant::D8,
            Self::IndexStale => Invariant::D1,
            Self::SpillDropsBeforePut => Invariant::D1,
            Self::PackIndexOffByOne => Invariant::D1,
            Self::SpillDeletesRows => Invariant::D8,
        }
    }

    const fn crate_mutation(self) -> gatelog::sim::Mutation {
        match self {
            Self::AcksBeforeFlush => gatelog::sim::Mutation::ShardAcksBeforeFlush,
            Self::RowPerFrame => gatelog::sim::Mutation::ShardRowPerFrame,
            Self::IndexStale => gatelog::sim::Mutation::ShardIndexStale,
            Self::SpillDropsBeforePut => gatelog::sim::Mutation::SpillDropsBeforePut,
            Self::PackIndexOffByOne => gatelog::sim::Mutation::PackIndexOffByOne,
            Self::SpillDeletesRows => gatelog::sim::Mutation::SpillDeletesRows,
        }
    }
}

const SESSION: &str = "write_set";
const LABEL: &str = "write_set_shard";
const PEERS: (u64, u64) = (1, 3);
const JOIN_ODDS: u64 = 2;
const SHARD_CRASH_ODDS: u64 = 2;
const FAULT_ODDS: u64 = 4;
const BINARY_ODDS: u64 = 2;
const TIPS_EVERY: (u64, u64) = (1, 6);
const DO_ROW_BYTES: u64 = 2 * 1024 * 1024;
const SMALL_ROW_BYTES: u64 = 96 * 1024;
const ROW_LIMITS: [u64; 2] = [DO_ROW_BYTES, SMALL_ROW_BYTES];
const PEER_GATE_BYTES: (u64, u64) = (16, 24 * 1024);
const PEER_ROOT_ODDS: u64 = 4;
const PEER_CHECK_ODDS: u64 = 2;
const ROW_FIXED_MAX: usize = "-9223372036854775808".len() + "{}".len();
const SEGMENT_ODDS: u64 = 4;
const MAINTAIN_ODDS: u64 = 6;
const PACK_BYTES: [u64; 3] = [1, 4 * 1024, 4 * 1024 * 1024];
const SPILL_FAULT_ODDS: u64 = 2;
const PUT_FAULT_AT: u64 = 2;
const EXPIRE_ODDS: u64 = 2;
const EXPIRE_FAULT_ODDS: u64 = 3;
const REOPEN_ODDS: u64 = 2;
const WAL: u8 = 1;
const DIR_FIELDS: usize = 8;

#[derive(Clone, Copy)]
enum Injected {
    Ops(Fault),
    Flush(Side),
}

const INJECTED: [Injected; 5] = [
    Injected::Ops(Fault::Uncertain(Side::Before)),
    Injected::Ops(Fault::Uncertain(Side::After)),
    Injected::Ops(Fault::Duplicate),
    Injected::Flush(Side::Before),
    Injected::Flush(Side::After),
];

#[derive(Clone)]
struct ShardRow {
    body: Arc<[u8]>,
    dir: Arc<[(i64, [i64; DIR_FIELDS])]>,
    tips: Option<Arc<[u8]>>,
}

#[derive(Clone, Default)]
struct Shard {
    rows: OrdMap<u64, ShardRow>,
    spills: OrdMap<(u64, i64), Arc<[u8]>>,
}

#[derive(Clone)]
struct PackRow {
    last: u64,
    seg: u64,
    name: String,
    at: u64,
    length: u64,
}

#[derive(Clone, Default)]
struct Tables {
    formats: OrdMap<String, u64>,
    sessions: OrdMap<i64, String>,
    templates: OrdMap<Vec<u8>, Arc<[u8]>>,
    segments: OrdMap<u64, (u64, u64, u64)>,
    shards: OrdMap<u8, Shard>,
    packs: OrdMap<u64, PackRow>,
}

#[derive(Clone)]
enum Op {
    Format(String, u64),
    Session(i64, String),
    Row(u8, u64, ShardRow),
    Spill(u8, u64, i64, Vec<u8>),
    Template(Vec<u8>, Vec<u8>),
    Create(u8),
    Drop(u8),
    Clear(u8, bool, u64),
    Segment(u64, u64, u64, u64),
    Pack(u64, PackRow),
    Forget(u64, u64),
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(
        &u32::try_from(bytes.len())
            .expect("a sim value fits u32")
            .to_le_bytes(),
    );
    out.extend_from_slice(bytes);
}

fn take_bytes<'b>(bytes: &'b [u8], at: &mut usize) -> &'b [u8] {
    let len = u32::from_le_bytes(bytes[*at..*at + 4].try_into().expect("four bytes")) as usize;
    let value = &bytes[*at + 4..*at + 4 + len];
    *at += 4 + len;
    value
}

fn dir_text(dir: &[(i64, [i64; DIR_FIELDS])]) -> String {
    let entries: Vec<String> = dir
        .iter()
        .map(|(key, fields)| {
            let fields: Vec<String> = fields.iter().map(i64::to_string).collect();
            format!("\"{key}\":[{}]", fields.join(","))
        })
        .collect();
    format!("{{{}}}", entries.join(","))
}

fn parse_dir(text: &str) -> Vec<(i64, [i64; DIR_FIELDS])> {
    let inner = text
        .strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
        .expect("a shard dir is a JSON object");
    if inner.is_empty() {
        return Vec::new();
    }
    inner
        .split("],")
        .map(|entry| {
            let entry = entry.strip_suffix(']').unwrap_or(entry);
            let (key, fields) = entry.split_once(":[").expect("a dir entry is key:[fields]");
            let key = key
                .strip_prefix('"')
                .and_then(|key| key.strip_suffix('"'))
                .expect("a dir key is quoted")
                .parse()
                .expect("a dir key is an integer");
            let fields: Vec<i64> = fields
                .split(',')
                .map(|field| field.parse().expect("a dir field is an integer"))
                .collect();
            (
                key,
                fields.try_into().expect("a dir entry has eight fields"),
            )
        })
        .collect()
}

fn parity(sql: &str) -> Option<u8> {
    ["mws_shard_spill_", "mws_shard_"].into_iter().find_map(|prefix| {
        sql.match_indices(prefix).find_map(|(at, _)| {
            sql[at + prefix.len()..]
                .chars()
                .next()
                .and_then(|digit| digit.to_digit(10))
                .and_then(|digit| u8::try_from(digit).ok())
        })
    })
}

fn put_word(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

impl Op {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Format(component, version) => {
                out.push(0);
                put_bytes(out, component.as_bytes());
                put_word(out, *version);
            }
            Self::Session(key, id) => {
                out.push(1);
                put_word(out, key.cast_unsigned());
                put_bytes(out, id.as_bytes());
            }
            Self::Row(table, id, row) => {
                out.push(2);
                out.push(*table);
                put_word(out, *id);
                put_bytes(out, &row.body);
                put_bytes(out, dir_text(&row.dir).as_bytes());
                out.push(u8::from(row.tips.is_some()));
                put_bytes(out, row.tips.as_deref().unwrap_or_default());
            }
            Self::Spill(table, row, session, piece) => {
                out.push(3);
                out.push(*table);
                put_word(out, *row);
                put_word(out, session.cast_unsigned());
                put_bytes(out, piece);
            }
            Self::Template(digest, body) => {
                out.push(4);
                put_bytes(out, digest);
                put_bytes(out, body);
            }
            Self::Create(table) => out.extend_from_slice(&[5, *table]),
            Self::Drop(table) => out.extend_from_slice(&[6, *table]),
            Self::Clear(table, spill, count) => {
                out.extend_from_slice(&[7, *table, u8::from(*spill)]);
                put_word(out, *count);
            }
            Self::Segment(seg, first, opened, state) => {
                out.push(8);
                put_word(out, *seg);
                put_word(out, *first);
                put_word(out, *opened);
                put_word(out, *state);
            }
            Self::Pack(first, pack) => {
                out.push(9);
                put_word(out, *first);
                put_word(out, pack.last);
                put_word(out, pack.seg);
                put_bytes(out, pack.name.as_bytes());
                put_word(out, pack.at);
                put_word(out, pack.length);
            }
            Self::Forget(seg, count) => {
                out.push(10);
                put_word(out, *seg);
                put_word(out, *count);
            }
        }
    }

    const fn billed(&self) -> u64 {
        match self {
            Self::Create(_) | Self::Drop(_) => 0,
            Self::Clear(_, _, count) | Self::Forget(_, count) => *count,
            _ => 1,
        }
    }
}

impl Shard {
    fn walk(&self, key: i64, row: u64, first: i64) -> Vec<(u64, Option<[i64; DIR_FIELDS]>)> {
        let mut walked = Vec::new();
        let mut id = row;
        while let Some(found) = self.rows.get(&id) {
            let entry = found
                .dir
                .iter()
                .find(|(at, _)| *at == key)
                .map(|(_, fields)| *fields);
            walked.push((id, entry));
            match entry {
                Some(fields) if fields[1] > first => id = fields[0].cast_unsigned(),
                _ => break,
            }
        }
        walked.sort_by_key(|(id, _)| *id);
        walked.dedup_by_key(|(id, _)| *id);
        walked
    }
}

impl Tables {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Format(component, version) => {
                self.formats.insert(component, version);
            }
            Op::Session(key, id) => {
                if !self.sessions.contains_key(&key) {
                    self.sessions.insert(key, id);
                }
            }
            Op::Row(table, id, row) => {
                if let Some(shard) = self.shards.get_mut(&table) {
                    shard.rows.insert(id, row);
                }
            }
            Op::Spill(table, row, session, piece) => {
                if let Some(shard) = self.shards.get_mut(&table) {
                    let mut body = shard
                        .spills
                        .get(&(row, session))
                        .map(|body| body.to_vec())
                        .unwrap_or_default();
                    body.extend_from_slice(&piece);
                    shard.spills.insert((row, session), Arc::from(body));
                }
            }
            Op::Template(digest, body) => {
                if !self.templates.contains_key(&digest) {
                    self.templates.insert(digest, Arc::from(body));
                }
            }
            Op::Create(table) => {
                self.shards.insert(table, Shard::default());
            }
            Op::Drop(table) => {
                self.shards.remove(&table);
            }
            Op::Clear(table, spill, _) => {
                if let Some(shard) = self.shards.get_mut(&table) {
                    if spill {
                        shard.spills = OrdMap::default();
                    } else {
                        shard.rows = OrdMap::default();
                    }
                }
            }
            Op::Segment(seg, first, opened, state) => {
                self.segments.insert(seg, (first, opened, state));
            }
            Op::Pack(first, pack) => {
                self.packs.insert(first, pack);
            }
            Op::Forget(seg, _) => {
                let keys: Vec<u64> = self
                    .packs
                    .iter()
                    .filter(|(_, pack)| pack.seg == seg)
                    .map(|(key, _)| *key)
                    .collect();
                for key in keys {
                    self.packs.remove(&key);
                }
            }
        }
    }

    fn replay(disk: &Disk) -> Self {
        let mut tables = Self::default();
        for (_, record) in disk.table(WAL, 0) {
            let mut at = 0;
            while at < record.len() {
                let tag = record[at];
                at += 1;
                let word = |at: &mut usize| {
                    let value =
                        u64::from_le_bytes(record[*at..*at + 8].try_into().expect("eight bytes"));
                    *at += 8;
                    value
                };
                let byte = |at: &mut usize| {
                    let value = record[*at];
                    *at += 1;
                    value
                };
                let text = |at: &mut usize| {
                    String::from_utf8(take_bytes(record, at).to_vec()).expect("UTF-8")
                };
                let op = match tag {
                    0 => {
                        let component = text(&mut at);
                        Op::Format(component, word(&mut at))
                    }
                    1 => {
                        let key = word(&mut at).cast_signed();
                        Op::Session(key, text(&mut at))
                    }
                    2 => {
                        let table = byte(&mut at);
                        let id = word(&mut at);
                        let body = take_bytes(record, &mut at).to_vec();
                        let dir = parse_dir(&text(&mut at));
                        let tipped = byte(&mut at) == 1;
                        let tips = take_bytes(record, &mut at).to_vec();
                        Op::Row(
                            table,
                            id,
                            ShardRow {
                                body: Arc::from(body),
                                dir: Arc::from(dir),
                                tips: tipped.then(|| Arc::from(tips)),
                            },
                        )
                    }
                    3 => {
                        let table = byte(&mut at);
                        let row = word(&mut at);
                        let session = word(&mut at).cast_signed();
                        Op::Spill(table, row, session, take_bytes(record, &mut at).to_vec())
                    }
                    4 => {
                        let digest = take_bytes(record, &mut at).to_vec();
                        Op::Template(digest, take_bytes(record, &mut at).to_vec())
                    }
                    5 => Op::Create(byte(&mut at)),
                    6 => Op::Drop(byte(&mut at)),
                    7 => {
                        let table = byte(&mut at);
                        let spill = byte(&mut at) == 1;
                        Op::Clear(table, spill, word(&mut at))
                    }
                    8 => {
                        let seg = word(&mut at);
                        let first = word(&mut at);
                        let opened = word(&mut at);
                        Op::Segment(seg, first, opened, word(&mut at))
                    }
                    9 => {
                        let first = word(&mut at);
                        let last = word(&mut at);
                        let seg = word(&mut at);
                        let name = text(&mut at);
                        let pack_at = word(&mut at);
                        let length = word(&mut at);
                        Op::Pack(
                            first,
                            PackRow {
                                last,
                                seg,
                                name,
                                at: pack_at,
                                length,
                            },
                        )
                    }
                    _ => {
                        let seg = word(&mut at);
                        Op::Forget(seg, word(&mut at))
                    }
                };
                tables.apply(op);
            }
        }
        tables
    }

    fn holds(&self, key: i64, seq: i64) -> bool {
        self.shards.values().any(|shard| {
            shard.rows.values().any(|row| {
                row.dir
                    .iter()
                    .any(|(at, fields)| *at == key && fields[1] == seq)
            })
        })
    }

    fn stray(&self) -> Option<u8> {
        self.shards.keys().copied().find(|table| {
            !self.segments.iter().any(|(seg, (_, _, state))| {
                *state == 0 && seg % 2 == u64::from(*table)
            })
        })
    }
}

#[derive(Clone, Copy)]
enum Params<'p> {
    Text(&'p [&'p str]),
    Typed(&'p [SqlParam<'p>]),
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("hex is ASCII"), 16).expect("hex")
        })
        .collect()
}

impl Params<'_> {
    fn int(self, at: usize) -> i64 {
        match self {
            Self::Text(params) => params[at].parse().expect("ShardGates sends integers"),
            Self::Typed(params) => match params[at] {
                SqlParam::Int(value) => value,
                other => panic!("ShardGates sent {other:?} for an integer"),
            },
        }
    }

    fn text(self, at: usize) -> String {
        match self {
            Self::Text(params) => params[at].to_owned(),
            Self::Typed(params) => match params[at] {
                SqlParam::Text(text) => text.to_owned(),
                other => panic!("ShardGates sent {other:?} for text"),
            },
        }
    }

    fn bytes(self, at: usize) -> Vec<u8> {
        match self {
            Self::Text(params) => unhex(params[at]),
            Self::Typed(params) => match params[at] {
                SqlParam::Bytes(bytes) => bytes.to_vec(),
                other => panic!("ShardGates sent {other:?} for bytes"),
            },
        }
    }
}

type Cells = Vec<Option<Vec<u8>>>;

#[derive(Default)]
struct Flush {
    rows: u64,
    pieces: u64,
    frames: u64,
    written: Vec<ShardRow>,
}

struct Home {
    disk: Disk,
    tables: Tables,
    fault: Option<(&'static str, Side)>,
    spills: Vec<(u64, u64)>,
    binary: bool,
    flushes: Vec<Flush>,
    returned: u64,
    tips_loaded: u64,
    index_reads: u64,
}

impl Home {
    fn int(value: i64) -> Option<Vec<u8>> {
        Some(value.to_string().into_bytes())
    }

    fn blob(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        Some(if self.binary {
            bytes.to_vec()
        } else {
            bytes
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>()
                .into_bytes()
        })
    }

    fn statement(
        &self,
        next: &mut Tables,
        ops: &mut Vec<Op>,
        sql: &str,
        params: Params<'_>,
    ) -> Result<Vec<Cells>, StoreError> {
        let mut put = |next: &mut Tables, op: Op| {
            next.apply(op.clone());
            ops.push(op);
        };
        let none = Ok(Vec::new());
        if sql.contains("nanocode_formats") {
            if sql.starts_with("SELECT CAST(version AS TEXT)") {
                return Ok(next
                    .formats
                    .get(&params.text(0))
                    .map(|version| vec![Self::int(version.cast_signed())])
                    .into_iter()
                    .collect());
            }
            if sql.starts_with("INSERT INTO nanocode_formats") {
                put(next, Op::Format(params.text(0), params.int(1).cast_unsigned()));
            }
            return none;
        }
        if sql.starts_with("CREATE TABLE") {
            let Some(table) = parity(sql) else {
                return none;
            };
            if sql.contains("mws_shard_spill_") {
                return none;
            }
            if next.shards.contains_key(&table) {
                if sql.starts_with("CREATE TABLE IF NOT EXISTS") {
                    return none;
                }
                return Err(StoreError::Backend(format!(
                    "table mws_shard_{table} already exists"
                )));
            }
            put(next, Op::Create(table));
            return none;
        }
        if sql.starts_with("DROP TABLE") {
            let Some(table) = parity(sql) else {
                return none;
            };
            if sql.contains("mws_shard_spill_") {
                return none;
            }
            if !next.shards.contains_key(&table) {
                return Err(StoreError::Backend(format!(
                    "no such table: mws_shard_{table}"
                )));
            }
            put(next, Op::Drop(table));
            return none;
        }
        if sql.starts_with("INSERT INTO mws_shard_segment") {
            if sql.contains("VALUES (1, 1, CAST(?1") {
                if !next.segments.contains_key(&1) {
                    put(next, Op::Segment(1, 1, params.int(0).cast_unsigned(), 0));
                }
                return none;
            }
            let seg = params.int(0).cast_unsigned();
            if next.segments.contains_key(&seg) {
                return Err(StoreError::Backend(
                    "UNIQUE constraint failed: mws_shard_segment.seg".to_owned(),
                ));
            }
            put(
                next,
                Op::Segment(
                    seg,
                    params.int(1).cast_unsigned(),
                    params.int(2).cast_unsigned(),
                    0,
                ),
            );
            return none;
        }
        if sql.starts_with("UPDATE mws_shard_segment") {
            let seg = params.int(0).cast_unsigned();
            let packing = sql.contains("state = 1");
            if let Some((first, opened, state)) = next.segments.get(&seg).copied()
                && (!packing || state == 0)
            {
                put(next, Op::Segment(seg, first, opened, if packing { 1 } else { 2 }));
            }
            return none;
        }
        if sql.starts_with("SELECT CAST(seg AS TEXT)") {
            return Ok(next
                .segments
                .iter()
                .map(|(seg, (first, _, state))| {
                    vec![
                        Self::int(seg.cast_signed()),
                        Self::int(first.cast_signed()),
                        Self::int(state.cast_signed()),
                    ]
                })
                .collect());
        }
        if sql.starts_with("INSERT INTO mws_shard_pack") {
            let first = params.int(0).cast_unsigned();
            if next.packs.contains_key(&first) {
                return Err(StoreError::Backend(
                    "UNIQUE constraint failed: mws_shard_pack.first".to_owned(),
                ));
            }
            let pack = PackRow {
                last: params.int(1).cast_unsigned(),
                seg: params.int(2).cast_unsigned(),
                name: params.text(3),
                at: params.int(4).cast_unsigned(),
                length: params.int(5).cast_unsigned(),
            };
            put(next, Op::Pack(first, pack));
            return none;
        }
        if sql.starts_with("SELECT name, CAST(at AS TEXT)") {
            return Ok(next
                .packs
                .range(..=params.int(0).cast_unsigned())
                .next_back()
                .map(|(_, pack)| {
                    vec![
                        Some(pack.name.clone().into_bytes()),
                        Self::int(pack.at.cast_signed()),
                        Self::int(pack.length.cast_signed()),
                        Self::int(pack.last.cast_signed()),
                    ]
                })
                .into_iter()
                .collect());
        }
        if sql.starts_with("SELECT name FROM mws_shard_pack") {
            let seg = params.int(0).cast_unsigned();
            return Ok(next
                .packs
                .values()
                .filter(|pack| pack.seg == seg)
                .map(|pack| vec![Some(pack.name.clone().into_bytes())])
                .collect());
        }
        if sql.starts_with("DELETE FROM mws_shard_pack") {
            let seg = params.int(0).cast_unsigned();
            let count = next.packs.values().filter(|pack| pack.seg == seg).count() as u64;
            put(next, Op::Forget(seg, count));
            return none;
        }
        if sql.starts_with("INSERT INTO mws_shard_session") {
            let key = params.int(0);
            if !next.sessions.contains_key(&key) {
                put(next, Op::Session(key, params.text(1)));
            }
            return none;
        }
        if sql.starts_with("SELECT id FROM mws_shard_session") {
            return Ok(next
                .sessions
                .get(&params.int(0))
                .map(|id| vec![Some(id.clone().into_bytes())])
                .into_iter()
                .collect());
        }
        if sql.starts_with("INSERT INTO mws_template") {
            let digest = params.bytes(0);
            if !next.templates.contains_key(&digest) {
                put(next, Op::Template(digest, params.bytes(1)));
            }
            return none;
        }
        if sql.contains("FROM mws_template") {
            return Ok(next
                .templates
                .get(&params.bytes(0))
                .map(|body| vec![self.blob(body)])
                .into_iter()
                .collect());
        }
        let Some(table) = parity(sql) else {
            return Err(StoreError::Backend(format!(
                "the sim SQLite has no statement {sql}"
            )));
        };
        let Some(shard) = next.shards.get(&table).cloned() else {
            return Err(StoreError::Backend(format!(
                "no such table: mws_shard_{table}"
            )));
        };
        let last = shard.rows.get_max().map_or(0, |(id, _)| *id).cast_signed();
        let slice = |row: &ShardRow, off: i64, len: i64| -> Vec<u8> {
            if off == 0 {
                return Vec::new();
            }
            let start = usize::try_from(off - 1).expect("an offset");
            row.body[start..start + usize::try_from(len).expect("a length")].to_vec()
        };
        if sql.starts_with("DELETE FROM") {
            let spill = sql.contains("mws_shard_spill_");
            let count = if spill {
                shard.spills.len()
            } else {
                shard.rows.len()
            };
            put(next, Op::Clear(table, spill, count as u64));
            return none;
        }
        if sql.starts_with("SELECT CAST(coalesce(max(id), 0) AS TEXT)") {
            return Ok(vec![vec![Self::int(last)]]);
        }
        if sql.contains("tips IS NOT NULL") {
            let from = last - params.int(0);
            return Ok(shard
                .rows
                .iter()
                .rev()
                .take_while(|(id, _)| id.cast_signed() > from)
                .find_map(|(id, row)| {
                    row.tips
                        .as_ref()
                        .map(|tips| vec![Self::int(id.cast_signed()), self.blob(tips)])
                })
                .into_iter()
                .collect());
        }
        if sql.starts_with("WITH c AS") {
            let after = params.int(0).cast_unsigned();
            let bytes = params.int(1).cast_unsigned();
            let mut run = 0;
            let mut found = None;
            for (id, row) in shard.rows.range(after + 1..) {
                run += row.body.len() as u64
                    + shard
                        .spills
                        .iter()
                        .filter(|((at, _), _)| at == id)
                        .map(|(_, body)| body.len() as u64)
                        .sum::<u64>();
                found = Some(*id);
                if run >= bytes {
                    break;
                }
            }
            return Ok(found
                .map(|id| vec![Self::int(id.cast_signed())])
                .into_iter()
                .collect());
        }
        if sql.contains("AND s.id <= CAST(?2 AS INTEGER)") {
            let (after, upto) = (params.int(0).cast_unsigned(), params.int(1).cast_unsigned());
            return Ok(shard
                .rows
                .range(after + 1..=upto)
                .flat_map(|(id, row)| {
                    row.dir.iter().map(move |(key, fields)| {
                        vec![
                            Self::int(*key),
                            Self::int(fields[1]),
                            Self::int(fields[0]),
                            Self::int(id.cast_signed()),
                            self.blob(&slice(row, fields[4], fields[5])),
                            self.blob(&slice(row, fields[6], fields[7])),
                            Self::int(fields[6]),
                            Self::int(fields[7]),
                        ]
                    })
                })
                .collect());
        }
        if sql.contains("json_each(s.dir) j WHERE s.id >") {
            let from = last - params.int(0);
            return Ok(shard
                .rows
                .iter()
                .filter(|(id, _)| id.cast_signed() > from)
                .flat_map(|(id, row)| {
                    row.dir.iter().map(move |(key, fields)| {
                        vec![
                            Self::int(id.cast_signed()),
                            Self::int(*key),
                            Self::int(fields[1]),
                            Self::int(fields[2]),
                            Self::int(fields[3]),
                        ]
                    })
                })
                .collect());
        }
        if sql.starts_with("SELECT CAST(row AS TEXT), CAST(session AS TEXT)") {
            let (after, upto) = (params.int(0).cast_unsigned(), params.int(1).cast_unsigned());
            let mut pieces: Vec<_> = shard
                .spills
                .iter()
                .filter(|((row, _), _)| *row > after && *row <= upto)
                .collect();
            pieces.sort_by_key(|((row, session), _)| (*session, *row));
            return Ok(pieces
                .into_iter()
                .map(|((row, session), body)| {
                    vec![
                        Self::int(row.cast_signed()),
                        Self::int(*session),
                        self.blob(body),
                    ]
                })
                .collect());
        }
        if sql.starts_with("INSERT INTO mws_shard_spill_") {
            put(
                next,
                Op::Spill(
                    table,
                    params.int(0).cast_unsigned(),
                    params.int(1),
                    params.bytes(3),
                ),
            );
            return none;
        }
        if sql.starts_with("INSERT INTO mws_shard_") {
            let id = params.int(0).cast_unsigned();
            if next.shards.values().any(|shard| shard.rows.contains_key(&id)) {
                return Err(StoreError::Backend(format!(
                    "UNIQUE constraint failed: mws_shard_{table}.id"
                )));
            }
            let tips = params.bytes(3);
            let row = ShardRow {
                body: Arc::from(params.bytes(1)),
                dir: Arc::from(parse_dir(&params.text(2))),
                tips: (!tips.is_empty()).then(|| Arc::from(tips)),
            };
            put(next, Op::Row(table, id, row));
            return none;
        }
        if sql.contains("FROM json_each(?1) j JOIN mws_shard_") {
            let list = params.text(0);
            let inner = list
                .strip_prefix('[')
                .and_then(|list| list.strip_suffix(']'))
                .expect("a spot list");
            return Ok(inner
                .split("],[")
                .filter(|spot| !spot.is_empty())
                .filter_map(|spot| {
                    let fields: Vec<i64> = spot
                        .trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .map(|field| field.parse().expect("a spot field"))
                        .collect();
                    shard
                        .rows
                        .get(&fields[0].cast_unsigned())
                        .map(|row| vec![self.blob(&slice(row, fields[1], fields[2]))])
                })
                .collect());
        }
        if sql.starts_with("WITH RECURSIVE") {
            let path = params.text(0);
            let key: i64 = path
                .strip_prefix("$.\"")
                .and_then(|path| path.strip_suffix('"'))
                .expect("a dir path names one key")
                .parse()
                .expect("a dir key is an integer");
            let walked = shard.walk(key, params.int(1).cast_unsigned(), params.int(2));
            let listed = |fields: &[i64; DIR_FIELDS]| {
                let list = params.text(3);
                list.trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .filter(|seq| !seq.is_empty())
                    .any(|seq| seq.parse::<i64>().expect("a listed seq") == fields[1])
            };
            if sql.contains("mws_shard_spill_") {
                let session = params.int(4);
                return Ok(walked
                    .iter()
                    .filter_map(|(id, fields)| {
                        fields
                            .filter(|fields| fields[6] == 0 && listed(fields))
                            .map(|fields| (id, fields))
                    })
                    .filter_map(|(id, fields)| {
                        shard
                            .spills
                            .get(&(*id, session))
                            .map(|body| vec![Self::int(fields[1]), self.blob(body)])
                    })
                    .collect());
            }
            if sql.contains("'[6]') > 0") {
                return Ok(walked
                    .iter()
                    .filter_map(|(id, fields)| {
                        fields
                            .filter(|fields| fields[6] > 0 && listed(fields))
                            .map(|fields| (id, fields))
                    })
                    .map(|(id, fields)| {
                        vec![
                            Self::int(fields[1]),
                            self.blob(&slice(&shard.rows[id], fields[6], fields[7])),
                        ]
                    })
                    .collect());
            }
            if sql.contains("LIMIT 1") {
                return Ok(walked
                    .first()
                    .map(|(_, fields)| match fields {
                        Some(fields) => vec![Self::int(fields[1]), Self::int(fields[0])],
                        None => vec![None, None],
                    })
                    .into_iter()
                    .collect());
            }
            return Ok(walked
                .iter()
                .map(|(id, fields)| match fields {
                    Some(fields) => vec![
                        Self::int(fields[1]),
                        self.blob(&slice(&shard.rows[id], fields[4], fields[5])),
                        Self::int(id.cast_signed()),
                        Self::int(fields[4]),
                        Self::int(fields[5]),
                        Self::int(fields[0]),
                    ],
                    None => vec![None, None, Self::int(id.cast_signed()), None, None, None],
                })
                .collect());
        }
        Err(StoreError::Backend(format!(
            "the sim SQLite has no statement {sql}"
        )))
    }

    fn run(
        &mut self,
        operation: &str,
        statements: &[(&str, Params<'_>)],
    ) -> Result<Vec<Vec<Cells>>, StoreError> {
        let flush = operation == "mws_shard_flush";
        let fault = match self.fault {
            Some((at, side)) if at == operation => {
                self.fault = None;
                Some(side)
            }
            _ => None,
        };
        if fault == Some(Side::Before) {
            return Err(StoreError::Backend(format!(
                "the sim SQLite lost {operation} before it ran"
            )));
        }
        let mut next = self.tables.clone();
        let mut ops = Vec::new();
        let mut answers = Vec::with_capacity(statements.len());
        for (sql, params) in statements {
            let answer = self.statement(&mut next, &mut ops, sql, *params)?;
            if sql.contains("tips IS NOT NULL") && !answer.is_empty() {
                self.tips_loaded += 1;
            }
            if sql.contains("FROM json_each(?1) j JOIN mws_shard_") && !answer.is_empty() {
                self.index_reads += 1;
            }
            answers.push(answer);
        }
        if !ops.is_empty() {
            if flush {
                self.flushes.push(Flush {
                    rows: ops.iter().filter(|op| matches!(op, Op::Row(..))).count() as u64,
                    pieces: ops.iter().filter(|op| matches!(op, Op::Spill(..))).count() as u64,
                    frames: ops
                        .iter()
                        .map(|op| match op {
                            Op::Row(_, _, row) => row.dir.len() as u64,
                            _ => 0,
                        })
                        .sum(),
                    written: ops
                        .iter()
                        .filter_map(|op| match op {
                            Op::Row(_, _, row) => Some(row.clone()),
                            _ => None,
                        })
                        .collect(),
                });
            }
            if operation == "mws_shard_spill" {
                self.spills.push((
                    ops.iter().filter(|op| matches!(op, Op::Pack(..))).count() as u64,
                    ops.iter().map(Op::billed).sum(),
                ));
            }
            let mut record = Vec::new();
            for op in &ops {
                op.encode(&mut record);
            }
            let at = self
                .disk
                .table(WAL, 0)
                .next_back()
                .map_or(0, |(key, _)| key.a + 1);
            self.disk.put(
                Key {
                    table: WAL,
                    a: at,
                    b: 0,
                },
                record,
            );
            self.disk.sync();
        }
        self.tables = next;
        self.returned += answers.iter().map(|rows| rows.len() as u64).sum::<u64>();
        if fault == Some(Side::After) {
            return Err(StoreError::Backend(format!(
                "the sim SQLite committed {operation} and lost the answer"
            )));
        }
        Ok(answers)
    }
}

#[derive(Default)]
struct SimLite {
    home: Slot<Home>,
}

impl SimLite {
    fn answer(
        &self,
        operation: &str,
        statements: &[(&str, Params<'_>)],
    ) -> Result<Vec<Vec<Cells>>, StoreError> {
        let mut home = self
            .home
            .take()
            .ok_or_else(|| StoreError::Backend("no disk is lent to the sim SQLite".to_owned()))?;
        let answer = home.run(operation, statements);
        self.home.put(home);
        answer
    }

    fn text<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            let bound: Vec<(&str, Params<'_>)> = statements
                .iter()
                .map(|statement| (statement.sql, Params::Text(&statement.params)))
                .collect();
            let answers = self.answer(operation, &bound)?;
            Ok(answers
                .into_iter()
                .map(|rows| {
                    rows.into_iter()
                        .map(|cells| {
                            cells
                                .into_iter()
                                .map(|cell| {
                                    cell.map(|bytes| String::from_utf8(bytes).expect("text cells"))
                                })
                                .collect()
                        })
                        .collect()
                })
                .collect())
        })
    }
}

struct TextLite {
    lite: Arc<SimLite>,
    limit: u64,
}

impl Sql for TextLite {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.lite.text(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn row_bytes_max(&self) -> Option<u64> {
        Some(self.limit)
    }
}

struct BinaryLite {
    lite: Arc<SimLite>,
    limit: u64,
}

impl Sql for BinaryLite {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.lite.text(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn row_bytes_max(&self) -> Option<u64> {
        Some(self.limit)
    }

    fn binary_rows(&self) -> bool {
        true
    }

    fn stream<'a>(
        &'a self,
        _access: SqlAccess,
        _settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let bound: Vec<(&str, Params<'_>)> = statements
                .iter()
                .map(|statement| (statement.sql, Params::Typed(&statement.params)))
                .collect();
            let answers = self.lite.answer(operation, &bound)?;
            for (at, rows) in answers.iter().enumerate() {
                for cells in rows {
                    let columns: Vec<Option<&[u8]>> = cells.iter().map(Option::as_deref).collect();
                    sink.row(at, &columns)?;
                }
            }
            Ok(())
        })
    }
}

fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

struct Peer {
    session: gatelog::Session,
    head: gatelog::Head,
    landed: Vec<Vec<u8>>,
    root: Option<u64>,
}

impl Peer {
    fn land(&mut self, gate: &gatelog::Encoded, seg: u64) {
        if gate.header.kind == gatelog::Kind::Compaction {
            self.landed.clear();
        }
        self.landed.push(gate.bytes.clone());
        if self.landed.len() == 1 {
            self.root = Some(seg);
        }
    }
}

#[derive(Clone, Default)]
struct Objects {
    packs: OrdMap<String, Arc<[u8]>>,
    fail_put: Option<u64>,
    fail_delete: bool,
    rewritten: Vec<String>,
    slices: u64,
}

struct SimPacks {
    objects: Atom<Objects>,
}

impl gatelog::PackStore for SimPacks {
    fn put<'a>(&'a self, name: &'a str, bytes: &'a [u8]) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.objects.update(|objects| {
                match objects.fail_put {
                    Some(0) => {
                        objects.fail_put = None;
                        return Err(StoreError::Backend(format!("the sim pack store lost {name}")));
                    }
                    Some(left) => objects.fail_put = Some(left - 1),
                    None => {}
                }
                if objects
                    .packs
                    .get(name)
                    .is_some_and(|old| old.as_ref() != bytes)
                {
                    objects.rewritten.push(name.to_owned());
                }
                objects.packs.insert(name.to_owned(), Arc::from(bytes));
                Ok(())
            })
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a str,
        at: u64,
        length: u64,
    ) -> StoreFuture<'a, Result<Vec<u8>, StoreError>> {
        Box::pin(async move {
            let found = self.objects.read(|objects| {
                let pack = objects.packs.get(name)?;
                let start = usize::try_from(at).ok()?;
                let end = start.checked_add(usize::try_from(length).ok()?)?;
                pack.get(start..end).map(<[u8]>::to_vec)
            });
            self.objects.update(|objects| objects.slices += 1);
            found.ok_or_else(|| {
                StoreError::Backend(format!("the sim pack store has no {name} [{at}, +{length})"))
            })
        })
    }

    fn delete<'a>(&'a self, name: &'a str) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.objects.update(|objects| {
                if std::mem::take(&mut objects.fail_delete) {
                    return Err(StoreError::Backend(format!(
                        "the sim pack store lost the delete of {name}"
                    )));
                }
                objects.packs.remove(name);
                Ok(())
            })
        })
    }
}

type Seen = (
    Vec<Result<Vec<(u64, Vec<u8>)>, String>>,
    Result<Vec<Vec<u8>>, String>,
);

struct RealShard {
    home: Option<Home>,
    lite: Arc<SimLite>,
    host: Arc<dyn Sql>,
    shard: gatelog::ShardGates<dyn Sql>,
    packs: Arc<SimPacks>,
    policy: gatelog::ShardPolicy,
    segmented: bool,
    pack_bytes: NonZeroU64,
    seg: u64,
    closed: Option<u64>,
    packed: Vec<u64>,
    main_root: Option<u64>,
    clock: u64,
    rolls: u64,
    spilled: u64,
    expired: u64,
    session: gatelog::Session,
    peers: Vec<Peer>,
    ops: Ops,
    rng: Rng,
    instance: u64,
    deferred: bool,
    touched: bool,
    chunks: BTreeMap<[u8; HASH_BYTES], (u64, u32)>,
    limit: u64,
    binary: bool,
    seed: u64,
    checked: Vec<Invariant>,
    wrong: Vec<(Invariant, String)>,
    covered: Vec<&'static str>,
}

fn open_shard(
    host: &Arc<dyn Sql>,
    packs: &Arc<SimPacks>,
    policy: gatelog::ShardPolicy,
    clock: u64,
) -> gatelog::ShardGates<dyn Sql> {
    let packs: Arc<dyn gatelog::PackStore> = Arc::clone(packs) as Arc<dyn gatelog::PackStore>;
    block_on(gatelog::ShardGates::open(Arc::clone(host), packs, policy, clock))
        .expect("the sim SQLite takes the shard schema")
}

impl RealShard {
    fn open(seed: u64, disk: Disk, tables: Tables) -> Self {
        let mut rng = Rng::derive(seed, LABEL);
        let binary = rng.below(BINARY_ODDS) == 0;
        let limit = ROW_LIMITS[rng.pick(ROW_LIMITS.len())];
        let policy = gatelog::ShardPolicy {
            tips_every: NonZeroU64::new(rng.range(TIPS_EVERY.0, TIPS_EVERY.1))
                .expect("a positive tips interval"),
        };
        let segmented = rng.below(SEGMENT_ODDS) != 0;
        let pack_bytes = NonZeroU64::new(PACK_BYTES[rng.pick(PACK_BYTES.len())])
            .expect("a positive pack size");
        let seg = tables.segments.get_max().map_or(1, |(seg, _)| *seg);
        let packs = Arc::new(SimPacks {
            objects: Atom::new(Objects::default()),
        });
        let lite = Arc::new(SimLite::default());
        let host: Arc<dyn Sql> = if binary {
            Arc::new(BinaryLite {
                lite: Arc::clone(&lite),
                limit,
            })
        } else {
            Arc::new(TextLite {
                lite: Arc::clone(&lite),
                limit,
            })
        };
        lite.home.put(Home {
            tables,
            disk,
            fault: None,
            spills: Vec::new(),
            tips_loaded: 0,
            index_reads: 0,
            binary,
            flushes: Vec::new(),
            returned: 0,
        });
        let shard = open_shard(&host, &packs, policy, 0);
        let peers = (0..rng.range(PEERS.0, PEERS.1))
            .map(|at| Peer {
                session: gatelog::Session::new(format!("{SESSION}-peer-{at}")),
                head: gatelog::Head::default(),
                landed: Vec::new(),
                root: None,
            })
            .collect();
        let home = lite.home.take();
        let mut store = Self {
            home,
            lite,
            host,
            shard,
            packs,
            policy,
            segmented,
            pack_bytes,
            seg,
            closed: None,
            packed: Vec::new(),
            main_root: None,
            clock: 0,
            rolls: 0,
            spilled: 0,
            expired: 0,
            session: gatelog::Session::new(SESSION),
            peers,
            ops: Ops::new(),
            rng,
            instance: 0,
            deferred: false,
            touched: false,
            chunks: BTreeMap::new(),
            limit,
            binary,
            seed,
            checked: Vec::new(),
            wrong: Vec::new(),
            covered: vec![if binary { "shard_binary" } else { "shard_text" }],
        };
        for at in 0..store.peers.len() {
            let head = store
                .lend(async |shard, peers: &[Peer], _| shard.claim(&peers[at].session).await)
                .expect("the shard claims its peers")
                .expect("a peer claims");
            store.peers[at].head = head;
        }
        store
    }

    fn home(&mut self) -> &mut Home {
        self.home
            .as_mut()
            .expect("the disk is home between statements")
    }

    fn lend<T>(
        &mut self,
        call: impl AsyncFnOnce(&gatelog::ShardGates<dyn Sql>, &[Peer], &gatelog::Session) -> T,
    ) -> Result<T, Crashed> {
        let home = self
            .home
            .take()
            .expect("the disk is home between statements");
        self.lite.home.put(home);
        let answer = block_on(call(&self.shard, &self.peers, &self.session));
        self.home = self.lite.home.take();
        Ok(answer)
    }

    fn settle(&mut self) {
        if std::mem::take(&mut self.deferred) {
            let _ = self.lend(async |shard, _, _| shard.flush().await);
        }
    }

    fn reopen(&mut self) {
        let home = self
            .home
            .take()
            .expect("the disk is home between statements");
        self.lite.home.put(Home {
            tables: Tables::replay(&home.disk),
            ..home
        });
        self.shard = open_shard(&self.host, &self.packs, self.policy, self.clock);
        self.home = self.lite.home.take();
        self.deferred = false;
        self.covered.push("shard_cold_load");
        for at in 0..self.peers.len() {
            let tip = self
                .lend(async |shard, peers: &[Peer], _| shard.tip(&peers[at].session).await)
                .expect("the shard lends")
                .expect("a peer tip reads")
                .expect("a peer was claimed");
            self.peers[at].head = tip.head;
        }
    }

    fn peer_gate(&mut self) -> Vec<u8> {
        let len = self.rng.range(PEER_GATE_BYTES.0, PEER_GATE_BYTES.1);
        (0..len)
            .map(|_| u8::try_from(self.rng.below(256)).expect("a byte"))
            .collect()
    }

    fn land(&mut self, request: &Request, meter: &mut StoreMeter) -> Appended {
        let joined: Vec<usize> = (0..self.peers.len())
            .filter(|_| self.rng.below(JOIN_ODDS) == 0)
            .collect();
        let peer_gates: Vec<(usize, gatelog::Encoded)> = joined
            .iter()
            .map(|&at| {
                let head = self.peers[at].head;
                let bytes = self.peer_gate();
                let root = self.rng.below(PEER_ROOT_ODDS) == 0;
                (at, encoded(head.next(), root, bytes, &[]))
            })
            .collect();
        let mine = encoded(
            request.seq,
            request.root,
            request.gate.clone(),
            &request.chunks,
        );
        for (ord, chunk) in request.chunks.iter().enumerate() {
            self.chunks.insert(
                chunk.hash,
                (
                    request.seq,
                    u32::try_from(ord).expect("a chunk ordinal fits"),
                ),
            );
        }
        let head = gatelog::Head {
            epoch: 1,
            last: request.seq - 1,
            root: 0,
            deferred_base: 0,
        };
        self.clock += 1;
        let flushes = self.home().flushes.len();
        let home = self
            .home
            .take()
            .expect("the disk is home between statements");
        self.lite.home.put(home);
        let (answer, peers) = {
            let shard = &self.shard;
            let peers = &self.peers;
            let session = &self.session;
            let mut peer_futures: Vec<_> = peer_gates
                .iter()
                .map(|(at, gate)| {
                    Box::pin(shard.append(&peers[*at].session, peers[*at].head, gate))
                })
                .collect();
            let peer_now: Vec<Poll<_>> = peer_futures
                .iter_mut()
                .map(|future| poll_once(future.as_mut()))
                .collect();
            let mut mine_future = pin!(shard.append(session, head, &mine));
            let mine_now = poll_once(mine_future.as_mut());
            if mine_now.is_pending() || peer_now.iter().any(Poll::is_pending) {
                let _ = block_on(shard.flush());
            }
            let answer = match mine_now {
                Poll::Ready(answer) => answer,
                Poll::Pending => block_on(mine_future),
            };
            let peers: Vec<_> = peer_now
                .into_iter()
                .zip(peer_futures)
                .map(|(poll, future)| match poll {
                    Poll::Ready(answer) => answer,
                    Poll::Pending => block_on(future),
                })
                .collect();
            (answer, peers)
        };
        self.home = self.lite.home.take();
        let flushed = self.home().flushes.len() > flushes;
        self.deferred = self.shard.waiting() > 0;
        for ((at, gate), answer) in peer_gates.iter().zip(peers) {
            match answer {
                Ok(head) => {
                    self.peers[*at].head = head;
                    self.peers[*at].land(gate, self.seg);
                }
                _ => {
                    let tip = self
                        .lend(async |shard, peers: &[Peer], _| shard.tip(&peers[*at].session).await)
                        .expect("the shard lends");
                    if let Ok(Some(tip)) = tip {
                        if tip.head.last == gate.header.seq {
                            self.peers[*at].land(gate, self.seg);
                        }
                        self.peers[*at].head = tip.head;
                    }
                }
            }
        }
        if flushed {
            self.judge_flush();
            if self.rng.below(PEER_CHECK_ODDS) == 0 {
                self.peers_match();
            }
        }
        let appended = match answer {
            Ok(_) => Appended::Durable,
            Err(gatelog::GateError::Fenced { .. }) => Appended::Fenced,
            Err(gatelog::GateError::Uncertain) => {
                self.covered.push("shard_flush_lost");
                let mine = self.session.key().cast_signed();
                if self
                    .home()
                    .tables
                    .holds(mine, request.seq.cast_signed())
                {
                    self.covered.push("shard_flush_landed_unacked");
                    Appended::Durable
                } else {
                    Appended::Uncertain
                }
            }
            Err(gatelog::GateError::Backend(error)) => {
                panic!("the shard refused gate {}: {error:?}", request.seq)
            }
        };
        if appended == Appended::Durable && (request.root || self.main_root.is_none()) {
            self.main_root = Some(self.seg);
        }
        self.track_roll();
        if flushed {
            self.maintain();
        }
        if appended == Appended::Durable {
            meter.rows += 1 + request.chunks.len() as u64;
            meter.written += (request.gate.len()
                + request
                    .chunks
                    .iter()
                    .map(|chunk| chunk.body.len())
                    .sum::<usize>()) as u64;
        }
        appended
    }

    fn judge_flush(&mut self) {
        let limit = self.limit;
        let binary = self.binary;
        let Some(flush) = self.home().flushes.last() else {
            return;
        };
        let (rows, pieces, frames) = (flush.rows, flush.pieces, flush.frames);
        let loose = Self::loose_split(&flush.written, limit, binary);
        self.ops.meter.shard_rows += rows;
        self.ops.meter.agent_gates += frames;
        if frames > 1 {
            self.covered.push("shard_batched");
        }
        if pieces > 0 {
            self.covered.push("shard_spilled");
        }
        if rows > 1 {
            self.covered.push("shard_split");
        }
        self.checked.push(Invariant::D8);
        if limit == DO_ROW_BYTES && rows > 1 {
            self.wrong.push((
                Invariant::D8,
                format!(
                    "a flush of {frames} frames under the {limit}-byte row limit wrote {rows} rows"
                ),
            ));
        }
        if let Some(at) = loose {
            self.wrong.push((
                Invariant::D8,
                format!(
                    "a flush of {frames} frames closed row {at} of {rows} before a frame that fit it under the {limit}-byte row limit"
                ),
            ));
        }
    }

    fn loose_split(written: &[ShardRow], limit: u64, binary: bool) -> Option<usize> {
        let per_byte: u64 = if binary { 1 } else { 2 };
        written.windows(2).position(|pair| {
            let (row, next) = (&pair[0], &pair[1]);
            let Some((key, fields)) = next.dir.first() else {
                return false;
            };
            let off = row.body.len() as i64 + 1;
            let (len, clen) = (fields[5], fields[7]);
            let spilled = clen > 0 && fields[6] == 0;
            let coff = if clen == 0 || spilled { 0 } else { off + len };
            let bytes = len + if spilled { 0 } else { clen };
            let separator = if row.dir.is_empty() { "" } else { "," };
            let entry = format!(
                "{separator}\"{key}\":[{},{},{},{},{off},{len},{coff},{clen}]",
                fields[0], fields[1], fields[2], fields[3]
            );
            let dir = dir_text(&row.dir).len() - "{}".len();
            let tips = row.tips.as_deref().map_or(0, <[u8]>::len);
            let bound = per_byte * (row.body.len() + tips) as u64 + dir as u64 + ROW_FIXED_MAX as u64;
            bound + per_byte * bytes.cast_unsigned() + entry.len() as u64 <= limit
        })
    }

    fn snapshot(&mut self) -> Seen {
        let mut lives = Vec::with_capacity(self.peers.len() + 1);
        let mut first = 1;
        for at in 0..=self.peers.len() {
            let mut collect = Collect(Vec::new());
            let answer = self
                .lend(async |shard, peers: &[Peer], session| {
                    let session = if at == 0 {
                        session
                    } else {
                        &peers[at - 1].session
                    };
                    shard.live(session, &mut collect).await
                })
                .expect("the shard lends");
            if at == 0
                && let Ok(head) = &answer
            {
                first = head.first();
            }
            lives.push(
                answer
                    .map(|_| collect.0)
                    .map_err(|error| format!("{error:?}")),
            );
        }
        let wanted: Vec<gatelog::ChunkKey> = self
            .chunks
            .iter()
            .filter(|(_, (seq, _))| *seq >= first)
            .map(|(hash, (seq, ord))| gatelog::ChunkKey {
                seq: *seq,
                ord: *ord,
                hash: *hash,
            })
            .collect();
        let mut found = Bodies(Vec::with_capacity(wanted.len()));
        let answer = self
            .lend(async |shard, _, session| shard.chunks(session, &wanted, &mut found).await)
            .expect("the shard lends");
        let chunks = answer
            .map(|()| found.0)
            .map_err(|error| format!("{error:?}"));
        (lives, chunks)
    }

    fn same(&mut self, before: &Seen, what: &str) {
        let after = self.snapshot();
        self.checked.push(Invariant::D1);
        if after.0 != before.0 {
            let at = after
                .0
                .iter()
                .zip(&before.0)
                .position(|(now, then)| now != then)
                .unwrap_or_default();
            let describe = |seen: &Result<Vec<(u64, Vec<u8>)>, String>| match seen {
                Ok(gates) => format!("{} gates", gates.len()),
                Err(error) => error.clone(),
            };
            self.wrong.push((
                Invariant::D1,
                format!(
                    "session {at} resumed {} after {what}, {} before",
                    describe(&after.0[at]),
                    describe(&before.0[at])
                ),
            ));
        }
        if after.1 != before.1 {
            let describe = |seen: &Result<Vec<Vec<u8>>, String>| match seen {
                Ok(bodies) => format!("{} chunks", bodies.len()),
                Err(error) => error.clone(),
            };
            self.wrong.push((
                Invariant::D1,
                format!(
                    "live chunks read back as {} after {what}, {} before",
                    describe(&after.1),
                    describe(&before.1)
                ),
            ));
        }
    }

    fn maintain(&mut self) {
        if !self.segmented || self.rng.below(MAINTAIN_ODDS) != 0 {
            return;
        }
        self.settle();
        match self.closed {
            Some(seg) => self.spill_segment(seg),
            None => self.roll(),
        }
        self.expire_old();
        if let Some(table) = self.home().tables.stray() {
            self.wrong.push((
                Invariant::D8,
                format!("table mws_shard_{table} outlives every live segment"),
            ));
        }
        self.checked.push(Invariant::D8);
    }

    fn roll(&mut self) {
        let clock = self.clock;
        let asked = self
            .lend(async |shard, _, _| shard.roll(clock).await)
            .expect("the shard lends");
        if let Err(error) = asked {
            self.wrong.push((
                Invariant::D1,
                format!("the shard refused to roll segment {}: {error:?}", self.seg),
            ));
            return;
        }
        if self.rng.below(2) == 0 {
            let _ = self.lend(async |shard, _, _| shard.flush().await);
        }
        self.track_roll();
    }

    fn track_roll(&mut self) {
        let newest = self.home().tables.segments.get_max().map(|(seg, _)| *seg);
        if let Some(seg) = newest
            && seg > self.seg
        {
            self.covered.push("shard_rolled");
            self.rolls += 1;
            self.closed = Some(self.seg);
            self.seg = seg;
        }
    }

    fn spill_segment(&mut self, seg: u64) {
        let before = self.snapshot();
        let faulted = self.rng.below(SPILL_FAULT_ODDS) == 0;
        if faulted {
            match self.rng.below(4) {
                0 => self.home().fault = Some(("mws_shard_spill", Side::Before)),
                1 => self.home().fault = Some(("mws_shard_spill", Side::After)),
                _ => {
                    let at = self.rng.below(PUT_FAULT_AT);
                    self.packs.objects.update(|objects| objects.fail_put = Some(at));
                }
            }
        }
        let pack_bytes = self.pack_bytes;
        let spilled = self
            .lend(async |shard, _, _| shard.spill(seg, pack_bytes).await)
            .expect("the shard lends");
        self.packs.objects.update(|objects| objects.fail_put = None);
        self.home().fault = None;
        match spilled {
            Ok(spilled) => {
                self.covered.push("shard_spill");
                if spilled.packs > 1 {
                    self.covered.push("shard_spill_packs");
                }
                let written = self.home().spills.last().copied();
                self.checked.push(Invariant::D8);
                if written != Some((spilled.packs, spilled.packs + 1)) {
                    self.wrong.push((
                        Invariant::D8,
                        format!(
                            "spilling segment {seg} into {} packs wrote {written:?} (pack rows, rows billed)",
                            spilled.packs
                        ),
                    ));
                }
            }
            Err(_) => {
                self.covered.push("shard_spill_failed");
                self.reopen();
            }
        }
        let state = self.home().tables.segments.get(&seg).map(|(_, _, state)| *state);
        if state == Some(1) {
            self.spilled += 1;
            self.closed = None;
            self.packed.push(seg);
        } else if faulted {
            self.covered.push("shard_spill_retried");
        }
        let rewritten = self
            .packs
            .objects
            .update(|objects| std::mem::take(&mut objects.rewritten));
        if !rewritten.is_empty() {
            self.wrong.push((
                Invariant::D1,
                format!("a rerun of a spill rewrote packs {rewritten:?} with other bytes"),
            ));
        }
        self.same(&before, &format!("spilling segment {seg}"));
        if self.rng.below(REOPEN_ODDS) == 0 {
            self.reopen();
            self.same(&before, &format!("a cold load after spilling segment {seg}"));
        }
        if self.packs.objects.read(|objects| objects.slices) > 0 {
            self.covered.push("shard_packed_read");
        }
    }

    fn expire_old(&mut self) {
        let floor = self
            .peers
            .iter()
            .filter_map(|peer| peer.root)
            .chain(self.main_root)
            .min()
            .unwrap_or(self.seg);
        let candidate = self
            .closed
            .into_iter()
            .chain(self.packed.iter().copied())
            .filter(|seg| *seg < floor)
            .min();
        let Some(seg) = candidate else {
            return;
        };
        if self.rng.below(EXPIRE_ODDS) != 0 {
            return;
        }
        let before = self.snapshot();
        let named: Vec<String> = self
            .home()
            .tables
            .packs
            .values()
            .filter(|pack| pack.seg == seg)
            .map(|pack| pack.name.clone())
            .collect();
        let faulted = self.rng.below(EXPIRE_FAULT_ODDS) == 0;
        if faulted {
            self.packs.objects.update(|objects| objects.fail_delete = true);
        }
        let mut expired = self
            .lend(async |shard, _, _| shard.expire(seg).await)
            .expect("the shard lends");
        self.packs.objects.update(|objects| objects.fail_delete = false);
        if expired.is_err() {
            self.covered.push("shard_expire_retried");
            self.reopen();
            expired = self
                .lend(async |shard, _, _| shard.expire(seg).await)
                .expect("the shard lends");
        }
        self.checked.push(Invariant::D8);
        match expired {
            Ok(_) => {
                self.covered.push("shard_expired");
                self.expired += 1;
                if self.closed == Some(seg) {
                    self.closed = None;
                }
                self.packed.retain(|packed| *packed != seg);
                let left = self.packs.objects.read(|objects| {
                    named
                        .iter()
                        .filter(|name| objects.packs.contains_key(name.as_str()))
                        .count()
                });
                let rows = self
                    .home()
                    .tables
                    .packs
                    .values()
                    .filter(|pack| pack.seg == seg)
                    .count();
                if left > 0 || rows > 0 {
                    self.wrong.push((
                        Invariant::D8,
                        format!("expiring segment {seg} left {left} packs and {rows} pack rows"),
                    ));
                }
            }
            Err(error) => self.wrong.push((
                Invariant::D8,
                format!("expiring segment {seg} failed twice: {error:?}"),
            )),
        }
        self.same(&before, &format!("expiring segment {seg}"));
    }

    fn peers_match(&mut self) {
        for at in 0..self.peers.len() {
            let mut collect = Collect(Vec::new());
            let answer = self
                .lend(async |shard, peers: &[Peer], _| {
                    shard.live(&peers[at].session, &mut collect).await
                })
                .expect("the shard lends");
            self.checked.push(Invariant::D1);
            let got: Vec<Vec<u8>> = collect.0.into_iter().map(|(_, bytes)| bytes).collect();
            match answer {
                Ok(_) if got == self.peers[at].landed => self.covered.push("shard_peers_matched"),
                other => self.wrong.push((
                    Invariant::D1,
                    format!(
                        "peer {at} resumed {} gates ({other:?}) after landing {}",
                        got.len(),
                        self.peers[at].landed.len()
                    ),
                )),
            }
        }
    }
}

fn encoded(seq: u64, root: bool, bytes: Vec<u8>, chunks: &[Chunk]) -> gatelog::Encoded {
    gatelog::Encoded {
        header: gatelog::Header {
            kind: if root {
                gatelog::Kind::Compaction
            } else {
                gatelog::Kind::Reply
            },
            epoch: 1,
            seq,
            turn: 0,
        },
        plain: bytes.len(),
        bytes,
        plain_bytes: None,
        opened: Vec::new(),
        chunks: chunks
            .iter()
            .map(|chunk| gatelog::ChunkRow {
                hash: chunk.hash,
                body: chunk.body.clone(),
            })
            .collect(),
    }
}

impl Store for RealShard {
    fn claim(&mut self) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.settle();
        let head = self
            .lend(async |shard, _, session| shard.claim(session).await)?
            .expect("the sim SQLite claims");
        self.instance += 1;
        let head = Head {
            epoch: self.instance,
            last: head.last,
            root: head.root,
        };
        self.ops.claimed(head);
        Ok(head)
    }

    fn append(
        &mut self,
        epoch: u64,
        seq: u64,
        root: bool,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed> {
        let request = Request {
            epoch,
            seq,
            root,
            base: None,
            gate: gate.to_vec(),
            chunks: chunks.to_vec(),
        };
        if self.rng.below(FAULT_ODDS) == 0 {
            let at = self.ops.meter.ops + 1;
            match INJECTED[self.rng.pick(INJECTED.len())] {
                Injected::Ops(fault) => self.ops.fault(at, fault),
                Injected::Flush(Side::Before) => {
                    self.home().fault = Some(("mws_shard_flush", Side::Before));
                }
                Injected::Flush(Side::After) => {
                    self.home().fault = Some(("mws_shard_flush", Side::After));
                    self.ops.fault(at, Fault::Uncertain(Side::After));
                }
            }
        }
        let mut ops = std::mem::replace(&mut self.ops, Ops::new());
        let instance = self.instance;
        let appended = ops.append(request, &mut |request, meter| {
            self.settle();
            if request.epoch != instance {
                return Appended::Fenced;
            }
            self.land(request, meter)
        });
        let landed = std::mem::replace(&mut self.ops, ops);
        self.ops.meter.shard_rows += landed.meter.shard_rows;
        self.ops.meter.agent_gates += landed.meter.agent_gates;
        appended
    }

    fn head(&mut self) -> Result<Option<Head>, Crashed> {
        self.ops.step()?;
        self.settle();
        self.ops.resolve();
        let tip = self
            .lend(async |shard, _, session| shard.tip(session).await)?
            .expect("the sim SQLite reads its tip");
        Ok(tip.map(|tip| Head {
            epoch: self.instance,
            last: tip.head.last,
            root: tip.head.root,
        }))
    }

    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.settle();
        let mut collect = Collect(Vec::new());
        let answer =
            self.lend(async |shard, _, session| shard.live(session, &mut collect).await)?;
        let head = match answer {
            Ok(head) => head,
            Err(error) => {
                self.wrong.push((
                    Invariant::D1,
                    format!("the shard could not resume the session: {error:?}"),
                ));
                collect.0.clear();
                self.lend(async |shard, _, session| shard.tip(session).await)?
                    .ok()
                    .flatten()
                    .map(|tip| tip.head)
                    .unwrap_or_default()
            }
        };
        let mut read = 0;
        for (seq, bytes) in &collect.0 {
            read += bytes.len() as u64;
            sink(*seq, bytes);
        }
        self.ops.meter.read += read;
        Ok(Head {
            epoch: self.instance,
            last: head.last,
            root: head.root,
        })
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed> {
        self.ops.step()?;
        self.settle();
        let Some(&(seq, ord)) = self.chunks.get(hash) else {
            return Ok(None);
        };
        let keys = [gatelog::ChunkKey {
            seq,
            ord,
            hash: *hash,
        }];
        let mut found = Found(None);
        let answer =
            self.lend(async |shard, _, session| shard.chunks(session, &keys, &mut found).await)?;
        Ok(answer.ok().and(found.0))
    }

    fn crash(&mut self) {
        let shard = std::mem::take(&mut self.touched) || self.rng.below(SHARD_CRASH_ODDS) == 0;
        if shard {
            self.deferred = false;
            let _ = self.home().disk.lose();
            self.reopen();
        } else {
            self.covered.push("shard_outlived_agent");
        }
        self.ops.arm(None);
    }

    fn arm(&mut self, at: Option<u64>) {
        self.ops.arm(at);
    }

    fn fault(&mut self, at: u64, fault: Fault) {
        self.ops.fault(at, fault);
    }

    fn audit(&mut self) -> Audit {
        let mut audit = self.ops.take();
        audit.covered.append(&mut self.covered);
        audit.checked.append(&mut self.checked);
        audit.wrong.append(&mut self.wrong);
        audit
    }

    fn meter(&self) -> StoreMeter {
        let home = self
            .home
            .as_ref()
            .expect("the disk is home between statements");
        StoreMeter {
            disk: home.disk.bytes(),
            wal: home.disk.written,
            ..self.ops.meter
        }
    }

    fn fork(&self) -> Box<dyn Store> {
        let home = self
            .home
            .as_ref()
            .expect("the disk is home between statements");
        let mut fork = Self::open(self.seed, home.disk.clone(), home.tables.clone());
        fork.ops = self.ops.fork();
        fork.instance = self.instance;
        fork.chunks = self.chunks.clone();
        fork.covered.clear();
        fork.packs
            .objects
            .set(Objects::clone(&self.packs.objects.get()));
        fork.seg = self.seg;
        fork.closed = self.closed;
        fork.packed = self.packed.clone();
        fork.main_root = self.main_root;
        fork.clock = self.clock;
        for (mine, theirs) in fork.peers.iter_mut().zip(&self.peers) {
            mine.landed = theirs.landed.clone();
            mine.root = theirs.root;
        }
        Box::new(fork)
    }

    fn disk(&mut self) -> &mut Disk {
        self.touched = true;
        &mut self.home().disk
    }
}

struct Collect(Vec<(u64, Vec<u8>)>);

impl gatelog::LiveSink for Collect {
    fn head(&mut self, _head: gatelog::Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.0.push((seq, record.to_vec()));
        Ok(())
    }
}

struct Bodies(Vec<Vec<u8>>);

impl gatelog::ChunkSink for Bodies {
    fn chunk(&mut self, _key: gatelog::ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push(body.to_vec());
        Ok(())
    }
}

struct Found(Option<Vec<u8>>);

impl gatelog::ChunkSink for Found {
    fn chunk(&mut self, _key: gatelog::ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0 = Some(body.to_vec());
        Ok(())
    }
}

pub fn drive(run: &mut Run, workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Shard(*mutation)))
        .map_or(gatelog::sim::Mutation::None, Mutation::crate_mutation);
    let mut store = RealShard::open(
        run.seed,
        Disk::new(run.seed, run.args.mutation),
        Tables::default(),
    );
    real_core::drive_on(run, workload, &mut store, mutation);
    store.settle();
    store.peers_match();
    let audit = store.audit();
    for invariant in audit.checked {
        run.checked(invariant);
    }
    for (invariant, message) in audit.wrong {
        run.fail(invariant, message);
    }
    for point in audit.covered {
        run.cover(point);
    }
    if store.home().tips_loaded > 0 {
        run.cover("shard_tips_loaded");
    }
    if store.home().index_reads > 0 {
        run.cover("shard_index_read");
    }
    let home = store.home();
    let flushes = home.flushes.len() as u64;
    let rows: u64 = home.flushes.iter().map(|flush| flush.rows).sum();
    let frames: u64 = home.flushes.iter().map(|flush| flush.frames).sum();
    let returned = home.returned;
    run.count("shard_flushes", flushes);
    run.count("shard_flush_rows", rows);
    run.count("shard_flush_frames", frames);
    run.count("shard_rows_returned", returned);
    run.count("shard_binary", u64::from(store.binary));
    run.count("shard_rolls", store.rolls);
    run.count("shard_spills", store.spilled);
    run.count("shard_expires", store.expired);
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GoldenRow {
    table: u8,
    id: u64,
    body: String,
    dir: String,
    tips: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GoldenSpill {
    table: u8,
    row: u64,
    session: i64,
    body: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GoldenPack {
    first: u64,
    last: u64,
    seg: u64,
    name: String,
    at: u64,
    length: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct GoldenImage {
    formats: BTreeMap<String, u64>,
    sessions: Vec<(i64, String)>,
    templates: Vec<(String, String)>,
    segments: Vec<(u64, u64, u64, u64)>,
    tables: Vec<u8>,
    rows: Vec<GoldenRow>,
    spills: Vec<GoldenSpill>,
    packs: Vec<GoldenPack>,
    objects: Vec<(String, String)>,
}

fn golden_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn golden_unhex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err(format!("{text} has an odd number of hex digits"));
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).map_err(|error| error.to_string()))
        .collect()
}

pub(crate) struct GoldenShard {
    lite: Arc<SimLite>,
    objects: Arc<SimPacks>,
}

impl GoldenShard {
    fn over(tables: Tables, packs: OrdMap<String, Arc<[u8]>>) -> Self {
        let lite = Arc::new(SimLite::default());
        lite.home.put(Home {
            tables,
            disk: Disk::new(0, super::WriteSetMutation::None),
            fault: None,
            spills: Vec::new(),
            tips_loaded: 0,
            index_reads: 0,
            binary: false,
            flushes: Vec::new(),
            returned: 0,
        });
        let objects = Arc::new(SimPacks {
            objects: Atom::new(Objects {
                packs,
                ..Objects::default()
            }),
        });
        Self { lite, objects }
    }

    pub(crate) fn new() -> Self {
        Self::over(Tables::default(), OrdMap::new())
    }

    pub(crate) fn host(&self) -> Arc<dyn Sql> {
        Arc::new(TextLite {
            lite: Arc::clone(&self.lite),
            limit: DO_ROW_BYTES,
        })
    }

    pub(crate) fn packs(&self) -> Arc<dyn gatelog::PackStore> {
        Arc::clone(&self.objects) as Arc<dyn gatelog::PackStore>
    }

    pub(crate) fn image(&self) -> Result<String, String> {
        let home = self
            .lite
            .home
            .take()
            .ok_or("the golden shard's disk is lent out")?;
        let tables = home.tables.clone();
        self.lite.home.put(home);
        let mut image = GoldenImage {
            formats: tables
                .formats
                .iter()
                .map(|(component, version)| (component.clone(), *version))
                .collect(),
            sessions: tables
                .sessions
                .iter()
                .map(|(key, id)| (*key, id.clone()))
                .collect(),
            templates: tables
                .templates
                .iter()
                .map(|(digest, body)| (golden_hex(digest), golden_hex(body)))
                .collect(),
            segments: tables
                .segments
                .iter()
                .map(|(seg, (first, opened, state))| (*seg, *first, *opened, *state))
                .collect(),
            tables: tables.shards.keys().copied().collect(),
            rows: Vec::new(),
            spills: Vec::new(),
            packs: tables
                .packs
                .iter()
                .map(|(first, pack)| GoldenPack {
                    first: *first,
                    last: pack.last,
                    seg: pack.seg,
                    name: pack.name.clone(),
                    at: pack.at,
                    length: pack.length,
                })
                .collect(),
            objects: self.objects.objects.read(|objects| {
                objects
                    .packs
                    .iter()
                    .map(|(name, body)| (name.clone(), golden_hex(body)))
                    .collect()
            }),
        };
        for (table, shard) in &tables.shards {
            for (id, row) in &shard.rows {
                image.rows.push(GoldenRow {
                    table: *table,
                    id: *id,
                    body: golden_hex(&row.body),
                    dir: dir_text(&row.dir),
                    tips: row.tips.as_deref().map(golden_hex),
                });
            }
            for ((row, session), body) in &shard.spills {
                image.spills.push(GoldenSpill {
                    table: *table,
                    row: *row,
                    session: *session,
                    body: golden_hex(body),
                });
            }
        }
        let mut text = serde_json::to_string_pretty(&image).map_err(|error| error.to_string())?;
        text.push('\n');
        Ok(text)
    }

    pub(crate) fn thawed(text: &[u8]) -> Result<Self, String> {
        let image: GoldenImage = serde_json::from_slice(text).map_err(|error| error.to_string())?;
        let mut tables = Tables::default();
        for (component, version) in image.formats {
            tables.formats.insert(component, version);
        }
        for (key, id) in image.sessions {
            tables.sessions.insert(key, id);
        }
        for (digest, body) in image.templates {
            tables
                .templates
                .insert(golden_unhex(&digest)?, Arc::from(golden_unhex(&body)?));
        }
        for (seg, first, opened, state) in image.segments {
            tables.segments.insert(seg, (first, opened, state));
        }
        for table in image.tables {
            tables.shards.insert(table, Shard::default());
        }
        for row in image.rows {
            let tips = row.tips.as_deref().map(golden_unhex).transpose()?;
            let shard = tables
                .shards
                .get_mut(&row.table)
                .ok_or_else(|| format!("row {} names no table {}", row.id, row.table))?;
            shard.rows.insert(
                row.id,
                ShardRow {
                    body: Arc::from(golden_unhex(&row.body)?),
                    dir: Arc::from(parse_dir(&row.dir)),
                    tips: tips.map(Arc::from),
                },
            );
        }
        for spill in image.spills {
            let shard = tables
                .shards
                .get_mut(&spill.table)
                .ok_or_else(|| format!("a spill names no table {}", spill.table))?;
            shard.spills.insert(
                (spill.row, spill.session),
                Arc::from(golden_unhex(&spill.body)?),
            );
        }
        for pack in image.packs {
            tables.packs.insert(
                pack.first,
                PackRow {
                    last: pack.last,
                    seg: pack.seg,
                    name: pack.name,
                    at: pack.at,
                    length: pack.length,
                },
            );
        }
        let mut packs = OrdMap::new();
        for (name, body) in image.objects {
            packs.insert(name, Arc::from(golden_unhex(&body)?));
        }
        Ok(Self::over(tables, packs))
    }
}
