use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(not(nanocode_gates_only))]
use std::sync::atomic::AtomicU8;

use nanocode_durability_core::{
    Migration, Schema, Sql, SqlDialect, StoreError, StoreFuture, migrate_format,
};
#[cfg(not(target_family = "wasm"))]
use nanocode_durability_core::{Settle, SqlAccess, SqlParam, SqlQuery};
use nanocode_sync::{Atom, AtomMap};

use crate::formats::FAMILY;
#[cfg(not(nanocode_gates_only))]
use crate::formats::LOG_FAMILY;
use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Opened, OpenedLive, Session,
    SnapshotRows, SnapshotSink, Tip, cells_key,
};
use crate::wire::{Encoded, Hash};

#[cfg(nanocode_gates_only)]
const SCHEMA_PG: &[&str] = &[];

#[cfg(not(nanocode_gates_only))]
const SCHEMA_PG: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_head (session BIGINT PRIMARY KEY, epoch BIGINT NOT NULL, last BIGINT NOT NULL, root BIGINT NOT NULL, root_day INTEGER NOT NULL, checksum BIGINT NOT NULL, id TEXT NOT NULL) WITH (fillfactor = 60)",
    "CREATE TABLE IF NOT EXISTS mws_gate (session BIGINT NOT NULL, seq BIGINT NOT NULL, day INTEGER NOT NULL, body BYTEA NOT NULL, PRIMARY KEY (session, seq, day)) PARTITION BY RANGE (day)",
    "ALTER TABLE mws_gate ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_chunk (session BIGINT NOT NULL, seq BIGINT NOT NULL, ord INTEGER NOT NULL, day INTEGER NOT NULL, hash BYTEA NOT NULL, body BYTEA NOT NULL, PRIMARY KEY (session, seq, ord, day)) PARTITION BY RANGE (day)",
    "ALTER TABLE mws_chunk ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BYTEA PRIMARY KEY, body BYTEA NOT NULL)",
    "ALTER TABLE mws_template ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE OR REPLACE FUNCTION mws_days(first integer, count integer) RETURNS integer LANGUAGE plpgsql AS $days$ BEGIN FOR d IN first..first + count - 1 LOOP EXECUTE format('CREATE TABLE IF NOT EXISTS mws_gate_d%s PARTITION OF mws_gate FOR VALUES FROM (%s) TO (%s)', d, d, d + 1); EXECUTE format('CREATE TABLE IF NOT EXISTS mws_chunk_d%s PARTITION OF mws_chunk FOR VALUES FROM (%s) TO (%s)', d, d, d + 1); END LOOP; RETURN count; END $days$",
    "CREATE OR REPLACE FUNCTION mws_retire(before integer) RETURNS integer LANGUAGE plpgsql AS $retire$ DECLARE dropped integer := 0; part record; BEGIN IF EXISTS (SELECT 1 FROM mws_head WHERE root_day < before) THEN RAISE EXCEPTION 'mws_retire: % sessions still read gates before day %', (SELECT count(*) FROM mws_head WHERE root_day < before), before; END IF; FOR part IN SELECT c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent IN ('mws_gate'::regclass, 'mws_chunk'::regclass) AND CAST(substring(c.relname FROM '_d([0-9]+)$') AS integer) < before LOOP EXECUTE format('DROP TABLE %I', part.relname); dropped := dropped + 1; END LOOP; RETURN dropped; END $retire$",
];

const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [crate::sqlite::SCHEMA, SCHEMA_PG],
    adopt: None,
}];

const LAZY_MIGRATIONS: [Migration; 1] = [Migration {
    statements: [crate::sqlite::LAZY_SCHEMA, SCHEMA_PG],
    adopt: None,
}];

#[cfg(not(nanocode_gates_only))]
const HEX_PREFIX: &[u8] = b"\\x";

fn nibble(digit: u8) -> Result<u8, StoreError> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        b'A'..=b'F' => Ok(digit - b'A' + 10),
        _ => Err(invalid("a bytea column is not hex")),
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn unhex(digits: &[u8]) -> Result<Vec<u8>, StoreError> {
    if !digits.len().is_multiple_of(2) {
        return Err(invalid("a bytea column has an odd number of hex digits"));
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[high, low]| Ok((nibble(*high)? << 4) | nibble(*low)?))
        .collect()
}

