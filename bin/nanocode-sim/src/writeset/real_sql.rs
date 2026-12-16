use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
    StoreFuture,
};
use nanocode_gatelog::{self as gatelog, GateStore};
use nanocode_sync::{Slot, block_on};

use super::{
    Invariant, Run,
    disk::Disk,
    real_core,
    record::HASH_BYTES,
    store::{Appended, Audit, Chunk, Crashed, Fault, Head, Side, Store, StoreMeter},
    store_pg::PgStore,
    workload::Workload,
};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    FenceUnchecked,
    GateSplit,
    DeferredBaseDropped,
    RowsKept,
}

pub const ALL: [Mutation; 4] = [
    Mutation::FenceUnchecked,
    Mutation::GateSplit,
    Mutation::DeferredBaseDropped,
    Mutation::RowsKept,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::RowsKept => "sql_compaction_rows_kept",
            _ => self.crate_mutation().name(),
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::FenceUnchecked => Invariant::D4,
            Self::GateSplit => Invariant::D7,
            Self::DeferredBaseDropped => Invariant::D8,
            Self::RowsKept => Invariant::D8,
        }
    }

    const fn crate_mutation(self) -> gatelog::sim::Mutation {
        match self {
            Self::FenceUnchecked => gatelog::sim::Mutation::SqlFenceUnchecked,
            Self::GateSplit => gatelog::sim::Mutation::SqlGateSplit,
            Self::DeferredBaseDropped => gatelog::sim::Mutation::SqlLogDeferredBaseDropped,
            Self::RowsKept => gatelog::sim::Mutation::CompactionRowsKept,
        }
    }
}

const SESSION: &str = "write_set";
const FAULT_ODDS: u64 = 4;
const PROBE_ODDS: u64 = 3;
const BINARY_ODDS: u64 = 2;
const FAULTS: [Fault; 3] = [
    Fault::Uncertain(Side::Before),
    Fault::Uncertain(Side::After),
    Fault::Duplicate,
];
const HEX_PREFIX: &str = "\\x";
const HEX_ELEMENT: &str = "\"\\\\x";

#[derive(Default)]
struct Calls {
    gates: AtomicU64,
    gate_statements: AtomicU64,
    other: AtomicU64,
    fenced_wrote: AtomicU64,
    fenced: AtomicU64,
    version: AtomicU64,
}

#[derive(Default)]
struct SimPg {
    store: Slot<PgStore>,
    crashed: AtomicBool,
    calls: Calls,
}

struct BinaryPg(Arc<SimPg>);

#[derive(Clone, Copy)]
enum Params<'p> {
    Text(&'p [&'p str]),
    Typed(&'p [SqlParam<'p>]),
}

enum Cell {
    Int(u64),
    Bytes(Vec<u8>),
    Null,
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("hex is ASCII"), 16)
                .expect("SqlGates sends hex")
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Params<'_> {
    fn int(self, at: usize) -> u64 {
        let value = match self {
            Self::Text(params) => params[at].parse().expect("SqlGates sends integers"),
            Self::Typed(params) => match params[at] {
                SqlParam::Int(value) => value,
                other => panic!("SqlGates sent {other:?} for an integer"),
            },
        };
        u64::from_ne_bytes(value.to_ne_bytes())
    }

    fn bytes(self, at: usize) -> Vec<u8> {
        match self {
            Self::Text(params) => unhex(
                params[at]
                    .strip_prefix(HEX_PREFIX)
                    .expect("SqlGates sends bytea as hex"),
            ),
            Self::Typed(params) => match params[at] {
                SqlParam::Bytes(bytes) => bytes.to_vec(),
                other => panic!("SqlGates sent {other:?} for a bytea"),
            },
        }
    }

    fn bytes_array(self, at: usize) -> Vec<Vec<u8>> {
        match self {
            Self::Text(params) => params[at]
                .strip_prefix('{')
                .and_then(|text| text.strip_suffix('}'))
                .expect("SqlGates sends a bytea array")
                .split(',')
                .filter(|element| !element.is_empty())
                .map(|element| {
                    unhex(
                        element
                            .strip_prefix(HEX_ELEMENT)
                            .and_then(|element| element.strip_suffix('"'))
                            .expect("SqlGates sends quoted hex elements"),
                    )
                })
                .collect(),
            Self::Typed(params) => match params[at] {
                SqlParam::BytesArray(values) => values.iter().map(|value| value.to_vec()).collect(),
                other => panic!("SqlGates sent {other:?} for a bytea array"),
            },
        }
    }
}

