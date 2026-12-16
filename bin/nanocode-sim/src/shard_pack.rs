use std::{
    num::NonZeroU64,
    ops::Range,
    process::ExitCode,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement,
    StoreError, StoreFuture,
};
use nanocode_gatelog::{
    self as gatelog, AtRisk, Block, ChunkKey, ChunkRow, ChunkSink, Codec, Content, Dictionary,
    Encoded, Entry, GateError, GateStore, Hash, Head, InputClass, Kind, LEVEL_MAX, LEVEL_MIN,
    Level, LiveSink, Outcome, PackStore, Session, ShardGates, ShardPolicy, Status,
    ThinkingRetention, Tip, chunk_body, decode, encode, sections, pack_chunks,
    put_var,
};
use nanocode_gates::{GateSession, Policy, Window};
use nanocode_sync::{Atom, OrdMap, Slot, block_on};
use rusqlite::{Connection, params_from_iter, types::Value};

use crate::rng::{FNV_OFFSET, Rng, fnv};

const PACK_MUTATION_NONE: u8 = 0;
const PACK_MUTATION_SKIP_COMPRESS: u8 = 1;
const PACK_MUTATION_CORRUPT_GATE: u8 = 2;
const PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR: u8 = 3;
const PACK_MUTATION_SNAPSHOT_DROPPED: u8 = 4;

const DISK_BYTES_PER_TURN_MAX: u64 = 200;
const REALISTIC_SEED_TURNS: u64 = 160;
const PACK_BYTES_LARGE: u64 = 256 * 1024;
const TIPS_EVERY: u64 = 16;
const TAIL_GATES: u64 = 5;
const WIDE_RESULT_BYTES: usize = gatelog::WHOLE_MAX + 2 * gatelog::CHUNK_MIN;
const SNAPSHOT_KEY_PREFIX: &[u8] = b"\0nanocode-snapshot\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardPackMutation {
    None,
    PackSkipsCompression,
    PackCorruptsGate,
    LiveAfterIgnoresFloor,
    SnapshotWriteDropped,
}

impl ShardPackMutation {
    const ALL: [Self; 5] = [
        Self::None,
        Self::PackSkipsCompression,
        Self::PackCorruptsGate,
        Self::LiveAfterIgnoresFloor,
        Self::SnapshotWriteDropped,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PackSkipsCompression => "pack_skips_compression",
            Self::PackCorruptsGate => "pack_corrupts_gate",
            Self::LiveAfterIgnoresFloor => "live_after_ignores_floor",
            Self::SnapshotWriteDropped => "snapshot_write_dropped",
        }
    }

    pub fn names() -> String {
        Self::ALL
            .iter()
            .skip(1)
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }

    const fn code(self) -> u8 {
        match self {
            Self::None => PACK_MUTATION_NONE,
            Self::PackSkipsCompression => PACK_MUTATION_SKIP_COMPRESS,
            Self::PackCorruptsGate => PACK_MUTATION_CORRUPT_GATE,
            Self::LiveAfterIgnoresFloor => PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR,
            Self::SnapshotWriteDropped => PACK_MUTATION_SNAPSHOT_DROPPED,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ShardPackStats {
    pub seeds: u64,
    pub gates_packed: u64,
    pub raw_pack_bytes: u64,
    pub compressed_pack_bytes: u64,
    pub bytes_per_turn_max: u64,
    pub live_after_rows_max: u64,
    pub crash_recoveries: u64,
    pub snapshot_checks: u64,
}

impl ShardPackStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.gates_packed += other.gates_packed;
        self.raw_pack_bytes += other.raw_pack_bytes;
        self.compressed_pack_bytes += other.compressed_pack_bytes;
        if other.bytes_per_turn_max > self.bytes_per_turn_max {
            self.bytes_per_turn_max = other.bytes_per_turn_max;
        }
        if other.live_after_rows_max > self.live_after_rows_max {
            self.live_after_rows_max = other.live_after_rows_max;
        }
        self.crash_recoveries += other.crash_recoveries;
        self.snapshot_checks += other.snapshot_checks;
    }
}

struct SqlInner {
    conn: Connection,
    fail_op: Option<&'static str>,
    rows_read: u64,
    bytes_read: u64,
}

struct SqliteHost {
    binary: bool,
    limit: Option<u64>,
    inner: Slot<SqlInner>,
}

