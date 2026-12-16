use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement,
    StoreError, StoreFuture,
};
use nanocode_gatelog::{
    Accepted, AtRisk, Block, Call, ChunkKey, ChunkSink, Codec, Dictionary, Effect, Encoded, Entry,
    GateError, GateStore, Hash, Head, InputClass, Kind, Level, LiveSink, Outcome, Session,
    SqlGates, Status, ThinkingRetention, Tip, ValueKind, hash,
};
use nanocode_gates::{GateSession, Policy, Window};
use nanocode_sync::{Atom, block_on};

use crate::rng::Rng;

const SNAPSHOT_PREFIX: &[u8] = b"\0nanocode-snapshot\0";

fn snap_key(session: &Session) -> Vec<u8> {
    [SNAPSHOT_PREFIX, session.id().as_bytes()].concat()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapDefect {
    None,
    PartialTipSkipsGate,
    StaleRootSnapshotTrusted,
    StaleSnapshotFence,
    SnapshotSkipped,
    LoadFromStart,
}

#[derive(Clone, Default)]
struct Tables {
    formats: BTreeMap<String, i64>,
    owners: BTreeMap<i64, (i64, String)>,
    log: BTreeMap<(i64, i64), (Vec<u8>, Option<Vec<Vec<u8>>>)>,
    bases: BTreeSet<(i64, i64)>,
    chunks: BTreeMap<(i64, i64, i64), (Vec<u8>, Vec<u8>)>,
    templates: BTreeMap<Vec<u8>, Vec<u8>>,
    stale_owner_snapshot: Option<(i64, i64)>,
}

impl Tables {
    fn last(&self, session: i64) -> i64 {
        self.log
            .range((session, i64::MIN)..=(session, i64::MAX))
            .next_back()
            .map_or(0, |((_, seq), _)| *seq)
    }

    fn root(&self, session: i64) -> i64 {
        self.bases
            .range((session, i64::MIN)..=(session, i64::MAX))
            .next_back()
            .map_or(0, |(_, seq)| *seq)
    }
}

#[derive(Default)]
struct Meter {
    gates_read: AtomicU64,
    gate_bytes_read: AtomicU64,
    chunks_read: AtomicU64,
    templates_read: AtomicU64,
    snapshot_writes: AtomicU64,
    snapshot_reads: AtomicU64,
}

impl Meter {
    fn reset(&self) {
        self.gates_read.store(0, Ordering::SeqCst);
        self.gate_bytes_read.store(0, Ordering::SeqCst);
        self.chunks_read.store(0, Ordering::SeqCst);
        self.templates_read.store(0, Ordering::SeqCst);
        self.snapshot_writes.store(0, Ordering::SeqCst);
        self.snapshot_reads.store(0, Ordering::SeqCst);
    }
}

struct SimLogPg {
    tables: Atom<Tables>,
    meter: Meter,
    binary: bool,
    defect: SnapDefect,
    skip_snapshots: AtomicBool,
}

enum Cell {
    Int(i64),
    Int4(i32),
    Bytes(Vec<u8>),
    Null,
}

impl Cell {
    fn encode(&self, binary: bool) -> Option<Vec<u8>> {
        match (self, binary) {
            (Self::Null, _) => None,
            (Self::Int(v), true) => Some(v.to_be_bytes().to_vec()),
            (Self::Int(v), false) => Some(v.to_string().into_bytes()),
            (Self::Int4(v), true) => Some(v.to_be_bytes().to_vec()),
            (Self::Int4(v), false) => Some(v.to_string().into_bytes()),
            (Self::Bytes(b), true) => Some(b.clone()),
            (Self::Bytes(b), false) => {
                let mut out = String::with_capacity(2 + b.len() * 2);
                out.push_str(r"\x");
                for byte in b {
                    out.push_str(&format!("{byte:02x}"));
                }
                Some(out.into_bytes())
            }
        }
    }
}

fn p_int(params: &[SqlParam<'_>], at: usize) -> Result<i64, StoreError> {
    match params.get(at) {
        Some(SqlParam::Int(v)) => Ok(*v),
        other => Err(StoreError::Backend(format!(
            "expected int param at {at}, got {other:?}"
        ))),
    }
}

fn p_text<'a>(params: &'a [SqlParam<'a>], at: usize) -> Result<&'a str, StoreError> {
    match params.get(at) {
        Some(SqlParam::Text(v)) => Ok(*v),
        other => Err(StoreError::Backend(format!(
            "expected text param at {at}, got {other:?}"
        ))),
    }
}

fn p_bytes(params: &[SqlParam<'_>], at: usize) -> Result<Vec<u8>, StoreError> {
    match params.get(at) {
        Some(SqlParam::Bytes(v)) => Ok(v.to_vec()),
        other => Err(StoreError::Backend(format!(
            "expected bytes param at {at}, got {other:?}"
        ))),
    }
}

fn p_array(params: &[SqlParam<'_>], at: usize) -> Result<Vec<Vec<u8>>, StoreError> {
    match params.get(at) {
        Some(SqlParam::BytesArray(v)) => Ok(v.iter().map(|b| b.to_vec()).collect()),
        other => Err(StoreError::Backend(format!(
            "expected bytes array at {at}, got {other:?}"
        ))),
    }
}

fn parse_list(text: &str) -> Result<Vec<i64>, StoreError> {
    text.split(',')
        .map(|s| {
            s.parse::<i64>()
                .map_err(|e| StoreError::Backend(e.to_string()))
        })
        .collect()
}

impl SimLogPg {
    fn new(binary: bool, defect: SnapDefect) -> Self {
        Self {
            tables: Atom::new(Tables::default()),
            meter: Meter::default(),
            binary,
            defect,
            skip_snapshots: AtomicBool::new(false),
        }
    }

    fn put_snapshot_rows(&self, sql: &str, params: &[SqlParam<'_>]) -> Result<(), StoreError> {
        self.tables.modify(|tables| {
            if sql.starts_with("INSERT INTO mws_log_template") {
                for (digest, body) in p_array(params, 0)?.into_iter().zip(p_array(params, 1)?) {
                    tables.templates.insert(digest, body);
                }
            } else if sql.starts_with("DELETE FROM mws_log_template WHERE digest = ANY") {
                for digest in p_array(params, 0)? {
                    tables.templates.remove(&digest);
                }
            } else if sql.starts_with("DELETE FROM mws_log_template WHERE digest >= $1") {
                let start = p_bytes(params, 0)?;
                let end = p_bytes(params, 1)?;
                let kept = if params.len() == 4 {
                    let at = usize::try_from(p_int(params, 2)? - 1).unwrap_or(usize::MAX);
                    Some((at, p_bytes(params, 3)?))
                } else {
                    None
                };
                let held: Vec<Vec<u8>> = tables
                    .templates
                    .range(start..end)
                    .map(|(digest, _)| digest)
                    .filter(|digest| {
                        kept.as_ref().is_none_or(|(at, generation)| {
                            digest.get(*at..at.saturating_add(4)) != Some(generation.as_slice())
                        })
                    })
                    .cloned()
                    .collect();
                for digest in held {
                    tables.templates.remove(&digest);
                }
            } else {
                return Err(StoreError::Backend(format!(
                    "sim log pg does not support {sql}"
                )));
            }
            Ok(())
        })
    }

    fn answer(
        &self,
        operation: &str,
        statement: usize,
        total: usize,
        sql: &str,
        params: &[SqlParam<'_>],
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        let (operation, statement) = match (operation, total, statement) {
            ("mws_log_snapshot_tip" | "mws_log_snapshot_head_tip", 3, 0) => {
                ("mws_log_read_format", 0)
            }
            ("mws_log_snapshot_tip", 3, 1) | ("mws_log_snapshot_tip", 2, 0) => {
                ("mws_log_snapshot_rows", 0)
            }
            ("mws_log_snapshot_head_tip", 3, 1) | ("mws_log_snapshot_head_tip", 2, 0) => {
                ("mws_log_snapshot_head", 0)
            }
            ("mws_log_snapshot_tip" | "mws_log_snapshot_head_tip", 3, 2)
            | ("mws_log_snapshot_tip" | "mws_log_snapshot_head_tip", 2, 1) => ("mws_log_tip", 0),
            _ => (operation, statement),
        };
        self.tables.modify(|tables| match (operation, statement) {
            ("mws_log_read_format", 0) => {
                let family = p_text(params, 0)?;
                Ok(tables
                    .formats
                    .get(family)
                    .map(|version| vec![Cell::Int(*version)])
                    .into_iter()
                    .collect())
            }
            ("mws_log_claim" | "mws_log_open", 0) => {
                let session = p_int(params, 0)?;
                let id = p_text(params, 1)?;
                let format = p_int(params, 2)?;
                if tables.formats.get(nanocode_gatelog::formats::LOG_FAMILY) != Some(&format) {
                    return Err(StoreError::Backend(format!(
                        "mws_log_claim: the gatelog_log format is not {format}"
                    )));
                }
                let epoch = match tables.owners.get(&session) {
                    None => 1,
                    Some((epoch, owner)) if owner == id => epoch + 1,
                    Some(_) => return Ok(Vec::new()),
                };
                tables.owners.insert(session, (epoch, id.to_owned()));
                Ok(vec![vec![
                    Cell::Int(epoch),
                    Cell::Int(tables.last(session)),
                    Cell::Int(tables.root(session)),
                ]])
            }
            ("mws_log_tip", 0) => {
                let session = p_int(params, 0)?;
                let Some((epoch, _)) = tables.owners.get(&session) else {
                    return Ok(Vec::new());
                };
                let last = tables.last(session);
                let tail = tables.log.get(&(session, last)).map(|(body, _)| {
                    body[body.len().saturating_sub(nanocode_gatelog::CHECK_BYTES)..].to_vec()
                });
                Ok(vec![vec![
                    Cell::Int(*epoch),
                    Cell::Int(last),
                    Cell::Int(tables.root(session)),
                    tail.map_or(Cell::Null, Cell::Bytes),
                ]])
            }
            ("mws_log_open_live", 0) => {
                let session = p_int(params, 0)?;
                let snap_key = p_bytes(params, 1)?;
                let checked_query = params.len() == 4;
                let mut out: Vec<Vec<Cell>> = Vec::new();
                if checked_query {
                    let family = p_text(params, 2)?;
                    let expected_ver = p_int(params, 3)?;
                    let Some(&ver) = tables.formats.get(family) else {
                        return Err(StoreError::Backend(
                            "relation nanocode_formats does not exist".to_owned(),
                        ));
                    };
                    out.push(vec![
                        Cell::Int(ver), Cell::Null, Cell::Null, Cell::Null,
                        Cell::Null, Cell::Null, Cell::Int(-2), Cell::Null,
                    ]);
                    if ver != expected_ver {
                        return Ok(out);
                    }
                }
                let snap = tables.templates.get(&snap_key).cloned();
                if let Some(ref body) = snap {
                    out.push(vec![
                        Cell::Null, Cell::Null, Cell::Null, Cell::Null,
                        Cell::Bytes(body.clone()), Cell::Null, Cell::Int(-1), Cell::Null,
                    ]);
                }
                if let Some((epoch, _)) = tables.owners.get(&session) {
                    let last = tables.last(session);
                    let root = tables.root(session);
                    out.push(vec![
                        Cell::Int(*epoch), Cell::Int(last), Cell::Int(root),
                        Cell::Null, Cell::Null, Cell::Null, Cell::Int(0), Cell::Null,
                    ]);
                    if last > 0 {
                        if snap.is_some() {
                            if let Some((body, _)) = tables.log.get(&(session, last)) {
                                out.push(vec![
                                    Cell::Null, Cell::Null, Cell::Null, Cell::Int(last),
                                    Cell::Bytes(body.clone()), Cell::Null, Cell::Null, Cell::Null,
                                ]);
                            }
                        } else {
                            let floor = root.max(1);
                            let mut seen_tpl = std::collections::BTreeSet::new();
                            let mut gates_out = Vec::new();
                            for (&(s_id, seq), (body, tpls)) in tables.log.range((session, floor)..=(session, last)) {
                                if s_id != session { continue; }
                                if let Some(tpls) = tpls {
                                    for d in tpls {
                                        seen_tpl.insert(d.clone());
                                    }
                                }
                                gates_out.push((seq, body.clone()));
                            }
                            for d in seen_tpl {
                                if let Some(body) = tables.templates.get(&d) {
                                    out.push(vec![
                                        Cell::Null, Cell::Null, Cell::Null, Cell::Null,
                                        Cell::Bytes(body.clone()), Cell::Bytes(d), Cell::Int(1), Cell::Null,
                                    ]);
                                }
                            }
                            for (seq, body) in gates_out {
                                out.push(vec![
                                    Cell::Null, Cell::Null, Cell::Null, Cell::Int(seq),
                                    Cell::Bytes(body), Cell::Null, Cell::Null, Cell::Null,
                                ]);
                            }
                        }
                    }
                }
                Ok(out)
            }
            ("mws_log_claim_gate", 0) => {
                let session = p_int(params, 0)?;
                let id = p_text(params, 1)?;
                let (fresh, single_col, seq, deferred, body, hashes, bodies, named, digests, texts, exp_epoch, exp_last, exp_root) =
                    match params.len() {
                        3 => (true, true, 1, 0, p_bytes(params, 2)?, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0, 0, 0),
                        6 => (true, true, 1, 0, p_bytes(params, 2)?, Vec::new(), Vec::new(), p_array(params, 3)?, p_array(params, 4)?, p_array(params, 5)?, 0, 0, 0),
                        7 => (false, true, p_int(params, 2)?, 0, p_bytes(params, 3)?, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), p_int(params, 4)?, p_int(params, 5)?, p_int(params, 6)?),
                        11 => (true, false, p_int(params, 2)?, p_int(params, 3)?, p_bytes(params, 4)?, p_array(params, 5)?, p_array(params, 6)?, p_array(params, 7)?, p_array(params, 8)?, p_array(params, 9)?, 0, 0, 0),
                        14 => (false, false, p_int(params, 2)?, p_int(params, 3)?, p_bytes(params, 4)?, p_array(params, 5)?, p_array(params, 6)?, p_array(params, 7)?, p_array(params, 8)?, p_array(params, 9)?, p_int(params, 11)?, p_int(params, 12)?, p_int(params, 13)?),
                        n => return Err(StoreError::Backend(format!("unexpected mws_log_claim_gate params {n}"))),
                    };
                let ok_owner = if fresh {
                    if tables.owners.contains_key(&session) || seq != 1 {
                        false
                    } else {
                        tables.owners.insert(session, (1, id.to_owned()));
                        true
                    }
                } else {
                    match tables.owners.get(&session).cloned() {
                        Some((ep, owner))
                            if owner == id
                                && ep == exp_epoch
                                && tables.last(session) == exp_last
                                && tables.root(session) == exp_root =>
                        {
                            tables.owners.insert(session, (ep + 1, owner));
                            true
                        }
                        _ => false,
                    }
                };
                let landed = ok_owner
                    && !tables.log.contains_key(&(session, seq))
                    && (seq == 1 || tables.log.contains_key(&(session, seq - 1)));
                if !landed {
                    return Ok(vec![if single_col {
                        vec![Cell::Int(0)]
                    } else {
                        vec![Cell::Int(0), Cell::Int(0), Cell::Int(0)]
                    }]);
                }
                tables
                    .log
                    .insert((session, seq), (body, (!named.is_empty()).then_some(named)));
                let bases = i64::from(deferred > 0 && tables.bases.insert((session, deferred)));
                if bases == 1 && sql.contains("DELETE FROM mws_log") {
                    tables.log.retain(|&(s, q), _| s != session || q >= deferred);
                    tables
                        .chunks
                        .retain(|&(s, q, _), _| s != session || q >= deferred);
                    tables
                        .bases
                        .retain(|&(s, q)| s != session || q >= deferred);
                }
                let chunks = hashes.len() as i64;
                for (ord, (hash, chunk)) in hashes.into_iter().zip(bodies).enumerate() {
                    tables.chunks.insert((session, seq, ord as i64), (hash, chunk));
                }
                for (digest, text) in digests.into_iter().zip(texts) {
                    tables.templates.entry(digest).or_insert(text);
                }
                Ok(vec![if single_col {
                    vec![Cell::Int(1)]
                } else {
                    vec![Cell::Int(1), Cell::Int(bases), Cell::Int(chunks)]
                }])
            }
            ("mws_log_gate", 0) => {
                let session = p_int(params, 0)?;
                let epoch = p_int(params, 1)?;
                let seq = p_int(params, 2)?;
                let simple = params.len() == 4;
                let (deferred, body, hashes, bodies, named, digests, texts) = if simple {
                    (
                        0,
                        p_bytes(params, 3)?,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )
                } else {
                    (
                        p_int(params, 3)?,
                        p_bytes(params, 4)?,
                        p_array(params, 5)?,
                        p_array(params, 6)?,
                        p_array(params, 7)?,
                        p_array(params, 8)?,
                        p_array(params, 9)?,
                    )
                };
                let held = if self.defect == SnapDefect::StaleSnapshotFence
                    && tables.stale_owner_snapshot == Some((session, epoch))
                {
                    true
                } else {
                    tables
                        .owners
                        .get(&session)
                        .is_some_and(|(owner, _)| *owner == epoch)
                };
                let landed = held
                    && !tables.log.contains_key(&(session, seq))
                    && (seq == 1 || tables.log.contains_key(&(session, seq - 1)));
                if !landed {
                    return Ok(vec![if simple {
                        vec![Cell::Int(0)]
                    } else {
                        vec![Cell::Int(0), Cell::Int(0), Cell::Int(0)]
                    }]);
                }
                tables
                    .log
                    .insert((session, seq), (body, (!named.is_empty()).then_some(named)));
                let bases = i64::from(deferred > 0 && tables.bases.insert((session, deferred)));
                if bases == 1 && sql.contains("DELETE FROM mws_log") {
                    tables.log.retain(|&(s, q), _| s != session || q >= deferred);
                    tables
                        .chunks
                        .retain(|&(s, q, _), _| s != session || q >= deferred);
                    tables
                        .bases
                        .retain(|&(s, q)| s != session || q >= deferred);
                }
                let chunks = hashes.len() as i64;
                for (ord, (hash, chunk)) in hashes.into_iter().zip(bodies).enumerate() {
                    tables
                        .chunks
                        .insert((session, seq, ord as i64), (hash, chunk));
                }
                for (digest, text) in digests.into_iter().zip(texts) {
                    tables.templates.entry(digest).or_insert(text);
                }
                Ok(vec![if simple {
                    vec![Cell::Int(1)]
                } else {
                    vec![Cell::Int(1), Cell::Int(bases), Cell::Int(chunks)]
                }])
            }
            ("mws_log_live", 0) | ("mws_log_open", 1) | ("mws_log_live_after", 0) => {
                let session = p_int(params, 0)?;
                let raw_after = if operation == "mws_log_live_after" {
                    p_int(params, 1)?
                } else {
                    0
                };
                let after = if operation == "mws_log_live_after"
                    && self.defect == SnapDefect::LoadFromStart
                {
                    0
                } else {
                    raw_after
                };
                let Some((epoch, _)) = tables.owners.get(&session) else {
                    return Ok(Vec::new());
                };
                let mut last = tables.last(session);
                let root = tables.root(session);
                if operation == "mws_log_live_after"
                    && self.defect == SnapDefect::PartialTipSkipsGate
                    && last > raw_after.saturating_add(1)
                {
                    last -= 1;
                }
                let first = root.max(after.saturating_add(1)).max(1);
                let mut rows = vec![vec![
                    Cell::Int(*epoch),
                    Cell::Int(last),
                    Cell::Int(root),
                    Cell::Null,
                    Cell::Null,
                    Cell::Null,
                    Cell::Int(0),
                    Cell::Null,
                ]];
                if last < first {
                    return Ok(rows);
                }
                let gates: Vec<_> = tables
                    .log
                    .range((session, first)..=(session, last))
                    .collect();
                let named: BTreeSet<&Vec<u8>> = gates
                    .iter()
                    .filter_map(|(_, (_, templates))| templates.as_ref())
                    .flatten()
                    .collect();
                for (digest, body) in &tables.templates {
                    if named.contains(digest) {
                        self.meter.templates_read.fetch_add(1, Ordering::SeqCst);
                        rows.push(vec![
                            Cell::Null,
                            Cell::Null,
                            Cell::Null,
                            Cell::Null,
                            Cell::Bytes(body.clone()),
                            Cell::Bytes(digest.clone()),
                            Cell::Int(1),
                            Cell::Null,
                        ]);
                    }
                }
                for ((_, seq, ord), (hash, body)) in tables
                    .chunks
                    .range((session, first, i64::MIN)..=(session, last, i64::MAX))
                {
                    self.meter.chunks_read.fetch_add(1, Ordering::SeqCst);
                    rows.push(vec![
                        Cell::Null,
                        Cell::Null,
                        Cell::Null,
                        Cell::Int(*seq),
                        Cell::Bytes(body.clone()),
                        Cell::Bytes(hash.clone()),
                        Cell::Int(2),
                        Cell::Int(*ord),
                    ]);
                }
                for ((_, seq), (body, _)) in gates {
                    self.meter.gates_read.fetch_add(1, Ordering::SeqCst);
                    self.meter
                        .gate_bytes_read
                        .fetch_add(body.len() as u64, Ordering::SeqCst);
                    rows.push(vec![
                        Cell::Null,
                        Cell::Null,
                        Cell::Null,
                        Cell::Int(*seq),
                        Cell::Bytes(body.clone()),
                        Cell::Null,
                        Cell::Int(3),
                        Cell::Null,
                    ]);
                }
                Ok(rows)
            }
            ("mws_log_chunks", 0) => {
                let session = p_int(params, 0)?;
                let seqs = parse_list(p_text(params, 1)?)?;
                let ords = parse_list(p_text(params, 2)?)?;
                let frame = p_bytes(params, 3)?;
                let ord_int8 =
                    sql.contains("c.ord::bigint") || sql.contains("CAST(c.ord AS BIGINT)");
                let mut picked = std::collections::BTreeMap::new();
                for (seq, ord) in seqs.iter().zip(&ords) {
                    if let Some((hash, body)) = tables.chunks.get(&(session, *seq, *ord)) {
                        picked.insert((*seq, *ord), (hash, body));
                    }
                    if let Some((hash, body)) = tables.chunks.get(&(session, *seq, 0))
                        && *hash == frame
                    {
                        picked.insert((*seq, 0), (hash, body));
                    }
                }
                picked
                    .into_iter()
                    .map(|((seq, ord), (hash, body))| {
                        self.meter.chunks_read.fetch_add(1, Ordering::SeqCst);
                        let ord_cell = if ord_int8 {
                            Cell::Int(ord)
                        } else {
                            let ord32 = i32::try_from(ord).map_err(|_| {
                                StoreError::Backend("chunk ord overflows int4".to_owned())
                            })?;
                            Cell::Int4(ord32)
                        };
                        Ok(vec![
                            Cell::Int(seq),
                            ord_cell,
                            Cell::Bytes(hash.clone()),
                            Cell::Bytes(body.clone()),
                        ])
                    })
                    .collect()
            }
            ("mws_log_template" | "mws_log_snapshot_head" | "mws_row_read", 0) => {
                let digest = p_bytes(params, 0)?;
                let is_snap = digest.starts_with(SNAPSHOT_PREFIX);
                if is_snap {
                    self.meter.snapshot_reads.fetch_add(1, Ordering::SeqCst);
                    if self.skip_snapshots.load(Ordering::SeqCst)
                        || self.defect == SnapDefect::SnapshotSkipped
                    {
                        return Ok(Vec::new());
                    }
                } else {
                    self.meter.templates_read.fetch_add(1, Ordering::SeqCst);
                }
                Ok(tables
                    .templates
                    .get(&digest)
                    .map(|body| vec![Cell::Bytes(body.clone())])
                    .into_iter()
                    .collect())
            }
            ("mws_log_snapshot_missing" | "mws_row_read_many", 0) => {
                let mut keys = p_array(params, 0)?;
                keys.sort();
                keys.dedup();
                self.meter.snapshot_reads.fetch_add(1, Ordering::SeqCst);
                if self.skip_snapshots.load(Ordering::SeqCst)
                    || self.defect == SnapDefect::SnapshotSkipped
                {
                    return Ok(Vec::new());
                }
                Ok(keys
                    .into_iter()
                    .filter_map(|digest| {
                        tables
                            .templates
                            .get(&digest)
                            .map(|body| vec![Cell::Bytes(digest), Cell::Bytes(body.clone())])
                    })
                    .collect())
            }
            ("mws_log_snapshot_rows" | "mws_snapshot_rows", 0) => {
                let start = p_bytes(params, 0)?;
                let end = p_bytes(params, 1)?;
                self.meter.snapshot_reads.fetch_add(1, Ordering::SeqCst);
                if self.skip_snapshots.load(Ordering::SeqCst)
                    || self.defect == SnapDefect::SnapshotSkipped
                {
                    return Ok(Vec::new());
                }
                Ok(tables
                    .templates
                    .range(start..end)
                    .map(|(digest, body)| {
                        vec![Cell::Bytes(digest.clone()), Cell::Bytes(body.clone())]
                    })
                    .collect())
            }
            ("mws_log_put_template", 0) => {
                let digest = p_bytes(params, 0)?;
                let body = p_bytes(params, 1)?;
                tables.templates.entry(digest).or_insert(body);
                Ok(Vec::new())
            }
            ("mws_log_put_snapshot", 0) => {
                let digest = p_bytes(params, 0)?;
                let body = p_bytes(params, 1)?;
                self.meter.snapshot_writes.fetch_add(1, Ordering::SeqCst);
                tables.templates.insert(digest, body);
                Ok(Vec::new())
            }
            ("mws_log_vacuum", 0) => Ok(Vec::new()),
            ("mws_put_snapshot", _) => {
                self.meter.snapshot_writes.fetch_add(1, Ordering::SeqCst);
                if let (Ok(names), Ok(bodies)) = (p_array(params, 0), p_array(params, 1)) {
                    for (digest, body) in names.into_iter().zip(bodies) {
                        tables.templates.insert(digest, body);
                    }
                } else if let Ok(drops) = p_array(params, 0) {
                    for digest in drops {
                        tables.templates.remove(&digest);
                    }
                } else if let (Ok(start), Ok(end)) = (p_bytes(params, 0), p_bytes(params, 1)) {
                    let held: Vec<Vec<u8>> = tables
                        .templates
                        .keys()
                        .filter(|digest| **digest >= start && **digest < end)
                        .cloned()
                        .collect();
                    for digest in held {
                        tables.templates.remove(&digest);
                    }
                }
                Ok(Vec::new())
            }
            ("mws_log_forget", 0) => {
                let session = p_int(params, 0)?;
                let id = p_text(params, 1)?;
                let snap = p_bytes(params, 2)?;
                let owned = tables
                    .owners
                    .get(&session)
                    .is_some_and(|(_, who)| who == id);
                if !owned {
                    return Ok(vec![vec![
                        Cell::Int(0),
                        Cell::Int(0),
                        Cell::Int(0),
                        Cell::Int(0),
                    ]]);
                }
                tables.owners.remove(&session);
                let g = tables.log.len();
                tables.log.retain(|(s, _), _| *s != session);
                let g = (g - tables.log.len()) as i64;
                let c = tables.chunks.len();
                tables.chunks.retain(|(s, _, _), _| *s != session);
                let c = (c - tables.chunks.len()) as i64;
                let b = tables.bases.len();
                tables.bases.retain(|(s, _)| *s != session);
                let b = (b - tables.bases.len()) as i64;
                tables.templates.remove(&snap);
                Ok(vec![vec![
                    Cell::Int(1),
                    Cell::Int(g),
                    Cell::Int(c),
                    Cell::Int(b),
                ]])
            }
            (other, _) => Err(StoreError::Backend(format!(
                "sim log pg does not support {other}"
            ))),
        })
    }
}

impl Sql for SimLogPg {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            Ok(self.tables.update(|tables| {
                statements
                    .iter()
                    .map(|statement| {
                        if statement
                            .sql
                            .starts_with("SELECT CAST(version AS TEXT) FROM nanocode_formats")
                        {
                            return tables
                                .formats
                                .get(statement.params[0])
                                .map(|version| vec![Some(version.to_string())])
                                .into_iter()
                                .collect();
                        }
                        if statement.sql.starts_with("INSERT INTO nanocode_formats") {
                            tables.formats.insert(
                                statement.params[0].to_owned(),
                                statement.params[1].parse().unwrap_or_default(),
                            );
                        }
                        Vec::new()
                    })
                    .collect()
            }))
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::Postgres
    }

    fn binary_rows(&self) -> bool {
        self.binary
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
            if operation == "mws_put_snapshot" {
                self.meter.snapshot_writes.fetch_add(1, Ordering::SeqCst);
                for statement in statements {
                    self.put_snapshot_rows(statement.sql, &statement.params)?;
                }
                return Ok(());
            }
            for (at, statement) in statements.iter().enumerate() {
                for row in self.answer(operation, at, statements.len(), statement.sql, &statement.params)? {
                    let encoded: Vec<Option<Vec<u8>>> =
                        row.iter().map(|cell| cell.encode(self.binary)).collect();
                    let columns: Vec<Option<&[u8]>> =
                        encoded.iter().map(Option::as_deref).collect();
                    sink.row(at, &columns)?;
                }
            }
            Ok(())
        })
    }
}

struct NoSnap(Arc<dyn GateStore>);

impl GateStore for NoSnap {
    fn keeps_snapshots(&self) -> bool {
        false
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.0.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.0.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.0.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.0.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.0.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.0.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.0.put_template(digest, body)
    }
}

struct StaleRootStore {
    inner: Arc<dyn GateStore>,
    forced_root: u64,
}

impl GateStore for StaleRootStore {
    fn keeps_snapshots(&self) -> bool {
        true
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.snapshot(session)
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn nanocode_gatelog::SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.snapshot_rows(session, sink)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        let forced = self.forced_root;
        Box::pin(async move {
            Ok(self.inner.tip(session).await?.map(|mut tip| {
                tip.head.root = forced;
                tip
            }))
        })
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        let forced = self.forced_root;
        Box::pin(async move {
            struct FakeRoot<'s> {
                forced: u64,
                sink: &'s mut dyn LiveSink,
            }
            impl LiveSink for FakeRoot<'_> {
                fn head(&mut self, mut head: Head) -> Result<(), StoreError> {
                    head.root = self.forced;
                    self.sink.head(head)
                }
                fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
                    self.sink.gate(seq, record)
                }
                fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
                    self.sink.template(digest, body)
                }
                fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
                    self.sink.chunk(key, body)
                }
            }
            let mut fake = FakeRoot { forced, sink };
            let mut head = self.inner.live_after(session, after, &mut fake).await?;
            head.root = forced;
            Ok(head)
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}

fn policy(codec: Codec) -> Policy {
    Policy {
        codec,
        at_risk: AtRisk::default(),
        seen: Window::Turns(8),
        thinking: ThinkingRetention::Session,
    }
}

fn cid(seed: u64, n: u64) -> [u8; 16] {
    let mut out = [0_u8; 16];
    out[..8].copy_from_slice(&seed.to_le_bytes());
    out[8..].copy_from_slice(&n.to_le_bytes());
    out
}

fn big_blob(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| tag.wrapping_add((i.wrapping_mul(31) ^ (i >> 5)) as u8))
        .collect()
}