impl Cell {
    fn text(&self) -> Option<String> {
        match self {
            Self::Int(value) => Some(i64::from_ne_bytes(value.to_ne_bytes()).to_string()),
            Self::Bytes(bytes) => Some(format!("{HEX_PREFIX}{}", hex(bytes))),
            Self::Null => None,
        }
    }

    fn binary(&self) -> Option<Vec<u8>> {
        match self {
            Self::Int(value) => Some(value.to_be_bytes().to_vec()),
            Self::Bytes(bytes) => Some(bytes.clone()),
            Self::Null => None,
        }
    }
}

fn head_row(head: Head) -> Vec<Cell> {
    vec![
        Cell::Int(head.epoch),
        Cell::Int(head.last),
        Cell::Int(head.root),
    ]
}

impl SimPg {
    fn crashed(&self) -> StoreError {
        self.crashed.store(true, Ordering::SeqCst);
        StoreError::Backend("the sim Postgres crashed".to_owned())
    }

    fn count(&self, operation: &str, statements: usize) {
        if matches!(operation, "mws_gate" | "mws_log_gate" | "mws_log_claim_gate") {
            self.calls.gates.fetch_add(1, Ordering::SeqCst);
            self.calls
                .gate_statements
                .fetch_add(statements as u64, Ordering::SeqCst);
        } else {
            self.calls.other.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn format(&self, statements: &[SqlStatement<'_>]) -> Vec<Vec<SqlRow>> {
        statements
            .iter()
            .map(|statement| {
                if statement
                    .sql
                    .starts_with("SELECT CAST(version AS TEXT) FROM nanocode_formats")
                {
                    let version = self.calls.version.load(Ordering::SeqCst);
                    if version == 0 {
                        Vec::new()
                    } else {
                        vec![vec![Some(version.to_string())]]
                    }
                } else {
                    if statement.sql.starts_with("INSERT INTO nanocode_formats") {
                        self.calls.version.store(
                            statement.params[1].parse().expect("a version"),
                            Ordering::SeqCst,
                        );
                    }
                    Vec::new()
                }
            })
            .collect()
    }

    fn answer(
        &self,
        operation: &str,
        sql: &str,
        params: Params<'_>,
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        let mut store = self.store.take().ok_or_else(|| {
            StoreError::Backend("no store is lent to the sim Postgres".to_owned())
        })?;
        let answer = self.on(&mut store, operation, sql, params);
        self.store.put(store);
        answer
    }

    fn on(
        &self,
        store: &mut PgStore,
        operation: &str,
        sql: &str,
        params: Params<'_>,
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        match operation {
            "mws_days" => Ok(vec![vec![Cell::Int(1)]]),
            "mws_claim" | "mws_log_claim" => match store.claim() {
                Ok(head) => Ok(vec![head_row(head)]),
                Err(Crashed) => Err(self.crashed()),
            },
            "mws_tip" => {
                let head = store.head().map_err(|Crashed| self.crashed())?;
                let Some(head) = head else {
                    return Ok(Vec::new());
                };
                let mut last = None;
                let mut fork = store.fork();
                let _ = fork.live(&mut |seq, bytes| {
                    if seq == head.last {
                        last = gatelog::check(bytes);
                    }
                });
                let mut row = head_row(head);
                row.push(Cell::Int(last.unwrap_or_default()));
                Ok(vec![row])
            }
            "mws_log_tip" => {
                let head = store.head().map_err(|Crashed| self.crashed())?;
                let Some(head) = head else {
                    return Ok(Vec::new());
                };
                let mut last = None;
                let mut fork = store.fork();
                let _ = fork.live(&mut |seq, bytes| {
                    if seq == head.last {
                        last = bytes
                            .len()
                            .checked_sub(gatelog::CHECK_BYTES)
                            .and_then(|at| bytes.get(at..))
                            .map(<[u8]>::to_vec);
                    }
                });
                let mut row = head_row(head);
                row.push(last.map_or(Cell::Null, Cell::Bytes));
                Ok(vec![row])
            }
            "mws_log_open_live" => {
                let checked_query = match params {
                    Params::Typed(t) => t.len() == 4,
                    Params::Text(t) => t.len() == 4,
                };
                let mut rows = Vec::new();
                if checked_query {
                    let version = self.calls.version.load(Ordering::SeqCst);
                    if version == 0 {
                        return Err(StoreError::Backend(
                            "relation nanocode_formats does not exist".to_owned(),
                        ));
                    }
                    rows.push(vec![
                        Cell::Int(version), Cell::Null, Cell::Null, Cell::Null,
                        Cell::Null, Cell::Null, Cell::Int((-2_i64) as u64), Cell::Null,
                    ]);
                }
                let head = store.head().map_err(|Crashed| self.crashed())?;
                let Some(head) = head else {
                    return Ok(rows);
                };
                let mut hrow = head_row(head);
                hrow.extend([Cell::Null, Cell::Null, Cell::Null, Cell::Int(0), Cell::Null]);
                rows.push(hrow);
                if head.last > 0 {
                    let mut gates = Vec::new();
                    let mut fork = store.fork();
                    let _ = fork.live(&mut |seq, bytes| {
                        gates.push((seq, bytes.to_vec()));
                    });
                    for (seq, body) in gates {
                        rows.push(vec![
                            Cell::Null, Cell::Null, Cell::Null, Cell::Int(seq),
                            Cell::Bytes(body), Cell::Null, Cell::Null, Cell::Null,
                        ]);
                    }
                }
                Ok(rows)
            }
            "mws_log_claim_gate" => {
                let n = match params {
                    Params::Typed(t) => t.len(),
                    Params::Text(t) => t.len(),
                };
                let (fresh, single_col, seq, deferred_base, body, hashes, bodies, exp_epoch, exp_last, exp_root) =
                    match n {
                        3 => (true, true, 1, 0, params.bytes(2), Vec::new(), Vec::new(), 0, 0, 0),
                        6 => (true, true, 1, 0, params.bytes(2), Vec::new(), Vec::new(), 0, 0, 0),
                        7 => (false, true, params.int(2), 0, params.bytes(3), Vec::new(), Vec::new(), params.int(4), params.int(5), params.int(6)),
                        11 => (true, false, params.int(2), params.int(3), params.bytes(4), params.bytes_array(5), params.bytes_array(6), 0, 0, 0),
                        14 => (false, false, params.int(2), params.int(3), params.bytes(4), params.bytes_array(5), params.bytes_array(6), params.int(11), params.int(12), params.int(13)),
                        _ => return Err(StoreError::Backend(format!("unexpected mws_log_claim_gate params {n}"))),
                    };
                let cur = store.head().map_err(|Crashed| self.crashed())?;
                let ok_claim = if fresh {
                    cur.is_none()
                } else {
                    cur.is_some_and(|h| h.epoch == exp_epoch && h.last == exp_last && h.root == exp_root)
                };
                if !ok_claim {
                    return Ok(vec![if single_col {
                        vec![Cell::Int(0)]
                    } else {
                        vec![Cell::Int(0), Cell::Int(0), Cell::Int(0)]
                    }]);
                }
                let claimed = store.claim().map_err(|Crashed| self.crashed())?;
                let compaction = body.first() != Some(&0x44)
                    && body
                        .get(1)
                        .is_some_and(|b| b & 0b11 == gatelog::Kind::Compaction.byte());
                let gate = Gate {
                    epoch: claimed.epoch,
                    seq,
                    root: compaction,
                    base: Some(deferred_base),
                    body,
                    hashes,
                    bodies,
                };
                let retires = deferred_base > 0
                    && sql.contains("DELETE FROM mws_log")
                    && sql.contains("DELETE FROM mws_log_chunk")
                    && sql.contains("DELETE FROM mws_log_base");
                Ok(self
                    .gate(store, gate)?
                    .into_iter()
                    .map(|[gates, chunks]| {
                        let bases = if gates == 1 && deferred_base > 0 { 1 } else { 0 };
                        if bases == 1 && retires {
                            store.retire_below(deferred_base);
                        }
                        if single_col {
                            vec![Cell::Int(gates)]
                        } else {
                            vec![Cell::Int(gates), Cell::Int(bases), Cell::Int(chunks)]
                        }
                    })
                    .collect())
            }
            "mws_log_gate" => {
                let simple = matches!(params, Params::Typed(typed) if typed.len() == 4)
                    || matches!(params, Params::Text(text) if text.len() == 4);
                let (deferred_base, body, hashes, bodies) = if simple {
                    (0, params.bytes(3), Vec::new(), Vec::new())
                } else {
                    (
                        params.int(3),
                        params.bytes(4),
                        params.bytes_array(5),
                        params.bytes_array(6),
                    )
                };
                let compaction = body.first() != Some(&0x44)
                    && body
                        .get(1)
                        .is_some_and(|b| b & 0b11 == gatelog::Kind::Compaction.byte());
                let gate = Gate {
                    epoch: params.int(1),
                    seq: params.int(2),
                    root: compaction,
                    base: Some(deferred_base),
                    body,
                    hashes,
                    bodies,
                };
                let retires = deferred_base > 0
                    && sql.contains("DELETE FROM mws_log")
                    && sql.contains("DELETE FROM mws_log_chunk")
                    && sql.contains("DELETE FROM mws_log_base");
                Ok(self
                    .gate(store, gate)?
                    .into_iter()
                    .map(|[gates, chunks]| {
                        let bases = if gates == 1 && deferred_base > 0 {
                            1
                        } else {
                            0
                        };
                        if bases == 1 && retires {
                            store.retire_below(deferred_base);
                        }
                        if simple {
                            vec![Cell::Int(gates)]
                        } else {
                            vec![Cell::Int(gates), Cell::Int(bases), Cell::Int(chunks)]
                        }
                    })
                    .collect())
            }
            "mws_log_vacuum" => Ok(Vec::new()),
            "mws_log_live" => {
                let mut gates = Vec::new();
                let head = store
                    .live(&mut |seq, bytes| gates.push((seq, bytes.to_vec())))
                    .map_err(|Crashed| self.crashed())?;
                if head.epoch == 0 {
                    return Ok(Vec::new());
                }
                let mut first = head_row(head);
                first.extend([Cell::Null, Cell::Null]);
                Ok(std::iter::once(first)
                    .chain(gates.into_iter().map(|(seq, body)| {
                        vec![
                            Cell::Null,
                            Cell::Null,
                            Cell::Null,
                            Cell::Int(seq),
                            Cell::Bytes(body),
                        ]
                    }))
                    .collect())
            }
            "mws_gate" => {
                let gate = Gate {
                    epoch: params.int(1),
                    seq: params.int(2),
                    root: params.int(4) == 1,
                    base: None,
                    body: params.bytes(5),
                    hashes: params.bytes_array(6),
                    bodies: params.bytes_array(7),
                };
                Ok(self
                    .gate(store, gate)?
                    .into_iter()
                    .map(|[gates, chunks]| vec![Cell::Int(gates), Cell::Int(chunks)])
                    .collect())
            }
            "mws_live" => {
                let mut gates = Vec::new();
                let head = store
                    .live(&mut |seq, bytes| gates.push((seq, bytes.to_vec())))
                    .map_err(|Crashed| self.crashed())?;
                if head.epoch == 0 {
                    return Ok(Vec::new());
                }
                let mut rows: Vec<Vec<Cell>> = gates
                    .into_iter()
                    .map(|(seq, body)| {
                        let mut row = head_row(head);
                        row.push(Cell::Int(seq));
                        row.push(Cell::Bytes(body));
                        row
                    })
                    .collect();
                if rows.is_empty() {
                    let mut row = head_row(head);
                    row.extend([Cell::Null, Cell::Null]);
                    rows.push(row);
                }
                Ok(rows)
            }
            other => Err(StoreError::Backend(format!(
                "the sim Postgres has no {other} statement"
            ))),
        }
    }
}

struct Gate {
    epoch: u64,
    seq: u64,
    root: bool,
    base: Option<u64>,
    body: Vec<u8>,
    hashes: Vec<Vec<u8>>,
    bodies: Vec<Vec<u8>>,
}

impl SimPg {
    fn gate(&self, store: &mut PgStore, gate: Gate) -> Result<Vec<[u64; 2]>, StoreError> {
        let chunks: Vec<Chunk> = gate
            .hashes
            .into_iter()
            .zip(gate.bodies)
            .map(|(hash, body)| Chunk {
                hash: hash.try_into().expect("a chunk hash"),
                body,
            })
            .collect();
        let written = store.meter().written;
        let appended = match gate.base {
            None => store.append(gate.epoch, gate.seq, gate.root, &gate.body, &chunks),
            Some(base) => {
                store.append_log(gate.epoch, gate.seq, gate.root, base, &gate.body, &chunks)
            }
        };
        match appended {
            Ok(Appended::Durable) => Ok(vec![[1, chunks.len() as u64]]),
            Ok(Appended::Fenced) => {
                self.calls.fenced.fetch_add(1, Ordering::SeqCst);
                if store.meter().written != written {
                    self.calls.fenced_wrote.fetch_add(1, Ordering::SeqCst);
                }
                Ok(vec![[0, 0]])
            }
            Ok(Appended::Uncertain) => Err(StoreError::Backend(
                "the connection closed after the gate was sent".to_owned(),
            )),
            Err(Crashed) => Err(self.crashed()),
        }
    }
}

fn first<'s, T>(statements: &'s [T]) -> Result<&'s T, StoreError> {
    statements
        .first()
        .ok_or_else(|| StoreError::Backend("SqlGates sent no statement".to_owned()))
}

impl Sql for SimPg {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            self.count(operation, statements.len());
            if operation == "format" {
                return Ok(self.format(statements));
            }
            let stmt = first(statements)?;
            let rows = self.answer(operation, stmt.sql, Params::Text(&stmt.params))?;
            Ok(vec![
                rows.iter()
                    .map(|row| row.iter().map(Cell::text).collect())
                    .collect(),
            ])
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> nanocode_durability_core::SqlDialect {
        nanocode_durability_core::SqlDialect::Postgres
    }
}

impl Sql for BinaryPg {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.0.transaction(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> nanocode_durability_core::SqlDialect {
        nanocode_durability_core::SqlDialect::Postgres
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
            self.0.count(operation, statements.len());
            let stmt = first(statements)?;
            let rows = self
                .0
                .answer(operation, stmt.sql, Params::Typed(&stmt.params))?;
            for row in rows {
                let cells: Vec<Option<Vec<u8>>> = row.iter().map(Cell::binary).collect();
                let columns: Vec<Option<&[u8]>> = cells.iter().map(Option::as_deref).collect();
                sink.row(0, &columns)?;
            }
            Ok(())
        })
    }
}