pub(crate) fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::Backend(message.into())
}

pub(crate) const fn signed(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

pub(crate) const fn unsigned(value: i64) -> u64 {
    u64::from_ne_bytes(value.to_ne_bytes())
}

pub(crate) fn present<'c>(columns: &[Option<&'c [u8]>], at: usize) -> Result<&'c [u8], StoreError> {
    columns
        .get(at)
        .ok_or_else(|| invalid(format!("a mws row has no column {at}")))?
        .ok_or_else(|| invalid(format!("a mws row's column {at} is NULL")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    Text,
    Binary,
}

#[cfg(not(nanocode_gates_only))]
impl Rows {
    pub(crate) fn int(self, columns: &[Option<&[u8]>], at: usize) -> Result<i64, StoreError> {
        let bytes = present(columns, at)?;
        match self {
            Self::Binary => <[u8; 8]>::try_from(bytes)
                .map(i64::from_be_bytes)
                .map_err(|_| invalid(format!("a mws row's column {at} is not an int8"))),
            Self::Text => std::str::from_utf8(bytes)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| invalid(format!("a mws row's column {at} is not an integer"))),
        }
    }

    pub(crate) fn bytes<'c>(
        self,
        columns: &[Option<&'c [u8]>],
        at: usize,
    ) -> Result<std::borrow::Cow<'c, [u8]>, StoreError> {
        let bytes = present(columns, at)?;
        match self {
            Self::Binary => Ok(std::borrow::Cow::Borrowed(bytes)),
            Self::Text => bytes
                .strip_prefix(HEX_PREFIX)
                .ok_or_else(|| invalid(format!("a mws row's column {at} is not hex bytea")))
                .and_then(unhex)
                .map(std::borrow::Cow::Owned),
        }
    }

    pub(crate) fn head(self, columns: &[Option<&[u8]>]) -> Result<Head, StoreError> {
        Ok(Head {
            epoch: unsigned(self.int(columns, 0)?),
            last: unsigned(self.int(columns, 1)?),
            root: unsigned(self.int(columns, 2)?),
            deferred_base: 0,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    #[cfg(not(nanocode_gates_only))]
    Log(Rows),
    Sole(Rows),
    Sqlite(Rows),
}

#[cfg(not(target_family = "wasm"))]
struct SqlRowSource<H: Sql + ?Sized> {
    host: Arc<H>,
    layout: Layout,
}

#[cfg(not(target_family = "wasm"))]
impl<H: Sql + ?Sized + 'static> nanocode_sync::RowSource for SqlRowSource<H> {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool {
        let mut copied = false;
        let layout = self.layout;
        let fut = async {
            let hex_key = match layout {
                Layout::Sole(Rows::Text) | Layout::Sqlite(Rows::Text) => Some(hex_encode(key)),
                _ => None,
            };
            let sql = match layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => crate::log::TEMPLATE,
                Layout::Sole(Rows::Text) | Layout::Sqlite(Rows::Text) => {
                    crate::sqlite::HEX.template
                }
                Layout::Sole(Rows::Binary) | Layout::Sqlite(Rows::Binary) => {
                    crate::sqlite::RAW.template
                }
            };
            let param = match &hex_key {
                Some(text) => SqlParam::Text(text),
                None => SqlParam::Bytes(key),
            };
            let statements = [SqlQuery {
                sql,
                params: vec![param],
            }];
            let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                let body = match layout {
                    #[cfg(not(nanocode_gates_only))]
                    Layout::Log(rows) => rows.bytes(columns, 0)?,
                    Layout::Sole(rows) | Layout::Sqlite(rows) => {
                        crate::sqlite::blob(rows, columns, 0)?
                    }
                };
                if body.len() == out.len() {
                    out.copy_from_slice(&body);
                    copied = true;
                }
                Ok(())
            };
            self.host
                .stream(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_row_read",
                    &statements,
                    &mut each,
                )
                .await
        };
        nanocode_platform::block_on(fut).is_ok() && copied
    }

    fn read_many(
        &self,
        keys: &[&[u8]],
        lens: &[usize],
        sink: &mut (dyn FnMut(usize, Vec<u8>) + Send),
    ) -> bool {
        if keys.is_empty() {
            return true;
        }
        let layout = self.layout;
        let mut count = 0_usize;
        let fut = async {
            match layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(rows) => {
                    let mut by_key: std::collections::HashMap<&[u8], Vec<usize>> =
                        std::collections::HashMap::with_capacity(keys.len());
                    for (idx, &k) in keys.iter().enumerate() {
                        by_key.entry(k).or_default().push(idx);
                    }
                    let statements = [SqlQuery {
                        sql: crate::log::SNAPSHOT_ROWS_BY_KEYS,
                        params: vec![SqlParam::BytesArray(keys)],
                    }];
                    let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                        let key = rows.bytes(columns, 0)?;
                        let body = rows.bytes(columns, 1)?;
                        if let Some(indices) = by_key.get(key.as_ref()) {
                            for &idx in indices {
                                if body.len() == lens[idx] {
                                    sink(idx, body.as_ref().to_vec());
                                    count += 1;
                                }
                            }
                        }
                        Ok(())
                    };
                    self.host
                        .stream(
                            SqlAccess::Read,
                            Settle::Durable,
                            "mws_row_read_many",
                            &statements,
                            &mut each,
                        )
                        .await
                }
                Layout::Sole(rows) | Layout::Sqlite(rows) => {
                    let hex_keys: Vec<String> = match rows {
                        Rows::Text => keys.iter().map(|k| hex_encode(k)).collect(),
                        Rows::Binary => Vec::new(),
                    };
                    let sql = match rows {
                        Rows::Text => crate::sqlite::HEX.template,
                        Rows::Binary => crate::sqlite::RAW.template,
                    };
                    let statements: Vec<SqlQuery<'_>> = match rows {
                        Rows::Text => hex_keys
                            .iter()
                            .map(|text| SqlQuery {
                                sql,
                                params: vec![SqlParam::Text(text)],
                            })
                            .collect(),
                        Rows::Binary => keys
                            .iter()
                            .map(|&k| SqlQuery {
                                sql,
                                params: vec![SqlParam::Bytes(k)],
                            })
                            .collect(),
                    };
                    let mut each = |statement: usize, columns: &[Option<&[u8]>]| {
                        let body = crate::sqlite::blob(rows, columns, 0)?;
                        if statement < lens.len() && body.len() == lens[statement] {
                            sink(statement, body.into_owned());
                            count += 1;
                        }
                        Ok(())
                    };
                    self.host
                        .stream(
                            SqlAccess::Read,
                            Settle::Durable,
                            "mws_row_read_many",
                            &statements,
                            &mut each,
                        )
                        .await
                }
            }
        };
        nanocode_platform::block_on(fut).is_ok() && count == keys.len()
    }
}