impl SqliteHost {
    fn open(binary: bool, limit: Option<u64>) -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|error| error.to_string())?;
        Ok(Self {
            binary,
            limit,
            inner: Slot::new(Some(SqlInner {
                conn,
                fail_op: None,
                rows_read: 0,
                bytes_read: 0,
            })),
        })
    }

    fn with_inner<T>(&self, run: impl FnOnce(&mut SqlInner) -> T) -> T {
        let mut inner = self.inner.take().expect("sqlite host slot is resident");
        let output = run(&mut inner);
        self.inner.put(inner);
        output
    }

    fn set_fail(&self, op: Option<&'static str>) {
        self.with_inner(|inner| inner.fail_op = op);
    }

    fn reset_meters(&self) {
        self.with_inner(|inner| {
            inner.rows_read = 0;
            inner.bytes_read = 0;
        });
    }

    fn meters(&self) -> (u64, u64) {
        self.with_inner(|inner| (inner.rows_read, inner.bytes_read))
    }

    fn corrupt_snapshot_row(&self, session: &Session) -> Result<(), String> {
        let key = [SNAPSHOT_KEY_PREFIX, session.id().as_bytes()].concat();
        self.with_inner(|inner| {
            let mut body: Vec<u8> = inner
                .conn
                .query_row(
                    "SELECT body FROM mws_template WHERE digest = ?1",
                    [key.as_slice()],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())?;
            if let Some(last) = body.last_mut() {
                *last ^= 0xFF;
            }
            inner
                .conn
                .execute(
                    "UPDATE mws_template SET body = ?1 WHERE digest = ?2",
                    rusqlite::params![body, key],
                )
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }

    fn exec_stream(
        &self,
        access: SqlAccess,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
        sink: &mut dyn SqlSink,
    ) -> Result<(), StoreError> {
        let binary = self.binary;
        let is_write = matches!(access, SqlAccess::Write | SqlAccess::Schema);
        self.with_inner(|inner| {
            if inner.fail_op == Some(operation) {
                inner.fail_op = None;
                return Err(StoreError::Backend(format!(
                    "injected sqlite fault on {operation}"
                )));
            }
            if is_write {
                inner
                    .conn
                    .execute_batch("BEGIN IMMEDIATE")
                    .map_err(|error| StoreError::Backend(error.to_string()))?;
            }
            let outcome = (|| -> Result<(), StoreError> {
                for (index, query) in statements.iter().enumerate() {
                    let bound: Vec<Value> = query
                        .params
                        .iter()
                        .map(|param| match param {
                            SqlParam::Int(value) => Value::Integer(*value),
                            SqlParam::Text(text) => Value::Text((*text).to_owned()),
                            SqlParam::Bytes(bytes) => {
                                if binary {
                                    Value::Blob((*bytes).to_vec())
                                } else {
                                    let mut hex = String::with_capacity(bytes.len() * 2);
                                    for byte in *bytes {
                                        let _ = std::fmt::Write::write_fmt(
                                            &mut hex,
                                            format_args!("{byte:02X}"),
                                        );
                                    }
                                    Value::Text(hex)
                                }
                            }
                            SqlParam::BytesArray(_) => Value::Null,
                        })
                        .collect();
                    let mut stmt = inner
                        .conn
                        .prepare(query.sql)
                        .map_err(|error| StoreError::Backend(format!("{operation}: {error}")))?;
                    let col_count = stmt.column_count();
                    if col_count == 0 {
                        stmt.execute(params_from_iter(bound.iter()))
                            .map_err(|error| {
                                StoreError::Backend(format!("{operation}: {error}"))
                            })?;
                        continue;
                    }
                    let mut rows = stmt
                        .query(params_from_iter(bound.iter()))
                        .map_err(|error| StoreError::Backend(format!("{operation}: {error}")))?;
                    while let Some(row) = rows
                        .next()
                        .map_err(|error| StoreError::Backend(format!("{operation}: {error}")))?
                    {
                        inner.rows_read += 1;
                        let mut owned: Vec<Option<Vec<u8>>> = Vec::with_capacity(col_count);
                        for col in 0..col_count {
                            let val = row.get_ref(col).map_err(|error| {
                                StoreError::Backend(format!("{operation}: {error}"))
                            })?;
                            let bytes = match val {
                                rusqlite::types::ValueRef::Null => None,
                                rusqlite::types::ValueRef::Integer(value) => {
                                    Some(value.to_string().into_bytes())
                                }
                                rusqlite::types::ValueRef::Real(value) => {
                                    Some(value.to_string().into_bytes())
                                }
                                rusqlite::types::ValueRef::Text(text) => Some(text.to_vec()),
                                rusqlite::types::ValueRef::Blob(blob) => Some(blob.to_vec()),
                            };
                            if let Some(ref slice) = bytes {
                                inner.bytes_read += slice.len() as u64;
                            }
                            owned.push(bytes);
                        }
                        let refs: Vec<Option<&[u8]>> =
                            owned.iter().map(|cell| cell.as_deref()).collect();
                        sink.row(index, &refs)?;
                    }
                }
                Ok(())
            })();
            if is_write {
                let end_sql = if outcome.is_ok() {
                    "COMMIT"
                } else {
                    "ROLLBACK"
                };
                if let Err(error) = inner.conn.execute_batch(end_sql)
                    && outcome.is_ok()
                {
                    return Err(StoreError::Backend(error.to_string()));
                }
            }
            outcome
        })
    }
}

impl Sql for SqliteHost {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            let queries: Vec<SqlQuery<'_>> = statements
                .iter()
                .map(|stmt| SqlQuery {
                    sql: stmt.sql,
                    params: stmt.params.iter().map(|p| SqlParam::Text(p)).collect(),
                })
                .collect();
            let mut results: Vec<Vec<SqlRow>> = vec![Vec::new(); statements.len()];
            let mut sink = |index: usize, columns: &[Option<&[u8]>]| {
                let row: SqlRow = columns
                    .iter()
                    .map(|col| {
                        col.map(|bytes| {
                            String::from_utf8(bytes.to_vec()).unwrap_or_else(|_| String::new())
                        })
                    })
                    .collect();
                results[index].push(row);
                Ok(())
            };
            self.exec_stream(SqlAccess::Write, operation, &queries, &mut sink)?;
            Ok(results)
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn row_bytes_max(&self) -> Option<u64> {
        self.limit
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::Sqlite
    }

    fn binary_rows(&self) -> bool {
        self.binary
    }

    fn stream<'a>(
        &'a self,
        access: SqlAccess,
        _settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move { self.exec_stream(access, operation, statements, sink) })
    }
}

#[derive(Clone, Default)]
struct PackObjects {
    packs: OrdMap<String, Arc<[u8]>>,
    fail_put: Option<u64>,
    rewritten: Vec<String>,
    reads: u64,
    bytes_read: u64,
}

struct MeteredPacks {
    objects: Atom<PackObjects>,
}

impl MeteredPacks {
    fn new() -> Self {
        Self {
            objects: Atom::new(PackObjects::default()),
        }
    }

    fn total_bytes(&self) -> u64 {
        self.objects
            .read(|objects| objects.packs.values().map(|bytes| bytes.len() as u64).sum())
    }

    fn reset_reads(&self) {
        self.objects.update(|objects| {
            objects.reads = 0;
            objects.bytes_read = 0;
        });
    }

    fn read_stats(&self) -> (u64, u64) {
        self.objects
            .read(|objects| (objects.reads, objects.bytes_read))
    }

    fn set_fail_put(&self, at: Option<u64>) {
        self.objects.update(|objects| objects.fail_put = at);
    }

    fn take_rewritten(&self) -> Vec<String> {
        self.objects
            .update(|objects| std::mem::take(&mut objects.rewritten))
    }
}

impl PackStore for MeteredPacks {
    fn put<'a>(
        &'a self,
        name: &'a str,
        bytes: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.objects.update(|objects| {
                match objects.fail_put {
                    Some(0) => {
                        objects.fail_put = None;
                        return Err(StoreError::Backend(format!(
                            "injected pack put failure for {name}"
                        )));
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
            self.objects.update(|objects| {
                objects.reads += 1;
                objects.bytes_read += length;
            });
            found.ok_or_else(|| {
                StoreError::Backend(format!("pack store missing {name} [{at}, +{length})"))
            })
        })
    }

    fn delete<'a>(&'a self, name: &'a str) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.objects.update(|objects| {
                objects.packs.remove(name);
            });
            Ok(())
        })
    }
}

struct AutoFlushShard {
    shard: Arc<ShardGates<SqliteHost>>,
}

impl AutoFlushShard {
    async fn append_flushed(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
    ) -> Result<Head, GateError> {
        let mut append = self.shard.append(session, head, gate);
        if let Poll::Ready(done) = append
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return done;
        }
        self.shard.flush().await.map_err(GateError::Backend)?;
        append.await
    }
}

impl GateStore for AutoFlushShard {
    fn keeps_snapshots(&self) -> bool {
        self.shard.keeps_snapshots()
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.put_snapshot(session, body)
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.shard.snapshot(session)
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: nanocode_gatelog::SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.shard.put_snapshot_rows(session, write)
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn nanocode_gatelog::SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.snapshot_rows(session, sink)
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.shard.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.shard.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(self.append_flushed(session, head, gate))
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.shard.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.shard.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.put_template(digest, body)
    }
}