struct RealSql {
    store: Option<PgStore>,
    host: Arc<SimPg>,
    gates: gatelog::SqlGates<dyn Sql>,
    binary: bool,
    log: bool,
    session: gatelog::Session,
    rng: Rng,
    appends: u64,
    probes: u64,
    resolved: u64,
    deferred_base: u64,
    uncertain: Option<(gatelog::Encoded, gatelog::Head)>,
    checked: Vec<Invariant>,
    wrong: Vec<(Invariant, String)>,
}

impl RealSql {
    fn open(seed: u64, mutation: super::WriteSetMutation) -> Self {
        let host = Arc::new(SimPg::default());
        host.store.put(
            PgStore::new(Disk::new(seed, mutation), mutation)
                .keyed(gatelog::Session::new(SESSION).key()),
        );
        let binary = Rng::derive(seed, "write_set_sql_rows").below(BINARY_ODDS) == 0;
        let sql: Arc<dyn Sql> = if binary {
            Arc::new(BinaryPg(Arc::clone(&host)))
        } else {
            Arc::clone(&host) as Arc<dyn Sql>
        };
        let gates = block_on(gatelog::SqlGates::log(sql))
            .expect("the sim Postgres takes the gate log schema");
        let store = host.store.take();
        Self {
            store,
            host,
            gates,
            binary,
            log: true,
            session: gatelog::Session::new(SESSION),
            rng: Rng::derive(seed, "write_set_sql"),
            appends: 0,
            probes: 0,
            resolved: 0,
            deferred_base: 0,
            uncertain: None,
            checked: Vec::new(),
            wrong: Vec::new(),
        }
    }