pub struct SqlGates<H: ?Sized> {
    layout: Layout,
    pub(crate) host: Arc<H>,
    pub(crate) slots: AtomMap<u64, i64>,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) checked: AtomicBool,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) has_partitioned: AtomicU8,
    pub(crate) known_templates: AtomMap<Hash, ()>,
    pub(crate) last_template: Atom<Option<(Hash, Arc<[u8]>)>>,
    pub(crate) deltas: crate::delta::Windows,
    pub(crate) last_stored: AtomMap<u64, u64>,
    pub(crate) spill: AtomicBool,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) retired_log: AtomicBool,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) row_reader: Option<Arc<nanocode_sync::Rows>>,
}

impl<H: ?Sized> SqlGates<H> {
    pub const SCHEMA: Schema = Schema {
        component: FAMILY,
        migrations: &MIGRATIONS,
    };

    #[cfg(not(nanocode_gates_only))]
    pub const LOG_SCHEMA: Schema = Schema {
        component: LOG_FAMILY,
        migrations: &crate::log::MIGRATIONS,
    };
}

impl<H: Sql + ?Sized + 'static> SqlGates<H> {
    pub async fn sole(host: Arc<H>) -> Result<Self, StoreError> {
        crate::install_native_external_store();
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid("a sole writer's gate layout runs only on SQLite"));
        }
        migrate_format(host.as_ref(), FAMILY, &LAZY_MIGRATIONS).await?;
        crate::sqlite::carry_roots(host.as_ref()).await?;
        let rows = if host.binary_rows() {
            Rows::Binary
        } else {
            Rows::Text
        };
        let layout = Layout::Sole(rows);
        #[cfg(not(target_family = "wasm"))]
        let row_reader = Some(nanocode_sync::Rows::new(Arc::new(SqlRowSource {
            host: Arc::clone(&host),
            layout,
        })));
        Ok(Self {
            layout,
            host,
            slots: AtomMap::new(),
            #[cfg(not(nanocode_gates_only))]
            checked: AtomicBool::new(true),
            #[cfg(not(nanocode_gates_only))]
            has_partitioned: AtomicU8::new(0),
            known_templates: AtomMap::new(),
            last_template: Atom::new(None),
            deltas: AtomMap::new(),
            last_stored: AtomMap::new(),
            spill: AtomicBool::new(false),
            #[cfg(not(nanocode_gates_only))]
            retired_log: AtomicBool::new(false),
            #[cfg(not(target_family = "wasm"))]
            row_reader,
        })
    }

    #[cfg(not(nanocode_gates_only))]
    pub async fn log(host: Arc<H>) -> Result<Self, StoreError> {
        crate::install_native_external_store();
        if host.dialect() != SqlDialect::Postgres {
            return Err(invalid(
                "the append-only gate log layout runs only on Postgres",
            ));
        }
        let rows = if host.binary_rows() {
            Rows::Binary
        } else {
            Rows::Text
        };
        let layout = Layout::Log(rows);
        #[cfg(not(target_family = "wasm"))]
        let row_reader = Some(nanocode_sync::Rows::new(Arc::new(SqlRowSource {
            host: Arc::clone(&host),
            layout,
        })));
        Ok(Self {
            layout,
            host,
            slots: AtomMap::new(),
            checked: AtomicBool::new(false),
            has_partitioned: AtomicU8::new(0),
            known_templates: AtomMap::new(),
            last_template: Atom::new(None),
            deltas: AtomMap::new(),
            last_stored: AtomMap::new(),
            spill: AtomicBool::new(false),
            retired_log: AtomicBool::new(false),
            #[cfg(not(target_family = "wasm"))]
            row_reader,
        })
    }

    pub fn reader(host: Arc<H>) -> Result<Self, StoreError> {
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid(
                "a gate log reader without migrations runs only on SQLite",
            ));
        }
        let rows = if host.binary_rows() {
            Rows::Binary
        } else {
            Rows::Text
        };
        let layout = Layout::Sqlite(rows);
        #[cfg(not(target_family = "wasm"))]
        let row_reader = Some(nanocode_sync::Rows::new(Arc::new(SqlRowSource {
            host: Arc::clone(&host),
            layout,
        })));
        Ok(Self {
            layout,
            host,
            slots: AtomMap::new(),
            #[cfg(not(nanocode_gates_only))]
            checked: AtomicBool::new(true),
            #[cfg(not(nanocode_gates_only))]
            has_partitioned: AtomicU8::new(0),
            known_templates: AtomMap::new(),
            last_template: Atom::new(None),
            deltas: AtomMap::new(),
            last_stored: AtomMap::new(),
            spill: AtomicBool::new(false),
            #[cfg(not(nanocode_gates_only))]
            retired_log: AtomicBool::new(false),
            #[cfg(not(target_family = "wasm"))]
            row_reader,
        })
    }
}