struct GateCollect {
    head: Option<Head>,
    gates: Vec<(u64, Vec<u8>)>,
}

impl GateCollect {
    fn new() -> Self {
        Self {
            head: None,
            gates: Vec::new(),
        }
    }
}

impl LiveSink for GateCollect {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.head = Some(head);
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates.push((seq, record.to_vec()));
        Ok(())
    }
}

struct ChunkCollect(Vec<(ChunkKey, Vec<u8>)>);

impl ChunkSink for ChunkCollect {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push((key, body.to_vec()));
        Ok(())
    }
}

fn client_id(seed: u64, turn: u64, salt: u64) -> [u8; gatelog::ID_BYTES] {
    let mut id = [0_u8; gatelog::ID_BYTES];
    let hi = fnv(FNV_OFFSET, &seed.to_le_bytes());
    let lo = fnv(hi, &turn.to_le_bytes());
    let mixed = fnv(lo, &salt.to_le_bytes());
    id[..8].copy_from_slice(&lo.to_le_bytes());
    id[8..].copy_from_slice(&mixed.to_le_bytes());
    id
}

fn realistic_turn_gate(
    session_key: u64,
    seed: u64,
    seq: u64,
    turn: u64,
    codec: Codec,
    with_wide_chunk: bool,
) -> Result<(Encoded, Vec<(Hash, Vec<u8>)>), String> {
    let paths = [
        "crates/core/gatelog/src/shard.rs",
        "crates/core/gatelog/src/wire.rs",
        "crates/core/gatelog/src/dictionary.rs",
        "crates/core/gatelog/src/content.rs",
        "crates/core/gatelog/src/live.rs",
        "crates/core/gatelog/src/gate.rs",
        "crates/core/gatelog/src/sql.rs",
        "crates/core/gatelog/src/sqlite.rs",
        "crates/runtime/gates/src/writer.rs",
        "crates/runtime/gates/src/facts.rs",
        "crates/runtime/agent/src/lib.rs",
        "crates/integrations/store-sqlite/src/lib.rs",
        "bin/nanocode-sim/src/shard_pack.rs",
    ];
    let verbs = [
        "inspect", "verify", "measure", "refactor", "optimize", "trace", "audit", "profile",
        "bench", "validate", "compact", "replay", "recover", "stream", "encode", "decode",
    ];
    let topics = [
        "cold segment pack",
        "zstd dictionary window",
        "snapshot upsert",
        "recursive CTE walk",
        "chunk boundary hash",
        "index seek range",
        "spill crash recovery",
        "fence epoch check",
        "durable tip offset",
        "wire varint header",
        "group block table",
        "checksum trailer",
    ];
    let mut rng = Rng::derive(
        seed ^ turn.wrapping_mul(0x9E37_79B9_7F4A_7C15),
        "turn_payload",
    );
    let path = paths[rng.pick(paths.len())];
    let verb = verbs[rng.pick(verbs.len())];
    let topic = topics[rng.pick(topics.len())];
    let line_start = rng.range(10, 2200);
    let line_count = rng.range(20, 180);
    let token = rng.draw();
    let detail_a = topics[rng.pick(topics.len())];
    let detail_b = verbs[rng.pick(verbs.len())];
    let mut entries = vec![
        Entry::Input {
            class: InputClass::Prompt,
            id: client_id(seed, turn, 1),
            content: Content::Inline(
                format!(
                    "{{\"role\":\"user\",\"turn\":{turn},\"path\":\"{path}\",\"message\":\"Please {verb} {topic} in {path} around line {line_start} and {detail_b} {detail_a} (ref {:08x})\"}}",
                    token as u32
                )
                .into_bytes(),
            ),
        },
        Entry::Output {
            call: 0,
            blocks: vec![
                Block::Text(format!(
                    "Will {verb} {path}:{line_start}..{} for turn {turn}: checking {topic} and {detail_a} invariant {:06x}.",
                    line_start + line_count,
                    (token >> 32) as u32 & 0x00ff_ffff
                )),
                Block::ToolUse {
                    id: format!("toolu_{turn:05}_0"),
                    tool: rng.below(8),
                    input: format!(
                        "{{\"path\":\"{path}\",\"offset\":{line_start},\"limit\":{line_count},\"pattern\":\"{topic}\"}}"
                    )
                    .into_bytes(),
                },
            ],
        },
    ];
    let mut chunk_rows = Vec::new();
    let mut raw_chunks = Vec::new();
    if with_wide_chunk {
        let mut wide = Vec::with_capacity(WIDE_RESULT_BYTES);
        let line = format!(
            "{{\"type\":\"tool_result\",\"path\":\"{path}\",\"status\":\"ok\",\"turn\":{turn},\"output\":\"pub async fn live_after(&self, session: &Session, after: u64) -> Result<Head, StoreError>\"}}\n"
        );
        while wide.len() < WIDE_RESULT_BYTES {
            wide.extend_from_slice(line.as_bytes());
        }
        wide.truncate(WIDE_RESULT_BYTES);
        let mut refs = Vec::new();
        for piece in gatelog::chunks(&wide) {
            let digest = gatelog::hash(piece);
            refs.push(gatelog::ChunkRef {
                hash: digest,
                len: piece.len() as u64,
            });
            chunk_rows.push(ChunkRow {
                hash: digest,
                body: piece.to_vec(),
            });
            raw_chunks.push((digest, piece.to_vec()));
        }
        entries.push(Entry::Result {
            call: 0,
            block: 1,
            status: Status::Ok,
            content: Content::Chunks {
                total: wide.len() as u64,
                chunks: refs,
            },
        });
    } else {
        let hits = rng.range(1, 24);
        let elapsed_ms = rng.range(2, 480);
        entries.push(Entry::Result {
            call: 0,
            block: 1,
            status: Status::Ok,
            content: Content::Inline(
                format!(
                    "{{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_{turn:05}_0\",\"status\":\"ok\",\"exit_code\":0,\"path\":\"{path}\",\"hits\":{hits},\"elapsed_ms\":{elapsed_ms},\"snippet\":\"fn {verb}_{detail_b}(at={line_start}, len={line_count}) -> Result<Head, StoreError> // {detail_a}\"}}"
                )
                .into_bytes(),
            ),
        });
    }
    entries.push(Entry::Output {
        call: 1,
        blocks: vec![Block::Text(format!(
            "Turn {turn}: verified {topic} at {path}:{line_start} ({detail_a} settled cleanly)."
        ))],
    });
    entries.push(Entry::Close(Outcome::Completed));
    let header = gatelog::Header {
        kind: Kind::Reply,
        epoch: 1,
        seq,
        turn,
    };
    let encoded = encode(session_key, header, &entries, chunk_rows, codec)
        .map_err(|error| format!("encode gate {seq} failed: {error}"))?;
    Ok((encoded, raw_chunks))
}