async fn assert_parity(
    label: &str,
    resumed: &GateSession,
    full: &GateSession,
) -> Result<(), String> {
    let r = resumed
        .live()
        .map_err(|e| format!("{label}: resumed live: {e}"))?;
    let f = full
        .live()
        .map_err(|e| format!("{label}: full live: {e}"))?;
    if r.head() != f.head() {
        return Err(format!(
            "{label}: head mismatch: resumed {:?} vs full {:?}",
            r.head(),
            f.head()
        ));
    }
    if r.gates() != f.gates() {
        return Err(format!(
            "{label}: gates mismatch: resumed {} vs full {}",
            r.gates().len(),
            f.gates().len()
        ));
    }
    if r.entries() != f.entries() {
        return Err(format!(
            "{label}: entries mismatch: resumed {} vs full {}",
            r.entries().len(),
            f.entries().len()
        ));
    }
    if r.open_calls() != f.open_calls() {
        return Err(format!(
            "{label}: open_calls mismatch: resumed {:?} vs full {:?}",
            r.open_calls(),
            f.open_calls()
        ));
    }
    if r.seen_ids() != f.seen_ids() {
        return Err(format!("{label}: seen_ids mismatch"));
    }
    if r.template() != f.template() {
        return Err(format!("{label}: template mismatch"));
    }
    if r.tools() != f.tools() {
        return Err(format!("{label}: tools mismatch"));
    }
    for (idx, (re, fe)) in r.entries().iter().zip(f.entries()).enumerate() {
        if let (Some(rc), Some(fc)) = (re.entry.content(), fe.entry.content()) {
            let rb = resumed
                .bytes(rc)
                .await
                .map_err(|e| format!("{label}: resumed bytes at {idx}: {e}"))?;
            let fb = full
                .bytes(fc)
                .await
                .map_err(|e| format!("{label}: full bytes at {idx}: {e}"))?;
            if rb != fb {
                return Err(format!("{label}: resolved content differs at entry {idx}"));
            }
        }
    }
    Ok(())
}