impl<H: Sql + ?Sized> SqlGates<H> {
    #[cfg(not(nanocode_gates_only))]
    pub(crate) fn log_rows(&self) -> Result<Rows, StoreError> {
        match self.layout {
            Layout::Log(rows) => Ok(rows),
            Layout::Sole(_) | Layout::Sqlite(_) => Err(invalid(
                "reclaiming below a base runs only on the append-only gate log layout",
            )),
        }
    }

    pub(crate) const fn sole_writer(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    pub(crate) const fn sqlite_rows(&self) -> Rows {
        match self.layout {
            #[cfg(not(nanocode_gates_only))]
            Layout::Log(rows) => rows,
            Layout::Sole(rows) | Layout::Sqlite(rows) => rows,
        }
    }

    pub(crate) fn row_source(&self) -> Option<Arc<nanocode_sync::Rows>> {
        if let Some(global) = nanocode_sync::row_source() {
            return Some(Arc::clone(global));
        }
        #[cfg(not(target_family = "wasm"))]
        {
            self.row_reader.clone()
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }

    pub(crate) fn retire_store_rows(&self, key: &[u8], write: &SnapshotRows<'_>) {
        if !crate::sim::retires_rows() {
            return;
        }
        let retire_one = |source: &nanocode_sync::Rows| {
            if write.cleared {
                source.retire_prefix(&[key, &[0]].concat());
            }
            for suffix in write
                .dropped
                .iter()
                .chain(write.rows.iter().map(|(suffix, _)| suffix))
            {
                source.retire(&[key, suffix.as_slice()].concat());
            }
        };
        if let Some(global) = nanocode_sync::row_source() {
            retire_one(global);
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(local) = &self.row_reader {
            retire_one(local);
        }
    }

    pub async fn carry_roots(&self) -> Result<(), StoreError> {
        crate::sqlite::carry_roots(self.host.as_ref()).await
    }

    #[cfg(not(nanocode_gates_only))]
    pub async fn forget(&self, session: &Session) -> Result<bool, StoreError> {
        match self.layout {
            Layout::Log(_) => self.forget_log(session).await,
            Layout::Sole(_) | Layout::Sqlite(_) => Err(invalid(
                "forgetting a session runs only on the append-only gate log layout",
            )),
        }
    }
}

impl<H: Sql + ?Sized> GateStore for SqlGates<H> {
    fn keeps_records(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    fn put_record<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_record_sqlite(session, body).await,
                _ => Err(invalid(
                    "session records live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.records_sqlite().await,
                _ => Err(invalid(
                    "session records live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn keeps_snapshots(&self) -> bool {
        #[cfg(not(nanocode_gates_only))]
        {
            matches!(self.layout, Layout::Sole(_) | Layout::Log(_))
        }
        #[cfg(nanocode_gates_only)]
        {
            matches!(self.layout, Layout::Sole(_))
        }
    }

    fn last_stored_bytes(&self, session: &Session) -> Option<u64> {
        self.last_stored.get(&session.key())
    }

    fn reads_snapshots(&self) -> bool {
        true
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_snapshot_sqlite(session, body).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_snapshot_log(session, body).await,
                Layout::Sqlite(_) => Ok(()),
            }
        })
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => self.snapshot_sqlite(session).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_log(session).await,
            }
        })
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_snapshot_rows_sqlite(session, write).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_snapshot_rows_log(session, write).await,
                Layout::Sqlite(_) => Ok(false),
            }
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.snapshot_rows_sqlite(session, sink).await
                }
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_rows_log(session, sink).await,
            }
        })
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.snapshot_rows_and_tip_sqlite(session, sink).await
                }
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_rows_and_tip_log(session, sink).await,
            }
        })
    }

    fn keeps_cells(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    fn put_cells<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    self.put_keyed_sqlite(&cells_key(session), body, "mws_put_cells")
                        .await
                }
                _ => Err(invalid(
                    "Code Mode cell journals live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    let keyed: Vec<(Vec<u8>, &[u8])> = entries
                        .iter()
                        .map(|(session, body)| (cells_key(session), *body))
                        .collect();
                    self.put_keyed_many_sqlite(&keyed, "mws_put_cells_many")
                        .await
                }
                _ => Err(invalid(
                    "Code Mode cell journals live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn cells<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.keyed_sqlite(&cells_key(session), "mws_cells").await,
                _ => Ok(None),
            }
        })
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    let keys: Vec<Vec<u8>> = sessions.iter().map(cells_key).collect();
                    self.keyed_many_sqlite(&keys, "mws_cells_many").await
                }
                _ => Ok(vec![None; sessions.len()]),
            }
        })
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.claim_log(session).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.claim_sqlite(session).await,
            }
        })
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.tip_log(session).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.tip_sqlite(session).await,
            }
        })
    }

    fn open<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        Box::pin(async move {
            #[cfg(not(nanocode_gates_only))]
            if let Layout::Log(_) = self.layout {
                return self.open_log(session, sink).await;
            }
            let claimed = self.claim(session).await?;
            let stored = if self.sole_writer() {
                self.live_tip_sqlite(session, sink).await
            } else {
                self.live(session, sink).await
            };
            Ok(Opened { claimed, stored })
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.append_log(session, head, gate, &[], &[]).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.append_sqlite(session, head, gate, &[]).await
                }
            }
        })
    }

    fn append_templated<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            #[cfg(not(nanocode_gates_only))]
            if let Layout::Log(_) = self.layout {
                return self
                    .append_log(session, head, gate, templates, uploads)
                    .await;
            }
            #[cfg(nanocode_gates_only)]
            let _ = templates;
            let mut missing = Vec::with_capacity(uploads.len());
            for (digest, body) in uploads {
                if self.known_templates.get(digest).is_none() {
                    missing.push((
                        digest,
                        Self::sealed_template(body).map_err(GateError::Backend)?,
                    ));
                }
            }
            let committed = self.append_sqlite(session, head, gate, &missing).await?;
            for (digest, _) in &missing {
                self.known_templates.insert(**digest, ());
            }
            Ok(committed)
        })
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        if crate::sim::mutated(crate::sim::Mutation::SqlGateSplit)
            || crate::sim::mutated(crate::sim::Mutation::SqlFenceUnchecked)
            || crate::sim::mutated(crate::sim::Mutation::SqliteDuplicateCommitted)
            || crate::sim::mutated(crate::sim::Mutation::SqliteUncertainRetried)
        {
            return None;
        }
        #[cfg(nanocode_gates_only)]
        let _ = current;
        match self.layout {
            Layout::Sole(_) => Some(1),
            #[cfg(not(nanocode_gates_only))]
            Layout::Log(_) => current.checked_add(1),
            Layout::Sqlite(_) => None,
        }
    }

    fn claim_and_append<'a>(
        &'a self,
        session: &'a Session,
        expected: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => {
                    self.claim_and_append_log(session, expected, gate, templates, uploads)
                        .await
                }
                Layout::Sole(_) => {
                    let mut missing = Vec::with_capacity(uploads.len());
                    for (digest, body) in uploads {
                        if self.known_templates.get(digest).is_none() {
                            missing.push((
                                digest,
                                Self::sealed_template(body).map_err(GateError::Backend)?,
                            ));
                        }
                    }
                    let committed = self
                        .claim_and_append_sqlite(session, expected, gate, &missing)
                        .await?;
                    for (digest, _) in &missing {
                        self.known_templates.insert(**digest, ());
                    }
                    Ok(committed)
                }
                Layout::Sqlite(_) => {
                    let claimed = self.claim_sqlite(session).await.map_err(GateError::Backend)?;
                    if claimed.last != expected.last || claimed.root != expected.root {
                        return Err(GateError::Fenced { head: claimed });
                    }
                    let head = Head {
                        deferred_base: expected.deferred_base,
                        ..claimed
                    };
                    self.append_templated(session, head, gate, templates, uploads)
                        .await
                }
            }
        })
    }

    fn open_live<'a>(
        &'a self,
        session: &'a Session,
        snapshot: &'a mut dyn SnapshotSink,
        live: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<OpenedLive, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.open_live_log(session, snapshot, live).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.open_live_sqlite(session, snapshot, live).await
                }
            }
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_log(session, sink).await,
                Layout::Sole(_) if crate::sim::mutated(crate::sim::Mutation::SoleLiveTip) => {
                    self.live_tip_sqlite(session, sink).await
                }
                Layout::Sole(_) | Layout::Sqlite(_) => self.live_sqlite(session, sink).await,
            }
        })
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_after_log(session, after, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.live_after_sqlite(session, after, sink).await
                }
            }
        })
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_range_log(session, after, until, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.live_range_sqlite(session, after, Some(until), sink)
                        .await
                }
            }
        })
    }

    fn gates_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        limit: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.gates_after_log(session, after, limit, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.gates_after_sqlite(session, after, limit, sink).await
                }
            }
        })
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.session_tips_log().await.map(Some),
                Layout::Sole(_) | Layout::Sqlite(_) => self.session_tips_sqlite().await.map(Some),
            }
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.chunks_log(session, keys, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.chunks_sqlite(session, keys, sink).await
                }
            }
        })
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            let last = self.last_template.read(|last| {
                last.as_ref()
                    .filter(|(known, _)| known == digest)
                    .map(|(_, body)| body.to_vec())
            });
            if last.is_some() {
                return Ok(last);
            }
            let body = match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.template_log(digest).await?,
                Layout::Sole(_) | Layout::Sqlite(_) => self.template_sqlite(digest).await?,
            };
            if let Some(body) = &body {
                self.last_template
                    .set(Some((*digest, Arc::from(body.as_slice()))));
            }
            Ok(body)
        })
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_template_log(digest, body).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.put_template_sqlite(digest, body).await,
            }
        })
    }
}