fn legacy_v2_slice(frames: &[(u64, &[u8], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (seq, gate, chunks) in frames {
        put_var(&mut out, *seq);
        put_var(&mut out, gate.len() as u64);
        out.extend_from_slice(gate);
        put_var(&mut out, chunks.len() as u64);
        out.extend_from_slice(chunks);
    }
    out
}

async fn append_batch(
    shard: &ShardGates<SqliteHost>,
    items: &[(&Session, Head, &Encoded)],
) -> Result<Vec<Head>, String> {
    let mut futures = Vec::with_capacity(items.len());
    for (session, head, gate) in items {
        futures.push(shard.append(session, *head, gate));
    }
    let mut heads = Vec::with_capacity(items.len());
    let mut pending = Vec::new();
    for mut fut in futures {
        if let Poll::Ready(res) = fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            heads.push(res.map_err(|error| format!("append failed: {error:?}"))?);
        } else {
            pending.push(fut);
        }
    }
    if !pending.is_empty() {
        shard
            .flush()
            .await
            .map_err(|error| format!("flush failed: {error:?}"))?;
        for fut in pending {
            heads.push(
                fut.await
                    .map_err(|error| format!("append await failed: {error:?}"))?,
            );
        }
    }
    Ok(heads)
}

fn run_seed(seed: u64, mutation: ShardPackMutation) -> (u64, Option<String>, ShardPackStats) {
    ShardGates::<()>::set_pack_mutation(mutation.code());
    let outcome = run_seed_inner(seed);
    ShardGates::<()>::set_pack_mutation(PACK_MUTATION_NONE);
    outcome
}

fn run_seed_inner(seed: u64) -> (u64, Option<String>, ShardPackStats) {
    let mut stats = ShardPackStats {
        seeds: 1,
        ..ShardPackStats::default()
    };
    let mut rng = Rng::derive(seed, "shard_pack");
    let binary = rng.below(2) == 0;
    let level = Level::new(if rng.below(2) == 0 {
        LEVEL_MAX
    } else {
        LEVEL_MIN
    })
    .expect("valid level");
    let dict = if rng.below(3) == 0 {
        Dictionary::NONE
    } else {
        Dictionary::GATELOG_V1
    };
    let codec = Codec::Zstd {
        level,
        dictionary: dict,
    };

    let result: Result<u64, String> = block_on(async {
        let host = Arc::new(SqliteHost::open(binary, Some(2 * 1024 * 1024))?);
        let packs = Arc::new(MeteredPacks::new());
        let policy = ShardPolicy {
            tips_every: NonZeroU64::new(TIPS_EVERY).expect("positive tips_every"),
        };
        let shard = Arc::new(
            ShardGates::open(
                Arc::clone(&host),
                Arc::clone(&packs) as Arc<dyn PackStore>,
                policy,
                1,
            )
            .await
            .map_err(|error| format!("open shard failed: {error:?}"))?,
        );

        if !shard.keeps_snapshots() {
            return Err("ShardGates::keeps_snapshots() must be true".to_owned());
        }

        let main_session = Session::new(format!("main-{seed}"));
        let peer_a = Session::new(format!("peer-a-{seed}"));
        let peer_b = Session::new(format!("peer-b-{seed}"));
        let peer_c = Session::new(format!("peer-c-{seed}"));

        let mut main_head = shard
            .claim(&main_session)
            .await
            .map_err(|error| format!("claim main failed: {error:?}"))?;
        let mut peer_heads = [
            shard
                .claim(&peer_a)
                .await
                .map_err(|error| format!("claim peer_a failed: {error:?}"))?,
            shard
                .claim(&peer_b)
                .await
                .map_err(|error| format!("claim peer_b failed: {error:?}"))?,
            shard
                .claim(&peer_c)
                .await
                .map_err(|error| format!("claim peer_c failed: {error:?}"))?,
        ];

        let mut expected_main: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut expected_chunks: Vec<(ChunkKey, Vec<u8>)> = Vec::new();
        let mut expected_peers: [Vec<(u64, Vec<u8>)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        let mut raw_main_bytes = 0_u64;

        let cold_turns = REALISTIC_SEED_TURNS;
        for turn in 0..cold_turns {
            let seq = main_head.next();
            let wide = turn == 17 || turn == 91;
            let (gate, chunks) =
                realistic_turn_gate(main_session.key(), seed, seq, turn, codec, wide)?;
            raw_main_bytes += gate.bytes.len() as u64 + pack_chunks(&gate.chunks).len() as u64;
            for (ord, (digest, plain)) in chunks.into_iter().enumerate() {
                expected_chunks.push((
                    ChunkKey {
                        seq,
                        ord: ord as u32,
                        hash: digest,
                    },
                    plain,
                ));
            }
            expected_main.push((seq, gate.bytes.clone()));
            let new_heads = append_batch(&shard, &[(&main_session, main_head, &gate)]).await?;
            main_head = new_heads[0];

            if turn < 6 {
                let mut peer_gates = Vec::with_capacity(3);
                for idx in 0..3 {
                    let p_session = [&peer_a, &peer_b, &peer_c][idx];
                    let p_codec = if idx == 2 { Codec::Plain } else { codec };
                    let p_seq = peer_heads[idx].next();
                    let (p_gate, _) = realistic_turn_gate(
                        p_session.key(),
                        seed.wrapping_add(idx as u64 + 1),
                        p_seq,
                        turn,
                        p_codec,
                        false,
                    )?;
                    expected_peers[idx].push((p_seq, p_gate.bytes.clone()));
                    peer_gates.push(p_gate);
                }
                let batch = [
                    (&peer_a, peer_heads[0], &peer_gates[0]),
                    (&peer_b, peer_heads[1], &peer_gates[1]),
                    (&peer_c, peer_heads[2], &peer_gates[2]),
                ];
                let landed = append_batch(&shard, &batch).await?;
                for idx in 0..3 {
                    peer_heads[idx] = landed[idx];
                }
            }
        }

        shard
            .roll(2)
            .await
            .map_err(|error| format!("roll failed: {error:?}"))?;

        let hot_turns = 8_u64;
        for extra in 0..hot_turns {
            let turn = cold_turns + extra;
            let seq = main_head.next();
            let (gate, _) = realistic_turn_gate(main_session.key(), seed, seq, turn, codec, false)?;
            expected_main.push((seq, gate.bytes.clone()));
            let landed = append_batch(&shard, &[(&main_session, main_head, &gate)]).await?;
            main_head = landed[0];
        }

        packs.set_fail_put(Some(0));
        let first_attempt = shard
            .spill(1, NonZeroU64::new(PACK_BYTES_LARGE).expect("nonzero"))
            .await;
        if first_attempt.is_ok() {
            return Err("injected pack put fault was ignored during spill".to_owned());
        }
        packs.set_fail_put(None);
        stats.crash_recoveries += 1;

        host.set_fail(Some("mws_shard_spill"));
        let second_attempt = shard
            .spill(1, NonZeroU64::new(PACK_BYTES_LARGE).expect("nonzero"))
            .await;
        if second_attempt.is_ok() {
            return Err("injected sqlite fault was ignored during spill commit".to_owned());
        }
        host.set_fail(None);
        stats.crash_recoveries += 1;

        let reopened = Arc::new(
            ShardGates::open(
                Arc::clone(&host),
                Arc::clone(&packs) as Arc<dyn PackStore>,
                policy,
                3,
            )
            .await
            .map_err(|error| format!("reopen after spill crash failed: {error:?}"))?,
        );
        let spilled = reopened
            .spill(1, NonZeroU64::new(PACK_BYTES_LARGE).expect("nonzero"))
            .await
            .map_err(|error| format!("spill retry failed: {error:?}"))?;

        let rewritten = packs.take_rewritten();
        if !rewritten.is_empty() {
            return Err(format!(
                "spill retry rewrote packs {rewritten:?} with non-deterministic bytes"
            ));
        }

        let pack_bytes_total = packs.total_bytes();
        stats.gates_packed += spilled.frames;
        stats.raw_pack_bytes += raw_main_bytes;
        stats.compressed_pack_bytes += pack_bytes_total;

        let text_only_frames: Vec<(u64, &[u8], &[u8])> = expected_main
            .iter()
            .take(cold_turns as usize)
            .map(|(seq, gate)| (*seq, gate.as_slice(), &[][..]))
            .collect();
        let text_raw_len: u64 = text_only_frames
            .iter()
            .map(|(_, gate, _)| gate.len() as u64)
            .sum();
        let text_packed =
            ShardGates::<()>::pack_cold_slice(main_session.key(), 1, &text_only_frames)
                .map_err(|error| format!("pack_cold_slice failed: {error:?}"))?;
        let text_turns = text_only_frames.len() as u64;
        let bytes_per_turn = text_packed.len() as u64 / text_turns;
        stats.bytes_per_turn_max = bytes_per_turn;
        if bytes_per_turn >= DISK_BYTES_PER_TURN_MAX {
            return Err(format!(
                "cold pack disk ratchet violated: {bytes_per_turn} B/turn >= {DISK_BYTES_PER_TURN_MAX} B/turn (packed={} raw={} turns={text_turns})",
                text_packed.len(),
                text_raw_len
            ));
        }

        let unpacked_direct =
            ShardGates::<()>::unpack_cold_slice(main_session.key(), 1, text_turns, &text_packed)
                .map_err(|error| format!("unpack_cold_slice failed: {error:?}"))?;
        if unpacked_direct.len() != text_only_frames.len() {
            return Err("unpack_cold_slice returned wrong frame count".to_owned());
        }
        for ((seq, gate, _), (u_seq, u_gate, u_chunks)) in
            text_only_frames.iter().zip(&unpacked_direct)
        {
            if seq != u_seq || *gate != u_gate.as_slice() || !u_chunks.is_empty() {
                return Err(format!("pack_cold_slice mismatch at seq {seq}"));
            }
        }

        let legacy_bytes = legacy_v2_slice(&text_only_frames[..4]);
        let unpacked_legacy =
            ShardGates::<()>::unpack_cold_slice(main_session.key(), 1, 4, &legacy_bytes)
                .map_err(|error| format!("legacy v2 unpack failed: {error:?}"))?;
        for ((seq, gate, _), (u_seq, u_gate, _)) in
            text_only_frames[..4].iter().zip(&unpacked_legacy)
        {
            if seq != u_seq || *gate != u_gate.as_slice() {
                return Err(format!("legacy v2 slice mismatch at seq {seq}"));
            }
        }

        let mut collect_main = GateCollect::new();
        let resumed_head = reopened
            .live(&main_session, &mut collect_main)
            .await
            .map_err(|error| format!("live read after spill failed: {error:?}"))?;
        if resumed_head.last != main_head.last || collect_main.gates != expected_main {
            return Err(format!(
                "main session live read mismatch after compressed pack spill: got {} of {} gates",
                collect_main.gates.len(),
                expected_main.len()
            ));
        }
        for (seq, gate_bytes) in &collect_main.gates {
            let decoded = decode(main_session.key(), gate_bytes)
                .map_err(|error| format!("decoded gate {seq} failed checksum/wire: {error}"))?;
            if decoded.header.seq != *seq {
                return Err(format!(
                    "decoded gate header seq {} != {seq}",
                    decoded.header.seq
                ));
            }
        }

        for (idx, peer) in [&peer_a, &peer_b, &peer_c].iter().enumerate() {
            let mut collect = GateCollect::new();
            reopened
                .live(peer, &mut collect)
                .await
                .map_err(|error| format!("peer {idx} live read failed: {error:?}"))?;
            if collect.gates != expected_peers[idx] {
                return Err(format!(
                    "peer {idx} multi-session grouped pack mismatch: got {} vs {}",
                    collect.gates.len(),
                    expected_peers[idx].len()
                ));
            }
        }

        let keys: Vec<ChunkKey> = expected_chunks.iter().map(|(key, _)| *key).collect();
        let mut got_chunks = ChunkCollect(Vec::new());
        reopened
            .chunks(&main_session, &keys, &mut got_chunks)
            .await
            .map_err(|error| format!("chunks read from compressed pack failed: {error:?}"))?;
        if got_chunks.0.len() != expected_chunks.len() {
            return Err(format!(
                "chunk count mismatch: got {} expected {}",
                got_chunks.0.len(),
                expected_chunks.len()
            ));
        }
        for ((key, want_plain), (got_key, stored_body)) in expected_chunks.iter().zip(&got_chunks.0)
        {
            if key != got_key {
                return Err("chunk key order mismatch".to_owned());
            }
            let row = ChunkRow {
                hash: key.hash,
                body: stored_body.clone(),
            };
            let plain = chunk_body(&row, Some(dict.id()))
                .map_err(|error| format!("chunk_body verify failed: {error}"))?;
            if &plain != want_plain {
                return Err(format!("chunk plain bytes mismatch at seq {}", key.seq));
            }
        }

        let snap_v1_plain = format!("{{\"seed\":{seed},\"last\":{},\"v\":1}}", main_head.last);
        let snap_v1_sealed = sections::seal_chunked(
            main_session.key(),
            vec![
                sections::Section::raw(sections::HEAD, snap_v1_plain.as_bytes().to_vec()),
                sections::Section::raw(sections::GATELOG_COLD, Vec::new()),
                sections::Section::raw(sections::GATELOG_INDEX, Vec::new()),
                sections::Section::raw(sections::FOLD_COLD, Vec::new()),
            ],
            &sections::Chunks::default(),
        )
        .map_err(|error| format!("seal_chunked v1 failed: {error}"))?;
        let snap_v1 = snap_v1_sealed.head;
        reopened
            .put_snapshot(&main_session, &snap_v1)
            .await
            .map_err(|error| format!("put_snapshot v1 failed: {error:?}"))?;
        let read_v1 = reopened
            .snapshot(&main_session)
            .await
            .map_err(|error| format!("snapshot read v1 failed: {error:?}"))?
            .ok_or_else(|| "snapshot v1 missing after put_snapshot".to_owned())?;
        if read_v1 != snap_v1 {
            return Err("snapshot v1 bytes mismatch".to_owned());
        }
        let mut asm_v1 = sections::Assembler::new(main_session.key());
        nanocode_gatelog::SnapshotSink::row(&mut asm_v1, &[], &read_v1).map_err(|e| format!("row: {e:?}"))?;
        let assembled_v1 = asm_v1
            .finish()
            .ok_or_else(|| "v8 assembler rejected valid v1 snapshot".to_owned())?;
        let opened_v1 = sections::Sections::open(main_session.key(), &assembled_v1.body, false)
            .map_err(|error| format!("Sections::open v1 failed: {error}"))?
            .raw(sections::HEAD)
            .map_err(|error| format!("section HEAD v1 failed: {error}"))?
            .ok_or_else(|| "HEAD section missing in v1 snapshot".to_owned())?;
        if opened_v1 != snap_v1_plain.as_bytes() {
            return Err("opened v1 plaintext mismatch".to_owned());
        }

        let snap_v2_plain = format!("{{\"seed\":{seed},\"last\":{},\"v\":2}}", main_head.last);
        let snap_v2_sealed = sections::seal_chunked(
            main_session.key(),
            vec![
                sections::Section::raw(sections::HEAD, snap_v2_plain.as_bytes().to_vec()),
                sections::Section::raw(sections::GATELOG_COLD, Vec::new()),
                sections::Section::raw(sections::GATELOG_INDEX, Vec::new()),
                sections::Section::raw(sections::FOLD_COLD, Vec::new()),
            ],
            &sections::Chunks::default(),
        )
        .map_err(|error| format!("seal_chunked v2 failed: {error}"))?;
        let snap_v2 = snap_v2_sealed.head;
        reopened
            .put_snapshot(&main_session, &snap_v2)
            .await
            .map_err(|error| format!("put_snapshot v2 overwrite failed: {error:?}"))?;
        let read_v2 = reopened
            .snapshot(&main_session)
            .await
            .map_err(|error| format!("snapshot read v2 failed: {error:?}"))?
            .ok_or_else(|| "snapshot v2 missing after overwrite".to_owned())?;
        if read_v2 != snap_v2 {
            return Err("snapshot v2 overwrite did not replace v1".to_owned());
        }
        stats.snapshot_checks += 2;

        host.corrupt_snapshot_row(&main_session)?;
        let corrupt = reopened
            .snapshot(&main_session)
            .await
            .map_err(|error| format!("corrupt snapshot read failed: {error:?}"))?
            .ok_or_else(|| "corrupt snapshot disappeared".to_owned())?;
        let mut asm_corrupt = sections::Assembler::new(main_session.key());
        let _ = nanocode_gatelog::SnapshotSink::row(&mut asm_corrupt, &[], &corrupt);
        if asm_corrupt.finish().is_some() {
            return Err("corrupt snapshot was not rejected by v8 checksum".to_owned());
        }
        let store: Arc<dyn GateStore> = Arc::new(AutoFlushShard {
            shard: Arc::clone(&reopened),
        });
        let prev_strict = nanocode_gates::sim::strict_snapshots(nanocode_gates::sim::Strict::Off);
        let gs = GateSession::open(
            store,
            main_session.clone(),
            Policy {
                codec,
                at_risk: AtRisk { max: None },
                seen: Window::Turns(8),
                thinking: ThinkingRetention::Session,
            },
        )
        .await;
        nanocode_gates::sim::strict_snapshots(prev_strict);
        let gs = gs
        .map_err(|error| format!("GateSession fallback after corrupt snapshot failed: {error}"))?;
        if gs.live().map_err(|e| e.to_string())?.head().last != main_head.last {
            return Err("GateSession fallback did not recover full tip".to_owned());
        }
        stats.snapshot_checks += 1;

        host.reset_meters();
        packs.reset_reads();
        let mut at_tip = GateCollect::new();
        reopened
            .live_after(&main_session, main_head.last, &mut at_tip)
            .await
            .map_err(|error| format!("live_after at tip failed: {error:?}"))?;
        let (tip_rows, _) = host.meters();
        let (tip_pack_reads, _) = packs.read_stats();
        if !at_tip.gates.is_empty() || tip_rows > 0 || tip_pack_reads > 0 {
            return Err(format!(
                "live_after at tip read {} gates, {tip_rows} sql rows, {tip_pack_reads} packs",
                at_tip.gates.len()
            ));
        }

        host.reset_meters();
        packs.reset_reads();
        let tail_after = main_head.last - TAIL_GATES;
        let mut tail_collect = GateCollect::new();
        reopened
            .live_after(&main_session, tail_after, &mut tail_collect)
            .await
            .map_err(|error| format!("live_after tail failed: {error:?}"))?;
        let (tail_rows, _) = host.meters();
        let (tail_pack_reads, _) = packs.read_stats();
        stats.live_after_rows_max = tail_rows;
        let want_tail = &expected_main[(expected_main.len() - TAIL_GATES as usize)..];
        if tail_collect.gates != want_tail {
            return Err(format!(
                "live_after(last-{TAIL_GATES}) returned {} gates instead of {TAIL_GATES}",
                tail_collect.gates.len()
            ));
        }
        if tail_pack_reads > 0 || tail_rows > TAIL_GATES {
            return Err(format!(
                "live_after(last-{TAIL_GATES}) violated O(tip): sql_rows={tail_rows} pack_reads={tail_pack_reads}"
            ));
        }

        let cross_after = cold_turns - 3;
        let mut cross_collect = GateCollect::new();
        reopened
            .live_after(&main_session, cross_after, &mut cross_collect)
            .await
            .map_err(|error| format!("live_after crossing pack boundary failed: {error:?}"))?;
        let want_cross = &expected_main[(cross_after as usize)..];
        if cross_collect.gates != want_cross {
            return Err(format!(
                "live_after crossing pack boundary returned {} gates instead of {}",
                cross_collect.gates.len(),
                want_cross.len()
            ));
        }

        let seg_sessions = vec![
            (
                peer_a.key(),
                0,
                expected_peers[0]
                    .iter()
                    .map(|(seq, gate)| (*seq, gate.clone(), Vec::new()))
                    .collect(),
            ),
            (
                peer_b.key(),
                0,
                expected_peers[1]
                    .iter()
                    .map(|(seq, gate)| (*seq, gate.clone(), Vec::new()))
                    .collect(),
            ),
            (
                peer_c.key(),
                0,
                expected_peers[2]
                    .iter()
                    .map(|(seq, gate)| (*seq, gate.clone(), Vec::new()))
                    .collect(),
            ),
        ];
        let (seg_pack, idx_at, idx_len) = ShardGates::<()>::pack_cold_segment(&seg_sessions)
            .map_err(|error| format!("pack_cold_segment failed: {error:?}"))?;
        for (idx, peer) in [&peer_a, &peer_b, &peer_c].iter().enumerate() {
            let unpacked =
                ShardGates::<()>::unpack_cold_segment_slice(&seg_pack, idx_at, idx_len, peer.key())
                    .map_err(|error| {
                        format!("unpack_cold_segment_slice peer {idx} failed: {error:?}")
                    })?;
            let got: Vec<(u64, Vec<u8>)> = unpacked
                .into_iter()
                .map(|(seq, gate, _)| (seq, gate))
                .collect();
            if got != expected_peers[idx] {
                return Err(format!("cold segment slice peer {idx} mismatch"));
            }
        }

        let mut hash = fnv(FNV_OFFSET, &seed.to_le_bytes());
        hash = fnv(hash, &pack_bytes_total.to_le_bytes());
        hash = fnv(hash, &(text_packed.len() as u64).to_le_bytes());
        hash = fnv(hash, &(seg_pack.len() as u64).to_le_bytes());
        Ok(hash)
    });

    match result {
        Ok(digest) => (digest, None, stats),
        Err(error) => (0, Some(error), stats),
    }
}

pub fn judge(
    seed: u64,
    mutation: ShardPackMutation,
    twice: bool,
    verbose: bool,
    totals: &mut ShardPackStats,
) -> Option<String> {
    let (digest, wrong, stats) = run_seed(seed, mutation);
    totals.add(&stats);
    if verbose {
        println!(
            "seed {seed} digest {digest:016x} mutation={} stats={stats:?}",
            mutation.name()
        );
    }
    if wrong.is_some() || !twice {
        return wrong;
    }
    let (second_digest, second_wrong, _) = run_seed(seed, mutation);
    if let Some(error) = second_wrong {
        return Some(error);
    }
    (second_digest != digest)
        .then(|| format!("nondeterminism: digest {digest:016x} then {second_digest:016x}"))
}

pub fn replay(seed: u64, mutation: ShardPackMutation) -> String {
    let mut command = format!("nanocode-sim --scenario shard_pack --seed {seed}");
    if mutation != ShardPackMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: ShardPackMutation,
    totals: &ShardPackStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=shard_pack mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        ShardPackMutation::None if failed == 0 => ExitCode::SUCCESS,
        ShardPackMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}

pub fn bench() -> ExitCode {
    let scales = [1_000_u64, 6_400_u64];
    let level = Level::new(LEVEL_MAX).expect("level 3");
    let zstd_none = Codec::Zstd {
        level,
        dictionary: Dictionary::NONE,
    };
    let zstd_v1 = Codec::Zstd {
        level,
        dictionary: Dictionary::GATELOG_V1,
    };

    println!("SHARD_PACK_BENCH (interleaved before/after, real SQLite + PackStore)");
    for turns in scales {
        let session = Session::new(format!("bench-{turns}"));
        let mut gates_none = Vec::with_capacity(turns as usize);
        let mut gates_v1 = Vec::with_capacity(turns as usize);
        let mut plain_total = 0_u64;
        let mut wire_none_total = 0_u64;
        let mut wire_v1_total = 0_u64;

        for turn in 0..turns {
            let seq = turn + 1;
            let (enc_none, _) = realistic_turn_gate(session.key(), 42, seq, turn, zstd_none, false)
                .expect("encode none");
            let (enc_v1, _) = realistic_turn_gate(session.key(), 42, seq, turn, zstd_v1, false)
                .expect("encode v1");
            plain_total += enc_none.plain as u64;
            wire_none_total += enc_none.bytes.len() as u64;
            wire_v1_total += enc_v1.bytes.len() as u64;
            gates_none.push(enc_none);
            gates_v1.push(enc_v1);
        }

        let raw_pack_bytes = {
            ShardGates::<()>::set_pack_mutation(PACK_MUTATION_SKIP_COMPRESS);
            let refs: Vec<(u64, &[u8], &[u8])> = gates_none
                .iter()
                .map(|gate| (gate.header.seq, gate.bytes.as_slice(), &[][..]))
                .collect();
            let raw =
                ShardGates::<()>::pack_cold_slice(session.key(), 1, &refs).expect("raw v2 pack");
            ShardGates::<()>::set_pack_mutation(PACK_MUTATION_NONE);
            raw.len() as u64
        };

        let compressed_from_none_bytes = {
            let refs: Vec<(u64, &[u8], &[u8])> = gates_none
                .iter()
                .map(|gate| (gate.header.seq, gate.bytes.as_slice(), &[][..]))
                .collect();
            ShardGates::<()>::pack_cold_slice(session.key(), 1, &refs)
                .expect("compressed pack from none")
                .len() as u64
        };

        let compressed_from_v1_bytes = {
            let refs: Vec<(u64, &[u8], &[u8])> = gates_v1
                .iter()
                .map(|gate| (gate.header.seq, gate.bytes.as_slice(), &[][..]))
                .collect();
            ShardGates::<()>::pack_cold_slice(session.key(), 1, &refs)
                .expect("compressed pack from v1")
                .len() as u64
        };

        let (
            v2_resume_bytes,
            v2_resume_us,
            full_resume_bytes,
            full_resume_us,
            tip_resume_bytes,
            tip_resume_us,
            snap_bytes,
        ) = block_on(async {
            let v2_host = Arc::new(SqliteHost::open(true, None).expect("sqlite v2"));
            let v2_packs = Arc::new(MeteredPacks::new());
            let policy = ShardPolicy {
                tips_every: NonZeroU64::new(64).expect("tips_every"),
            };
            let v2_shard = ShardGates::open(
                Arc::clone(&v2_host),
                Arc::clone(&v2_packs) as Arc<dyn PackStore>,
                policy,
                1,
            )
            .await
            .expect("open v2");
            let mut v2_head = v2_shard.claim(&session).await.expect("claim v2");
            let split_at = turns - TAIL_GATES;
            for gate in &gates_none[..split_at as usize] {
                v2_head = append_batch(&v2_shard, &[(&session, v2_head, gate)])
                    .await
                    .expect("append v2 cold")[0];
            }
            v2_shard.roll(2).await.expect("roll v2");
            for gate in &gates_none[split_at as usize..] {
                v2_head = append_batch(&v2_shard, &[(&session, v2_head, gate)])
                    .await
                    .expect("append v2 hot")[0];
            }
            ShardGates::<()>::set_pack_mutation(PACK_MUTATION_SKIP_COMPRESS);
            v2_shard
                .spill(1, NonZeroU64::new(PACK_BYTES_LARGE).expect("pack_bytes"))
                .await
                .expect("spill v2");
            ShardGates::<()>::set_pack_mutation(PACK_MUTATION_NONE);
            let v2_reopened = ShardGates::open(
                Arc::clone(&v2_host),
                Arc::clone(&v2_packs) as Arc<dyn PackStore>,
                policy,
                3,
            )
            .await
            .expect("reopen v2");
            v2_host.reset_meters();
            v2_packs.reset_reads();
            let tv2 = std::time::Instant::now();
            let mut v2_all = GateCollect::new();
            v2_reopened
                .live(&session, &mut v2_all)
                .await
                .expect("live v2");
            let v2_us = tv2.elapsed().as_micros() as u64;
            let (_, v2_sql_bytes) = v2_host.meters();
            let (_, v2_pack_bytes) = v2_packs.read_stats();
            assert_eq!(v2_all.gates.len() as u64, turns);

            let host = Arc::new(SqliteHost::open(true, None).expect("sqlite"));
            let packs = Arc::new(MeteredPacks::new());
            let shard = ShardGates::open(
                Arc::clone(&host),
                Arc::clone(&packs) as Arc<dyn PackStore>,
                policy,
                1,
            )
            .await
            .expect("open");
            let mut head = shard.claim(&session).await.expect("claim");
            for gate in &gates_v1[..split_at as usize] {
                head = append_batch(&shard, &[(&session, head, gate)])
                    .await
                    .expect("append cold")[0];
            }
            shard.roll(2).await.expect("roll");
            for gate in &gates_v1[split_at as usize..] {
                head = append_batch(&shard, &[(&session, head, gate)])
                    .await
                    .expect("append hot")[0];
            }
            shard
                .spill(1, NonZeroU64::new(PACK_BYTES_LARGE).expect("pack_bytes"))
                .await
                .expect("spill");
            let snap_plain = format!(
                "{{\"session\":\"bench-{turns}\",\"last\":{},\"root\":1,\"summary\":\"settled {} turns\"}}",
                turns - TAIL_GATES,
                turns - TAIL_GATES
            );
            let snap_sealed = sections::seal_chunked(
                session.key(),
                vec![
                sections::Section::raw(sections::HEAD, snap_plain.as_bytes().to_vec()),
                sections::Section::raw(sections::GATELOG_COLD, Vec::new()),
                sections::Section::raw(sections::GATELOG_INDEX, Vec::new()),
                sections::Section::raw(sections::FOLD_COLD, Vec::new()),
            ],
                &sections::Chunks::default(),
            )
            .expect("seal bench snapshot")
            .head;
            shard
                .put_snapshot(&session, &snap_sealed)
                .await
                .expect("put bench snapshot");

            let reopened_full = ShardGates::open(
                Arc::clone(&host),
                Arc::clone(&packs) as Arc<dyn PackStore>,
                policy,
                3,
            )
            .await
            .expect("reopen full");
            host.reset_meters();
            packs.reset_reads();
            let t0 = std::time::Instant::now();
            let mut all = GateCollect::new();
            reopened_full
                .live(&session, &mut all)
                .await
                .expect("live full");
            let full_us = t0.elapsed().as_micros() as u64;
            let (_, sql_full_bytes) = host.meters();
            let (_, pack_full_bytes) = packs.read_stats();
            assert_eq!(all.gates.len() as u64, turns);

            let reopened_tip = ShardGates::open(
                Arc::clone(&host),
                Arc::clone(&packs) as Arc<dyn PackStore>,
                policy,
                4,
            )
            .await
            .expect("reopen tip");
            host.reset_meters();
            packs.reset_reads();
            let t1 = std::time::Instant::now();
            let snap_read = reopened_tip
                .snapshot(&session)
                .await
                .expect("read snap")
                .expect("snap present");
            let mut asm = sections::Assembler::new(session.key());
            nanocode_gatelog::SnapshotSink::row(&mut asm, &[], &snap_read).expect("row");
            let assembled = asm.finish().expect("assemble bench snap");
            let _ = sections::Sections::open(session.key(), &assembled.body, false).expect("open snap");
            let mut tail = GateCollect::new();
            reopened_tip
                .live_after(&session, turns - TAIL_GATES, &mut tail)
                .await
                .expect("live_after tip");
            let tip_us = t1.elapsed().as_micros() as u64;
            let (_, sql_tip_bytes) = host.meters();
            let (_, pack_tip_bytes) = packs.read_stats();
            assert_eq!(tail.gates.len() as u64, TAIL_GATES);

            (
                v2_sql_bytes + v2_pack_bytes,
                v2_us,
                sql_full_bytes + pack_full_bytes,
                full_us,
                sql_tip_bytes + pack_tip_bytes,
                tip_us,
                snap_read.len() as u64,
            )
        });

        let ratio_none = raw_pack_bytes as f64 / compressed_from_none_bytes as f64;
        let ratio_v1 = raw_pack_bytes as f64 / compressed_from_v1_bytes as f64;
        let ratio_plain = plain_total as f64 / compressed_from_v1_bytes as f64;
        println!(
            "TURNS={turns} plain={}B ({:.1}B/t) wire_none={}B ({:.1}B/t) wire_v1={}B ({:.1}B/t) | pack_before={}B ({:.1}B/t) pack_after_from_none={}B ({:.1}B/t, {:.2}x) pack_after_from_v1={}B ({:.1}B/t, {:.2}x vs v2, {:.2}x vs plain) | resume_v2_before={}B ({:.2}ms) resume_packed_full={}B ({:.2}ms) resume_snap_tip5={}B (snap={}B, {:.2}ms, {:.1}x fewer bytes vs v2)",
            plain_total,
            plain_total as f64 / turns as f64,
            wire_none_total,
            wire_none_total as f64 / turns as f64,
            wire_v1_total,
            wire_v1_total as f64 / turns as f64,
            raw_pack_bytes,
            raw_pack_bytes as f64 / turns as f64,
            compressed_from_none_bytes,
            compressed_from_none_bytes as f64 / turns as f64,
            ratio_none,
            compressed_from_v1_bytes,
            compressed_from_v1_bytes as f64 / turns as f64,
            ratio_v1,
            ratio_plain,
            v2_resume_bytes,
            v2_resume_us as f64 / 1_000.0,
            full_resume_bytes,
            full_resume_us as f64 / 1_000.0,
            tip_resume_bytes,
            snap_bytes,
            tip_resume_us as f64 / 1_000.0,
            v2_resume_bytes as f64 / tip_resume_bytes.max(1) as f64,
        );
    }

    ExitCode::SUCCESS
}