    fn store(&mut self) -> &mut PgStore {
        self.store
            .as_mut()
            .expect("the store is home between statements")
    }

    fn lend<T>(
        &mut self,
        call: impl AsyncFnOnce(&gatelog::SqlGates<dyn Sql>, &gatelog::Session) -> T,
    ) -> Result<T, Crashed> {
        let store = self
            .store
            .take()
            .expect("the store is home between statements");
        self.host.store.put(store);
        self.host.crashed.store(false, Ordering::SeqCst);
        let answer = block_on(call(&self.gates, &self.session));
        self.store = self.host.store.take();
        if self.host.crashed.load(Ordering::SeqCst) {
            return Err(Crashed);
        }
        Ok(answer)
    }

    fn probe(&mut self, epoch: u64, encoded: &gatelog::Encoded) -> Result<(), Crashed> {
        self.probes += 1;
        let stale = epoch + 1;
        let mut gate = encoded.clone();
        gate.header.epoch = stale;
        let head = gatelog::Head {
            epoch: stale,
            last: gate.header.seq - 1,
            root: 0,
            deferred_base: 0,
        };
        let written = self.store().meter().written;
        let fenced_wrote = self.host.calls.fenced_wrote.load(Ordering::SeqCst);
        let answer =
            self.lend(async move |gates, session| gates.append(session, head, &gate).await)?;
        self.checked.push(Invariant::D4);
        if !matches!(answer, Err(gatelog::GateError::Fenced { .. })) {
            self.wrong.push((
                Invariant::D4,
                format!(
                    "a gate at unclaimed epoch {stale} came back {answer:?} from the SQL store"
                ),
            ));
        }
        if self.store().meter().written != written
            || self.host.calls.fenced_wrote.load(Ordering::SeqCst) != fenced_wrote
        {
            self.wrong.push((
                Invariant::D4,
                format!("a fenced gate statement at epoch {stale} wrote rows"),
            ));
        }
        Ok(())
    }
}