async fn run_async(seed: u64, defect: SnapDefect) -> Result<String, String> {
    let mut rng = Rng::derive(seed, "gatelog_snap");
    let binary = rng.below(2) == 0;
    let codec = if rng.below(2) == 0 {
        Codec::Plain
    } else {
        Codec::Zstd {
            level: Level::new(1).ok_or_else(|| "bad level".to_owned())?,
            dictionary: Dictionary::NONE,
        }
    };
    let host = Arc::new(SimLogPg::new(binary, defect));
    let store_raw = Arc::new(
        SqlGates::log(Arc::clone(&host) as Arc<dyn Sql>)
            .await
            .map_err(|e| e.to_string())?,
    );
    assert!(store_raw.keeps_snapshots(), "SqlGates::log keeps snapshots");
    let store: Arc<dyn GateStore> = store_raw;
    let nosnap: Arc<dyn GateStore> = Arc::new(NoSnap(Arc::clone(&store)));
    let session = Session::new(format!("pg-snap-{seed}"));
    let every_gates = rng.range(4, 9);
    let mut writer = GateSession::open(Arc::clone(&store), session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?
        .with_checkpoint(every_gates, 0);

    let tmpl_body = serde_json::json!({"system": format!("seed-{seed}")})
        .to_string()
        .into_bytes();
    let tmpl_digest = hash(&tmpl_body);
    let repeated_inline = format!("repeated-inline-payload-seed-{seed}").into_bytes();
    let repeated_chunked = big_blob((seed & 0xff) as u8, 20_480);
    let mut early_client_id = None;

    let total_turns = rng.range(12, 18);
    for turn in 0..total_turns {
        let id = cid(seed, turn);
        if turn == 0 {
            early_client_id = Some(id);
        }
        let prompt = format!("prompt-{seed}-{turn}");
        writer
            .input(InputClass::Prompt, id, prompt.as_bytes())
            .map_err(|e| e.to_string())?;
        if turn == 0 {
            writer
                .template(tmpl_digest, &tmpl_body)
                .await
                .map_err(|e| e.to_string())?;
        }
        writer
            .value(ValueKind::Time, (1000 + turn).to_le_bytes().to_vec())
            .map_err(|e| e.to_string())?;
        let call_id = format!("call-{turn}");
        writer
            .output(
                0,
                vec![
                    Block::Text(format!("thinking-{turn}")),
                    Block::ToolUse {
                        id: call_id,
                        tool: 0,
                        input: br#"{"k":1}"#.to_vec(),
                    },
                ],
                1,
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let _ = writer
            .batch(vec![Call {
                call: 0,
                block: 1,
                effect: Effect::External,
            }])
            .await
            .map_err(|e| e.to_string())?;
        let result_bytes: &[u8] = if turn == 1 || turn == total_turns - 1 {
            &repeated_chunked
        } else if turn == 2 || turn == total_turns - 2 {
            &repeated_inline
        } else {
            b"ok-result"
        };
        writer
            .result(0, 1, Status::Ok, result_bytes)
            .map_err(|e| e.to_string())?;
        writer
            .output(1, vec![Block::Text(format!("reply-{turn}"))], 1, true)
            .await
            .map_err(|e| e.to_string())?;
        writer
            .reply(Outcome::Completed)
            .await
            .map_err(|e| e.to_string())?;
        writer.published().map_err(|e| e.to_string())?;
    }

    let exact_head = writer.live().map_err(|e| e.to_string())?.head();
    assert!(
        writer.checkpoint().await.map_err(|e| e.to_string())?,
        "explicit checkpoint writes snapshot"
    );
    let snap_seq = writer.checkpoint_seq();
    assert_eq!(
        snap_seq, exact_head.last,
        "checkpoint seq matches exact tip"
    );

    host.meter.reset();
    let exact_resumed = GateSession::open(Arc::clone(&store), session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?;
    let exact_gates_read = host.meter.gates_read.load(Ordering::SeqCst);
    if exact_gates_read != 0 {
        return Err(format!(
            "exact snapshot resume read {exact_gates_read} gates instead of 0"
        ));
    }
    let exact_full = GateSession::open(Arc::clone(&nosnap), session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?;
    assert_parity("exact_snapshot", &exact_resumed, &exact_full).await?;

    let tail_turns = 2_u64;
    let mut tail_writer = exact_resumed;
    for extra in 0..tail_turns {
        let turn = total_turns + extra;
        tail_writer
            .input(
                InputClass::Prompt,
                cid(seed, turn),
                format!("tail-{turn}").as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        tail_writer
            .output(
                0,
                vec![
                    Block::Text(format!("tail-text-{turn}")),
                    Block::ToolUse {
                        id: format!("tail-call-{turn}"),
                        tool: 0,
                        input: br#"{"tail":true}"#.to_vec(),
                    },
                ],
                1,
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let _ = tail_writer
            .batch(vec![Call {
                call: 0,
                block: 1,
                effect: Effect::External,
            }])
            .await
            .map_err(|e| e.to_string())?;
        if extra == 0 {
            tail_writer
                .result(0, 1, Status::Ok, &repeated_chunked)
                .map_err(|e| e.to_string())?;
            tail_writer
                .output(1, vec![Block::Text("tail-done".to_owned())], 1, true)
                .await
                .map_err(|e| e.to_string())?;
            tail_writer
                .reply(Outcome::Completed)
                .await
                .map_err(|e| e.to_string())?;
            tail_writer.published().map_err(|e| e.to_string())?;
        }
    }
    let crash_head = tail_writer.live().map_err(|e| e.to_string())?.head();
    let tail_delta = crash_head.last.saturating_sub(snap_seq);
    assert!(tail_delta >= 2, "crash tip advances past snapshot");

    host.meter.reset();
    let mut partial_resumed = GateSession::open(Arc::clone(&store), session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?;
    let partial_gates_read = host.meter.gates_read.load(Ordering::SeqCst);
    let partial_bytes_read = host.meter.gate_bytes_read.load(Ordering::SeqCst);

    host.meter.reset();
    let partial_full = GateSession::open(Arc::clone(&nosnap), session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?;
    let full_gates_read = host.meter.gates_read.load(Ordering::SeqCst);
    let full_bytes_read = host.meter.gate_bytes_read.load(Ordering::SeqCst);

    assert_parity("partial_tip_crash", &partial_resumed, &partial_full).await?;
    let slack = if nanocode_gatelog::formats::gate_deltas_written() {
        nanocode_gatelog::KEYFRAME_EVERY
    } else {
        0
    };
    if partial_gates_read < tail_delta || partial_gates_read > tail_delta + slack {
        return Err(format!(
            "partial-tip resume read {partial_gates_read} gates (expected {tail_delta}, full={full_gates_read})"
        ));
    }
    if partial_bytes_read >= full_bytes_read {
        return Err(format!(
            "partial-tip resume read {partial_bytes_read} bytes >= full {full_bytes_read}"
        ));
    }
    if let Some(early_id) = early_client_id {
        let dup = partial_resumed
            .input(InputClass::Prompt, early_id, b"dup")
            .map_err(|e| e.to_string())?;
        if dup != Accepted::Duplicate {
            return Err("partial-tip resumed session forgot early ClientId".to_owned());
        }
    }

    let snap_key = snap_key(&session);
    let saved_snap = host
        .tables
        .read(|t| t.templates.get(&snap_key).cloned())
        .ok_or_else(|| "snapshot missing in mws_log_template".to_owned())?;

    let mut corrupt = saved_snap.clone();
    let mid = corrupt.len() / 2;
    corrupt[mid] ^= 0x55;
    host.tables.update(|t| {
        t.templates.insert(snap_key.clone(), corrupt.clone());
    });
    let strict = nanocode_gates::sim::strict_snapshots(nanocode_gates::sim::Strict::Off);
    let corrupt_resumed =
        GateSession::open(Arc::clone(&store), session.clone(), policy(codec)).await;
    nanocode_gates::sim::strict_snapshots(strict);
    let corrupt_resumed = corrupt_resumed.map_err(|e| e.to_string())?;
    assert_parity("corrupt_snapshot_fallback", &corrupt_resumed, &partial_full).await?;

    let compact_session = Session::new(format!("pg-compact-{seed}"));
    let mut compact_writer =
        GateSession::open(Arc::clone(&store), compact_session.clone(), policy(codec))
            .await
            .map_err(|e| e.to_string())?;
    for t in 0..2_u64 {
        let prompt = format!("pre-compact-{seed}-{t}");
        compact_writer
            .input(InputClass::Prompt, cid(seed ^ 0xc000, t), prompt.as_bytes())
            .map_err(|e| e.to_string())?;
        if t == 0 {
            compact_writer
                .template(tmpl_digest, &tmpl_body)
                .await
                .map_err(|e| e.to_string())?;
        }
        compact_writer
            .output(0, vec![Block::Text(format!("pre-reply-{t}"))], 1, true)
            .await
            .map_err(|e| e.to_string())?;
        compact_writer
            .reply(Outcome::Completed)
            .await
            .map_err(|e| e.to_string())?;
        compact_writer.published().map_err(|e| e.to_string())?;
    }
    let pre_compact_head = compact_writer.live().map_err(|e| e.to_string())?.head();
    let saved_pre = compact_writer
        .checkpoint()
        .await
        .map_err(|e| e.to_string())?;
    assert!(saved_pre, "pre-compaction checkpoint stored");
    let compacted = compact_writer
        .compact(tmpl_digest, b"compacted summary", Vec::new())
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        compacted.head.deferred_base,
        pre_compact_head.last + 1,
        "compaction records deferred base directly past snapshot"
    );
    compact_writer
        .input(
            InputClass::Prompt,
            cid(seed ^ 0xc000, 99),
            b"post-compact-turn",
        )
        .map_err(|e| e.to_string())?;
    compact_writer
        .output(
            0,
            vec![Block::Text("post-compact-reply".to_owned())],
            1,
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    let promoted = compact_writer
        .reply(Outcome::Completed)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        promoted.head.root,
        pre_compact_head.last + 1,
        "post-compaction reply promotes deferred base into root"
    );
    compact_writer.published().map_err(|e| e.to_string())?;

    let stale_store: Arc<dyn GateStore> = if defect == SnapDefect::StaleRootSnapshotTrusted {
        Arc::new(StaleRootStore {
            inner: Arc::clone(&store),
            forced_root: pre_compact_head.root,
        })
    } else {
        Arc::clone(&store)
    };
    let compacted_resumed = GateSession::open(
        Arc::clone(&stale_store),
        compact_session.clone(),
        policy(codec),
    )
    .await
    .map_err(|e| e.to_string())?;
    let compacted_full =
        GateSession::open(Arc::clone(&nosnap), compact_session.clone(), policy(codec))
            .await
            .map_err(|e| e.to_string())?;
    assert_parity(
        "stale_root_after_compaction",
        &compacted_resumed,
        &compacted_full,
    )
    .await?;

    let mut post_compact = compacted_resumed;
    assert!(
        post_compact.checkpoint().await.map_err(|e| e.to_string())?,
        "post-compaction checkpoint stored"
    );
    post_compact
        .input(
            InputClass::Prompt,
            cid(seed ^ 0xc000, 100),
            b"post-snap-turn",
        )
        .map_err(|e| e.to_string())?;
    post_compact
        .output(0, vec![Block::Text("post-snap-reply".to_owned())], 1, true)
        .await
        .map_err(|e| e.to_string())?;
    post_compact
        .reply(Outcome::Completed)
        .await
        .map_err(|e| e.to_string())?;
    post_compact.published().map_err(|e| e.to_string())?;
    host.meter.reset();
    let post_resumed =
        GateSession::open(Arc::clone(&store), compact_session.clone(), policy(codec))
            .await
            .map_err(|e| e.to_string())?;
    let post_gates = host.meter.gates_read.load(Ordering::SeqCst);
    let post_full = GateSession::open(Arc::clone(&nosnap), compact_session.clone(), policy(codec))
        .await
        .map_err(|e| e.to_string())?;
    assert_parity("post_compaction_partial_tip", &post_resumed, &post_full).await?;
    let slack = if nanocode_gatelog::formats::gate_deltas_written() {
        nanocode_gatelog::KEYFRAME_EVERY
    } else {
        0
    };
    if post_gates < 1 || post_gates > 1 + slack {
        return Err(format!(
            "post-compaction partial-tip resume read {post_gates} gates (expected 1)"
        ));
    }

    let race_session = Session::new(format!("pg-fence-{seed}"));
    let head1 = store
        .claim(&race_session)
        .await
        .map_err(|e| e.to_string())?;
    let race_key = i64::from_ne_bytes(race_session.key().to_ne_bytes());
    host.tables.update(|t| {
        t.stale_owner_snapshot = Some((race_key, head1.epoch as i64));
    });
    let head2 = store
        .claim(&race_session)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(head2.epoch, head1.epoch + 1, "concurrent claim bumps epoch");
    let stale_encoded = nanocode_gatelog::encode(
        race_session.key(),
        nanocode_gatelog::Header {
            kind: Kind::Reply,
            epoch: head1.epoch,
            seq: 1,
            turn: 0,
        },
        &[Entry::Close(Outcome::Completed)],
        Vec::new(),
        Codec::Plain,
    )
    .map_err(|e| e.to_string())?;
    let stale_result = store.append(&race_session, head1, &stale_encoded).await;
    match stale_result {
        Err(GateError::Fenced { head }) if head.epoch == head2.epoch => {}
        other => {
            return Err(format!(
                "D4 fence failed under concurrent claim: stale epoch {} got {other:?}",
                head1.epoch
            ));
        }
    }
    let landed = host.tables.read(|t| t.last(race_key));
    if landed != 0 {
        return Err(format!(
            "D4 fence failed: stale writer landed seq {landed} after concurrent claim"
        ));
    }

    Ok(format!(
        "pgsnap(bin={binary},tail={partial_gates_read}/{full_gates_read},bytes={partial_bytes_read}/{full_bytes_read})"
    ))
}

pub(crate) fn check(seed: u64, defect: SnapDefect) -> Result<String, String> {
    block_on(run_async(seed, defect))
}