impl RealSql {
    fn reread(&mut self, compaction: u64) -> Result<(), Crashed> {
        let mut gates = Vec::new();
        let head = self.lend(async |store, session| {
            let mut collect = Collect(&mut gates);
            store.live(session, &mut collect).await
        })?;
        self.checked.push(Invariant::D8);
        match head {
            Ok(head) if head.deferred_base == compaction => {}
            other => self.wrong.push((
                Invariant::D8,
                format!(
                    "a resume read after compaction {compaction} answered {other:?}, not its deferred base"
                ),
            )),
        }
        Ok(())
    }
}

impl Store for RealSql {
    fn claim(&mut self) -> Result<Head, Crashed> {
        let head = self
            .lend(async |gates, session| gates.claim(session).await)?
            .expect("the sim Postgres claims");
        self.deferred_base = 0;
        self.uncertain = None;
        Ok(Head {
            epoch: head.epoch,
            last: head.last,
            root: head.root,
        })
    }

    fn append(
        &mut self,
        epoch: u64,
        seq: u64,
        root: bool,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed> {
        self.appends += 1;
        let encoded = gatelog::Encoded {
            header: gatelog::Header {
                kind: if root {
                    gatelog::Kind::Compaction
                } else {
                    gatelog::Kind::Reply
                },
                epoch,
                seq,
                turn: 0,
            },
            bytes: gate.to_vec(),
            plain_bytes: None,
            opened: Vec::new(),
            chunks: chunks
                .iter()
                .map(|chunk| gatelog::ChunkRow {
                    hash: chunk.hash,
                    body: chunk.body.clone(),
                })
                .collect(),
            plain: gate.len(),
        };
        if self.rng.below(PROBE_ODDS) == 0 {
            self.probe(epoch, &encoded)?;
        }
        if self.rng.below(FAULT_ODDS) == 0 {
            let fault = FAULTS
                [usize::try_from(self.rng.below(FAULTS.len() as u64)).expect("a fault index")];
            let at = self.store().meter().ops + 1;
            self.store().fault(at, fault);
        }
        let head = gatelog::Head {
            epoch,
            last: seq - 1,
            root: 0,
            deferred_base: self.deferred_base,
        };
        let attempted = encoded.clone();
        let calls = &self.host.calls;
        let before = [
            &calls.gates,
            &calls.gate_statements,
            &calls.other,
            &calls.fenced,
        ]
        .map(|counter| counter.load(Ordering::SeqCst));
        let answer =
            self.lend(async move |gates, session| gates.append(session, head, &encoded).await)?;
        let calls = &self.host.calls;
        let [sent, statements, other, fenced] = [
            &calls.gates,
            &calls.gate_statements,
            &calls.other,
            &calls.fenced,
        ]
        .map(|counter| counter.load(Ordering::SeqCst))
        .into_iter()
        .zip(before)
        .map(|(after, before)| after - before)
        .collect::<Vec<_>>()
        .try_into()
        .expect("four counters");
        self.checked.push(Invariant::D7);
        if sent != 1 || statements != 1 || other != fenced {
            self.wrong.push((
                Invariant::D7,
                format!("gate {seq} took {sent} gate round trips with {statements} statements and {other} other round trips after {fenced} fenced answers"),
            ));
        }
        Ok(match &answer {
            Ok(after) => {
                self.deferred_base = after.deferred_base;
                if self.log && root {
                    self.reread(seq)?;
                }
                if self.log && after.root > 1 {
                    let retained = self.store().retained_below(after.root);
                    self.checked.push(Invariant::D8);
                    if retained > 0 {
                        self.wrong.push((
                            Invariant::D8,
                            format!(
                                "the SQL log kept {retained} retired gate/chunk rows below root {} after gate {seq}",
                                after.root
                            ),
                        ));
                    }
                }
                Appended::Durable
            }
            Err(gatelog::GateError::Fenced { .. }) => {
                self.deferred_base = 0;
                Appended::Fenced
            }
            Err(gatelog::GateError::Uncertain) => {
                self.uncertain = Some((attempted, head));
                self.resolved += 1;
                Appended::Uncertain
            }
            Err(gatelog::GateError::Backend(error)) => {
                panic!("the SQL gate store refused gate {seq}: {error:?}")
            }
        })
    }

    fn head(&mut self) -> Result<Option<Head>, Crashed> {
        let tip = self
            .lend(async |gates, session| gates.tip(session).await)?
            .expect("the sim Postgres reads its head");
        if let Some((sent, before)) = self.uncertain.take()
            && let Some(tip) = tip
        {
            self.deferred_base = match gatelog::resolve(&sent, before, tip) {
                gatelog::Resolution::Committed(after) => after.deferred_base,
                gatelog::Resolution::Retry => before.deferred_base,
                gatelog::Resolution::Fenced(_) => 0,
            };
        }
        Ok(tip.map(|tip| Head {
            epoch: tip.head.epoch,
            last: tip.head.last,
            root: tip.head.root,
        }))
    }

    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed> {
        let mut gates = Vec::new();
        let head = self.lend(async |store, session| {
            let mut collect = Collect(&mut gates);
            store.live(session, &mut collect).await
        })?;
        let head = head.expect("the sim Postgres reads the live gates");
        self.deferred_base = head.deferred_base;
        for (seq, bytes) in &gates {
            sink(*seq, bytes);
        }
        Ok(Head {
            epoch: head.epoch,
            last: head.last,
            root: head.root,
        })
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed> {
        self.store().chunk(hash)
    }

    fn crash(&mut self) {
        self.store().crash();
        self.deferred_base = 0;
        self.uncertain = None;
    }

    fn arm(&mut self, at: Option<u64>) {
        self.store().arm(at);
    }

    fn fault(&mut self, at: u64, fault: Fault) {
        self.store().fault(at, fault);
    }

    fn audit(&mut self) -> Audit {
        self.store().audit()
    }

    fn meter(&self) -> StoreMeter {
        self.store
            .as_ref()
            .expect("the store is home between statements")
            .meter()
    }

    fn fork(&self) -> Box<dyn Store> {
        self.store
            .as_ref()
            .expect("the store is home between statements")
            .fork()
    }

    fn disk(&mut self) -> &mut Disk {
        self.store().disk()
    }
}

struct Collect<'g>(&'g mut Vec<(u64, Vec<u8>)>);

impl gatelog::LiveSink for Collect<'_> {
    fn head(&mut self, _head: gatelog::Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.0.push((seq, record.to_vec()));
        Ok(())
    }
}

pub fn drive(run: &mut Run, workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Sql(*mutation)))
        .map_or(gatelog::sim::Mutation::None, Mutation::crate_mutation);
    let mut store = RealSql::open(run.seed, run.args.mutation);
    gatelog::sim::mutate(mutation);
    run.checked(Invariant::D1);
    if !store.gates.keeps_snapshots() {
        run.fail(
            Invariant::D1,
            format!(
                "an append-only log SQL gate store keeps no fold snapshots while every writer writes {} {}",
                gatelog::formats::SNAPSHOT_FAMILY,
                gatelog::formats::SNAPSHOT_VERSION
            ),
        );
    }
    real_core::drive_on(run, workload, &mut store, mutation);
    for invariant in std::mem::take(&mut store.checked) {
        run.checked(invariant);
    }
    for (invariant, message) in std::mem::take(&mut store.wrong) {
        run.fail(invariant, message);
    }
    run.count("sql_gates", store.appends);
    run.count("sql_probes", store.probes);
    run.count("sql_uncertain", store.resolved);
    run.count("sql_binary", u64::from(store.binary));
    run.count("sql_log", u64::from(store.log));
    run.count(
        "sql_other_statements",
        store.host.calls.other.load(Ordering::SeqCst),
    );
}
