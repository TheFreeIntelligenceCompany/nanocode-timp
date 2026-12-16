use std::{ops::Range, sync::Arc};

use nanocode_durability_core::{
    Migrated, Migration, Sql, SqlAccess, SqlDialect, SqlStatement, StoreError, StoreFuture,
    migrate_format,
};
use nanocode_sync::Atom;

/// One scope's rows as `(seq, row)` pairs, in seq order.
pub type ScopeRows = Vec<(u64, String)>;

/// A reader's saved state for a scope at a seq, kept beside its rows: what it folded from
/// every row before seq, under a version the reader names. The log treats version and body as
/// opaque text and keeps one per scope, the newest one saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCheckpoint {
    pub seq: u64,
    pub version: String,
    pub body: String,
}

#[derive(Clone)]
pub struct Compaction<'a> {
    pub archived: &'a [(u64, String)],
    pub dropped: Range<u64>,
    pub superseded: &'a [Range<u64>],
}

#[derive(Clone, Copy)]
pub struct Extension<'a> {
    pub cut: usize,
    pub row: u64,
    pub seq: u64,
    pub tail: &'a str,
}

pub enum Write<'a> {
    Append {
        rows: &'a [(u64, String)],
        compaction: Compaction<'a>,
    },
    Extend(Extension<'a>),
}

#[derive(Clone, Copy)]
pub struct Rider<'a> {
    pub host: usize,
    pub statements: &'a [SqlStatement<'a>],
}

pub trait LogHost: Send + Sync {
    fn call_bound(&self) -> Option<std::time::Duration>;

    fn read_capacity(&self) -> u32 {
        1
    }

    fn splits_reads(&self) -> bool {
        false
    }

    fn row_bytes_max(&self) -> Option<u64> {
        None
    }

    fn scan<'a>(
        &'a self,
        scope: &'a str,
        from: u64,
        to: u64,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>>;

    /// The rows of each scope from its seq on, in the order asked: what a partitioned reader catches up on at once.
    /// A host that can answers them all in one read; the default scans one scope after another.
    fn scans<'a>(
        &'a self,
        scans: &'a [(&'a str, u64)],
    ) -> StoreFuture<'a, Result<Vec<ScopeRows>, StoreError>> {
        Box::pin(scanned_each(self, scans))
    }

    fn scan_ranges<'a>(
        &'a self,
        scope: &'a str,
        ranges: &'a [Range<u64>],
    ) -> StoreFuture<'a, Result<Vec<ScopeRows>, StoreError>> {
        Box::pin(ranged_each(self, scope, ranges))
    }

    fn load<'a>(
        &'a self,
        scope: &'a str,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>>;

    fn append<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
    ) -> StoreFuture<'a, Result<(), StoreError>>;

    fn append_compacting<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
        _compaction: Compaction<'a>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.append(scope, rows)
    }

    fn extend<'a>(
        &'a self,
        _scope: &'a str,
        _extension: Extension<'a>,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        None
    }

    fn carry<'a>(
        &'a self,
        _scope: &'a str,
        _write: Write<'a>,
        _rider: Rider<'a>,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        None
    }

    /// The scope's saved checkpoint, if any; None when this host keeps no checkpoints.
    fn checkpoint<'a>(
        &'a self,
        _scope: &'a str,
    ) -> Option<StoreFuture<'a, Result<Option<StoredCheckpoint>, StoreError>>> {
        None
    }

    /// Replaces the scope's checkpoint; None when this host keeps no checkpoints.
    fn save_checkpoint<'a>(
        &'a self,
        _scope: &'a str,
        _checkpoint: &'a StoredCheckpoint,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        None
    }
}

pub(crate) async fn scanned_each<H: LogHost + ?Sized>(
    host: &H,
    scans: &[(&str, u64)],
) -> Result<Vec<ScopeRows>, StoreError> {
    let mut rows = Vec::with_capacity(scans.len());
    for (scope, from) in scans {
        rows.push(host.scan(scope, *from, SCAN_END).await?);
    }
    assert_eq!(rows.len(), scans.len(), "one scan answers each scope");
    Ok(rows)
}

pub(crate) async fn ranged_each<H: LogHost + ?Sized>(
    host: &H,
    scope: &str,
    ranges: &[Range<u64>],
) -> Result<Vec<ScopeRows>, StoreError> {
    let mut rows = Vec::with_capacity(ranges.len());
    for range in ranges {
        rows.push(host.scan(scope, range.start, range.end).await?);
    }
    assert_eq!(rows.len(), ranges.len(), "one scan answers each range");
    Ok(rows)
}

/// How many bytes of a checkpoint's body one row holds: under the 2 MB a SQLite value may hold
/// on hosts that cap it, so a large fold's checkpoint spans rows.
pub const CHECKPOINT_PART_BYTES: usize = 1 << 20;

/// The exclusive end that scans every row from a seq on.
pub const SCAN_END: u64 = i64::MAX as u64;

type Dialects = [&'static str; 2];

const SQL_TRANSACTIONS_PER_CALL: u32 = 2;

const CREATE: Dialects = [
    "CREATE TABLE IF NOT EXISTS nanocode_log (scope TEXT NOT NULL, seq INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY (scope, seq)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nanocode_log (scope TEXT NOT NULL, seq BIGINT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (scope, seq))",
];
const DATA: &str = "DO $data$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = 'nanocode_log'::regclass AND attname = 'data' AND NOT attisdropped) THEN ALTER TABLE nanocode_log ADD COLUMN data BYTEA; END IF; END $data$";
const INDEX: Dialects = [
    "CREATE INDEX IF NOT EXISTS nanocode_log_snapshots ON nanocode_log (scope, seq) WHERE substr(body, 1, 1) = 's'",
    "CREATE INDEX IF NOT EXISTS nanocode_log_snapshots ON nanocode_log (scope, seq) WHERE substr(body, 1, 1) = 's'",
];
const SCHEMA_SQLITE: &[&str] = &[CREATE[0], INDEX[0], CHECKPOINT_CREATE[0]];
const SCHEMA_POSTGRES: &[&str] = &[CREATE[1], DATA, INDEX[1], CHECKPOINT_CREATE[1]];
const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [SCHEMA_SQLITE, SCHEMA_POSTGRES],
    adopt: None,
}];
const LOAD: Dialects = [
    "SELECT CAST(seq AS TEXT), body FROM nanocode_log WHERE scope = ?1 AND seq >= COALESCE((SELECT seq FROM nanocode_log INDEXED BY nanocode_log_snapshots WHERE scope = ?1 AND substr(body, 1, 1) = 's' ORDER BY seq DESC LIMIT 1), 0) ORDER BY seq",
    "SELECT CAST(seq AS TEXT), CASE WHEN data IS NULL THEN body ELSE body || rtrim(translate(encode(data, 'base64'), chr(10), ''), '=') END FROM nanocode_log WHERE scope = $1::text AND seq >= COALESCE((SELECT seq FROM nanocode_log WHERE scope = $1::text AND substr(body, 1, 1) = 's' ORDER BY seq DESC LIMIT 1), 0) ORDER BY nanocode_log.seq",
];
const SCAN: Dialects = [
    "SELECT CAST(seq AS TEXT), body FROM nanocode_log WHERE scope = ?1 AND seq >= CAST(?2 AS INTEGER) AND seq < CAST(?3 AS INTEGER) ORDER BY seq",
    "SELECT CAST(seq AS TEXT), CASE WHEN data IS NULL THEN body ELSE body || rtrim(translate(encode(data, 'base64'), chr(10), ''), '=') END FROM nanocode_log WHERE scope = $1::text AND seq >= CAST($2::text AS BIGINT) AND seq < CAST($3::text AS BIGINT) ORDER BY nanocode_log.seq",
];
macro_rules! ranges_read {
    ($order:literal) => {
        concat!(
            "SELECT CAST(seq AS TEXT), CASE WHEN data IS NULL THEN body ELSE body || rtrim(translate(encode(data, 'base64'), chr(10), ''), '=') END FROM nanocode_log WHERE scope = $1::text AND seq = ANY(ARRAY(SELECT generate_series(r.lo, LEAST(r.hi, (SELECT max(seq) + 1 FROM nanocode_log WHERE scope = $1::text)) - 1) FROM unnest(CAST($2::text AS BIGINT[]), CAST($3::text AS BIGINT[])) AS r(lo, hi))) ORDER BY ",
            $order
        )
    };
}
const RANGES: &str = ranges_read!("nanocode_log.seq");
const RANGES_TEXT_ORDER: &str = ranges_read!("seq");
const RANGES_SQLITE: &str = "SELECT CAST(seq AS TEXT), body FROM nanocode_log WHERE scope = ?1 AND seq IN (SELECT l.seq FROM json_each(?2) AS r CROSS JOIN nanocode_log AS l ON l.scope = ?1 AND l.seq >= CAST(json_extract(r.value, '$[0]') AS INTEGER) AND l.seq < CAST(json_extract(r.value, '$[1]') AS INTEGER)) ORDER BY seq";
const APPEND: Dialects = [
    "INSERT INTO nanocode_log (scope, seq, body) SELECT ?1, CAST(?2 AS INTEGER), ?3 WHERE COALESCE((SELECT max(seq) FROM nanocode_log WHERE scope = ?1) < CAST(?2 AS INTEGER), true) RETURNING CAST(seq AS TEXT)",
    "INSERT INTO nanocode_log (scope, seq, body) SELECT $1::text, CAST($2::text AS BIGINT), $3::text WHERE COALESCE((SELECT max(seq) FROM nanocode_log WHERE scope = $1::text) < CAST($2::text AS BIGINT), true) ON CONFLICT (scope, seq) DO NOTHING RETURNING CAST(seq AS TEXT)",
];
const APPEND_ABORTING: &str = "INSERT INTO nanocode_log (scope, seq, body) VALUES (?1, CAST(?2 AS INTEGER), CASE WHEN (SELECT max(seq) FROM nanocode_log WHERE scope = ?1) >= CAST(?2 AS INTEGER) THEN NULL ELSE ?3 END) RETURNING CAST(seq AS TEXT)";
const APPEND_DATA: &str = "INSERT INTO nanocode_log (scope, seq, body, data) SELECT $1::text, CAST($2::text AS BIGINT), $3::text, decode($4::text, 'base64') WHERE COALESCE((SELECT max(seq) FROM nanocode_log WHERE scope = $1::text) < CAST($2::text AS BIGINT), true) ON CONFLICT (scope, seq) DO NOTHING RETURNING CAST(seq AS TEXT)";
const APPEND_HOLES: Dialects = [
    "INSERT INTO nanocode_log (scope, seq, body) VALUES (?1, CAST(?2 AS INTEGER), ?3) RETURNING CAST(seq AS TEXT)",
    "INSERT INTO nanocode_log (scope, seq, body) VALUES ($1::text, CAST($2::text AS BIGINT), $3::text) ON CONFLICT (scope, seq) DO NOTHING RETURNING CAST(seq AS TEXT)",
];
const APPEND_DATA_HOLES: &str = "INSERT INTO nanocode_log (scope, seq, body, data) VALUES ($1::text, CAST($2::text AS BIGINT), $3::text, decode($4::text, 'base64')) ON CONFLICT (scope, seq) DO NOTHING RETURNING CAST(seq AS TEXT)";
const INSERTED: &str = "SELECT CAST(concat('turn log ', $1::text, ' already holds a row at one of seqs ', $2::text) AS BIGINT) WHERE (SELECT count(*) FROM nanocode_log WHERE scope = $1::text AND seq = ANY(CAST($2::text AS BIGINT[])) AND xmin::text = (txid_current() % 4294967296)::text) <> CAST($3::text AS BIGINT)";
const ARCHIVE: Dialects = [
    "UPDATE nanocode_log SET body = ?3 WHERE scope = ?1 AND seq = CAST(?2 AS INTEGER)",
    "UPDATE nanocode_log SET body = $3::text, data = NULL WHERE scope = $1::text AND seq = CAST($2::text AS BIGINT)",
];
const ARCHIVE_DATA: &str = "UPDATE nanocode_log SET body = $3::text, data = decode($4::text, 'base64') WHERE scope = $1::text AND seq = CAST($2::text AS BIGINT)";
const EXTEND: &str = "UPDATE nanocode_log SET seq = CAST($3::text AS BIGINT), body = CASE WHEN data IS NULL THEN substr(body, 1, length(body) - CAST($4::text AS INTEGER)) || $5::text ELSE body END, data = CASE WHEN data IS NULL THEN NULL ELSE substr(data, 1, length(data) - CAST($6::text AS INTEGER)) || decode($7::text, 'base64') END WHERE scope = $1::text AND seq = CAST($2::text AS BIGINT) AND CAST($3::text AS BIGINT) = CAST($2::text AS BIGINT) + 1 AND (SELECT max(seq) FROM nanocode_log WHERE scope = $1::text) <= CAST($2::text AS BIGINT) RETURNING CAST(seq AS TEXT)";
const EXTEND_PAST_NEXT: &str = "UPDATE nanocode_log SET seq = CAST($3::text AS BIGINT), body = CASE WHEN data IS NULL THEN substr(body, 1, length(body) - CAST($4::text AS INTEGER)) || $5::text ELSE body END, data = CASE WHEN data IS NULL THEN NULL ELSE substr(data, 1, length(data) - CAST($6::text AS INTEGER)) || decode($7::text, 'base64') END WHERE scope = $1::text AND seq = CAST($2::text AS BIGINT) AND (SELECT max(seq) FROM nanocode_log WHERE scope = $1::text) <= CAST($2::text AS BIGINT) RETURNING CAST(seq AS TEXT)";
const EXTEND_HOLES: &str = "UPDATE nanocode_log SET seq = CAST($3::text AS BIGINT), body = CASE WHEN data IS NULL THEN substr(body, 1, length(body) - CAST($4::text AS INTEGER)) || $5::text ELSE body END, data = CASE WHEN data IS NULL THEN NULL ELSE substr(data, 1, length(data) - CAST($6::text AS INTEGER)) || decode($7::text, 'base64') END WHERE scope = $1::text AND seq = CAST($2::text AS BIGINT) RETURNING CAST(seq AS TEXT)";
pub(crate) const CHECKPOINT_CREATE: Dialects = [
    "CREATE TABLE IF NOT EXISTS nanocode_checkpoint (scope TEXT NOT NULL, part INTEGER NOT NULL, parts INTEGER NOT NULL, seq INTEGER NOT NULL, version TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (scope, part)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nanocode_checkpoint (scope TEXT NOT NULL, part INTEGER NOT NULL, parts INTEGER NOT NULL, seq BIGINT NOT NULL, version TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY (scope, part))",
];
const CHECKPOINT_LOAD: Dialects = [
    "SELECT CAST(part AS TEXT), CAST(parts AS TEXT), CAST(seq AS TEXT), version, body FROM nanocode_checkpoint WHERE scope = ?1 ORDER BY part",
    "SELECT CAST(part AS TEXT), CAST(parts AS TEXT), CAST(seq AS TEXT), version, body FROM nanocode_checkpoint WHERE scope = $1::text ORDER BY part",
];
const CHECKPOINT_CLEAR: Dialects = [
    "DELETE FROM nanocode_checkpoint WHERE scope = ?1",
    "DELETE FROM nanocode_checkpoint WHERE scope = $1::text",
];
const CHECKPOINT_INSERT: Dialects = [
    "INSERT INTO nanocode_checkpoint (scope, part, parts, seq, version, body) VALUES (?1, CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), CAST(?4 AS INTEGER), ?5, ?6)",
    "INSERT INTO nanocode_checkpoint (scope, part, parts, seq, version, body) VALUES ($1::text, CAST($2::text AS INTEGER), CAST($3::text AS INTEGER), CAST($4::text AS BIGINT), $5::text, $6::text)",
];
const CHECKPOINT_SAVE: Dialects = [
    "INSERT INTO nanocode_checkpoint (scope, part, parts, seq, version, body) SELECT ?1, CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), CAST(?4 AS INTEGER), ?5, ?6 WHERE NOT EXISTS (SELECT 1 FROM nanocode_checkpoint WHERE scope = ?1 AND seq > CAST(?4 AS INTEGER)) ON CONFLICT (scope, part) DO UPDATE SET parts = excluded.parts, seq = excluded.seq, version = excluded.version, body = excluded.body WHERE nanocode_checkpoint.seq <= excluded.seq",
    "INSERT INTO nanocode_checkpoint (scope, part, parts, seq, version, body) SELECT $1::text, CAST($2::text AS INTEGER), CAST($3::text AS INTEGER), CAST($4::text AS BIGINT), $5::text, $6::text WHERE NOT EXISTS (SELECT 1 FROM nanocode_checkpoint WHERE scope = $1::text AND seq > CAST($4::text AS BIGINT)) ON CONFLICT (scope, part) DO UPDATE SET parts = excluded.parts, seq = excluded.seq, version = excluded.version, body = excluded.body WHERE nanocode_checkpoint.seq <= excluded.seq",
];
const CHECKPOINT_PRUNE: Dialects = [
    "DELETE FROM nanocode_checkpoint WHERE scope = ?1 AND (seq < (SELECT max(seq) FROM nanocode_checkpoint WHERE scope = ?1) OR (seq = CAST(?2 AS INTEGER) AND part >= CAST(?3 AS INTEGER)))",
    "DELETE FROM nanocode_checkpoint WHERE scope = $1::text AND (seq < (SELECT max(seq) FROM nanocode_checkpoint WHERE scope = $1::text) OR (seq = CAST($2::text AS BIGINT) AND part >= CAST($3::text AS INTEGER)))",
];
const DROP: Dialects = [
    "DELETE FROM nanocode_log WHERE scope = ?1 AND seq >= CAST(?2 AS INTEGER) AND seq < CAST(?3 AS INTEGER)",
    "DELETE FROM nanocode_log WHERE scope = $1::text AND seq >= CAST($2::text AS BIGINT) AND seq < CAST($3::text AS BIGINT)",
];
pub struct SqlLog<H: ?Sized> {
    host: Arc<H>,
}

const COMPONENT: &str = "turn_log";

impl<H: Sql + ?Sized> SqlLog<H> {
    pub fn new(host: Arc<H>, migrated: &Migrated) -> Self {
        migrated.assert_opens(COMPONENT, &MIGRATIONS);
        Self { host }
    }

    pub const SCHEMA: nanocode_durability_core::Schema = nanocode_durability_core::Schema {
        component: COMPONENT,
        migrations: &MIGRATIONS,
    };

    pub async fn migrate(host: &H) -> Result<Migrated, StoreError> {
        Migrated::migrate(host, COMPONENT, &MIGRATIONS).await
    }

    pub async fn check(host: &H) -> Result<Migrated, StoreError> {
        Migrated::check(host, COMPONENT, &MIGRATIONS).await
    }

    async fn prepare(&self) -> Result<(), StoreError> {
        if crate::sim::mutated(crate::sim::Mutation::OpenMigrates) {
            migrate_format(&*self.host, COMPONENT, &MIGRATIONS).await?;
        }
        Ok(())
    }

    fn pick(&self, statements: &Dialects) -> &'static str {
        self.host.dialect().pick(statements)
    }

    fn binary(&self) -> bool {
        self.host.dialect() == SqlDialect::Postgres
    }

    fn inserting(&self, data: bool, aborting: bool) -> &'static str {
        let holes = crate::sim::mutated(crate::sim::Mutation::AppendsIntoHoles);
        match (data, holes) {
            (true, false) => APPEND_DATA,
            (true, true) => APPEND_DATA_HOLES,
            (false, true) => self.pick(&APPEND_HOLES),
            (false, false) if aborting && !self.binary() => APPEND_ABORTING,
            (false, false) => self.pick(&APPEND),
        }
    }

    fn stored<'a>(&self, rows: &'a [(u64, String)], compaction: &Compaction<'a>) -> Stored<'a> {
        let seqs = rows
            .iter()
            .chain(compaction.archived)
            .map(|(seq, _)| seq.to_string())
            .collect();
        let payloads = if self.binary() {
            let mut payloads = crate::codec::binaries(rows);
            payloads.extend(crate::codec::binaries(compaction.archived));
            payloads
        } else {
            vec![None; rows.len() + compaction.archived.len()]
        };
        let ranges = std::iter::once(&compaction.dropped)
            .chain(compaction.superseded)
            .filter(|range| !range.is_empty())
            .map(|range| (range.start.to_string(), range.end.to_string()))
            .collect();
        let appended = rows
            .iter()
            .map(|(seq, _)| seq.to_string())
            .collect::<Vec<_>>();
        Stored {
            seqs,
            payloads,
            ranges,
            appended: format!("{{{}}}", appended.join(",")),
            count: rows.len().to_string(),
        }
    }

    fn appending<'a>(
        &self,
        scope: &'a str,
        rows: &'a [(u64, String)],
        compaction: &Compaction<'a>,
        stored: &'a Stored<'a>,
        riders: bool,
    ) -> Vec<SqlStatement<'a>> {
        assert!(
            rows.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "an append's rows rise in seq"
        );
        let more = rows.len() > 1 || !compaction.archived.is_empty() || !stored.ranges.is_empty();
        let aborting = more || riders;
        let mut statements = rows
            .iter()
            .chain(compaction.archived)
            .zip(stored.seqs.iter().zip(&stored.payloads))
            .enumerate()
            .map(|(index, ((_, body), (seq, payload)))| {
                let appended = index < rows.len();
                match payload {
                    Some((tag, padded)) => SqlStatement {
                        sql: if appended {
                            self.inserting(true, aborting)
                        } else {
                            ARCHIVE_DATA
                        },
                        params: vec![scope, seq, tag, padded],
                    },
                    None => SqlStatement {
                        sql: if appended {
                            self.inserting(false, aborting)
                        } else {
                            self.pick(&ARCHIVE)
                        },
                        params: vec![scope, seq, body],
                    },
                }
            })
            .collect::<Vec<_>>();
        if self.binary() && aborting {
            statements.insert(
                rows.len(),
                SqlStatement {
                    sql: INSERTED,
                    params: vec![scope, &stored.appended, &stored.count],
                },
            );
        }
        for (from, to) in &stored.ranges {
            statements.push(SqlStatement {
                sql: self.pick(&DROP),
                params: vec![scope, from, to],
            });
        }
        statements
    }

    fn extending<'a>(
        &self,
        scope: &'a str,
        extension: &Extension<'a>,
        numbers: &'a Extending,
    ) -> SqlStatement<'a> {
        let mut params = vec![
            scope,
            numbers.row.as_str(),
            numbers.seq.as_str(),
            numbers.cut.as_str(),
            extension.tail,
        ];
        let (cut, tail) = &numbers.binary;
        params.extend([cut.as_str(), tail.as_str()]);
        let sql = if crate::sim::mutated(crate::sim::Mutation::AppendsIntoHoles) {
            EXTEND_HOLES
        } else if crate::sim::mutated(crate::sim::Mutation::ExtendsPastNext) {
            EXTEND_PAST_NEXT
        } else {
            EXTEND
        };
        SqlStatement { sql, params }
    }

    fn inserted(
        &self,
        rows: &[(u64, String)],
        results: &[Vec<Vec<Option<String>>>],
    ) -> Result<(), StoreError> {
        let Some(answers) = results.get(..rows.len()) else {
            return Err(invalid(format!(
                "{} appends answered {} results",
                rows.len(),
                results.len()
            )));
        };
        if answers.iter().all(|answer| answer.len() == 1) {
            return Ok(());
        }
        if crate::sim::mutated(crate::sim::Mutation::ConflictSkipsReadBack) {
            return Ok(());
        }
        Err(StoreError::Fenced)
    }

    async fn ranged(
        &self,
        scope: &str,
        ranges: &[Range<u64>],
    ) -> Result<Vec<ScopeRows>, StoreError> {
        let list = |bound: fn(&Range<u64>) -> u64| {
            let bounds = ranges
                .iter()
                .map(|range| bound(range).to_string())
                .collect::<Vec<_>>();
            format!("{{{}}}", bounds.join(","))
        };
        let (from, to) = (list(|range| range.start), list(|range| range.end));
        let pairs = format!(
            "[{}]",
            ranges
                .iter()
                .map(|range| format!("[{},{}]", range.start, range.end))
                .collect::<Vec<_>>()
                .join(",")
        );
        let statements = [if self.binary() {
            SqlStatement {
                sql: if crate::sim::mutated(crate::sim::Mutation::RangesTextOrder) {
                    RANGES_TEXT_ORDER
                } else {
                    RANGES
                },
                params: vec![scope, &from, &to],
            }
        } else {
            SqlStatement {
                sql: RANGES_SQLITE,
                params: vec![scope, &pairs],
            }
        }];
        let answered = self
            .host
            .run(SqlAccess::Read, "turn_log_ranges", &statements)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| invalid("range scan returned no result"))?;
        let mut rows: Vec<ScopeRows> = vec![Vec::new(); ranges.len()];
        for cells in answered {
            let (seq, body) = row(cells)?;
            let Some(last) = ranges.iter().rposition(|range| range.contains(&seq)) else {
                return Err(invalid(format!("row {seq} is in none of the ranges read")));
            };
            for (range, found) in ranges[..last].iter().zip(rows.iter_mut()) {
                if range.contains(&seq) {
                    found.push((seq, body.clone()));
                }
            }
            rows[last].push((seq, body));
        }
        Ok(rows)
    }

    async fn scanned(
        &self,
        scope: &str,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, String)>, StoreError> {
        let (from, to) = (from.to_string(), to.to_string());
        let statements = [SqlStatement {
            sql: self.pick(&SCAN),
            params: vec![scope, &from, &to],
        }];
        // A read: on SQLite it shares the file with writers instead of taking the write lock.
        let rows = self
            .host
            .run(SqlAccess::Read, "turn_log_scan", &statements)
            .await?;
        rows.into_iter()
            .next()
            .ok_or_else(|| invalid("scan returned no result"))?
            .into_iter()
            .map(row)
            .collect()
    }

    fn numbers(&self, extension: &Extension<'_>) -> Extending {
        let tail = crate::codec::tail(extension.tail)
            .expect("an extension's tail is one whole row's encoding");
        let binary = (crate::codec::decoded_bytes(extension.cut).to_string(), tail);
        Extending {
            row: extension.row.to_string(),
            seq: extension.seq.to_string(),
            cut: extension.cut.to_string(),
            binary,
        }
    }
}

struct Stored<'a> {
    seqs: Vec<String>,
    payloads: Vec<Option<(&'a str, String)>>,
    ranges: Vec<(String, String)>,
    appended: String,
    count: String,
}

struct Extending {
    row: String,
    seq: String,
    cut: String,
    binary: (String, String),
}

pub fn host_id<H: ?Sized>(host: &Arc<H>) -> usize {
    Arc::as_ptr(host).cast::<()>() as usize
}

fn invalid(detail: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(format!(
        "SQL host answered an invalid turn log row: {detail}"
    ))
}

fn row(cells: Vec<Option<String>>) -> Result<(u64, String), StoreError> {
    let count = cells.len();
    match <[Option<String>; 2]>::try_from(cells) {
        Ok([Some(seq), Some(body)]) => Ok((
            seq.parse()
                .map_err(|error| invalid(format!("seq {seq}: {error}")))?,
            body,
        )),
        _ => Err(invalid(format!("{count} cells"))),
    }
}

impl<H: Sql + Send + Sync + ?Sized> LogHost for SqlLog<H> {
    fn call_bound(&self) -> Option<std::time::Duration> {
        self.host
            .call_bound()
            .and_then(|bound| bound.checked_mul(SQL_TRANSACTIONS_PER_CALL))
    }

    fn read_capacity(&self) -> u32 {
        self.host.read_capacity()
    }

    fn row_bytes_max(&self) -> Option<u64> {
        self.host.row_bytes_max()
    }

    fn scan<'a>(
        &'a self,
        scope: &'a str,
        from: u64,
        to: u64,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>> {
        Box::pin(async move {
            self.prepare().await?;
            self.scanned(scope, from, to).await
        })
    }

    fn scans<'a>(
        &'a self,
        scans: &'a [(&'a str, u64)],
    ) -> StoreFuture<'a, Result<Vec<ScopeRows>, StoreError>> {
        Box::pin(async move {
            if scans.is_empty() {
                return Ok(Vec::new());
            }
            self.prepare().await?;
            let bounds: Vec<(String, String)> = scans
                .iter()
                .map(|(_, from)| (from.to_string(), SCAN_END.to_string()))
                .collect();
            let statements: Vec<SqlStatement<'_>> = scans
                .iter()
                .zip(&bounds)
                .map(|((scope, _), (from, to))| SqlStatement {
                    sql: self.pick(&SCAN),
                    params: vec![*scope, from.as_str(), to.as_str()],
                })
                .collect();
            let results = self
                .host
                .run(SqlAccess::Read, "turn_log_scans", &statements)
                .await?;
            if results.len() != scans.len() {
                return Err(invalid(format!(
                    "{} scans returned {} results",
                    scans.len(),
                    results.len()
                )));
            }
            results
                .into_iter()
                .map(|rows| rows.into_iter().map(row).collect())
                .collect()
        })
    }

    fn scan_ranges<'a>(
        &'a self,
        scope: &'a str,
        ranges: &'a [Range<u64>],
    ) -> StoreFuture<'a, Result<Vec<ScopeRows>, StoreError>> {
        Box::pin(async move {
            if ranges.is_empty() {
                return Ok(Vec::new());
            }
            self.prepare().await?;
            if !crate::sim::mutated(crate::sim::Mutation::RangesPerStatement) {
                return self.ranged(scope, ranges).await;
            }
            let bounds: Vec<(String, String)> = ranges
                .iter()
                .map(|range| (range.start.to_string(), range.end.to_string()))
                .collect();
            let statements: Vec<SqlStatement<'_>> = bounds
                .iter()
                .map(|(from, to)| SqlStatement {
                    sql: self.pick(&SCAN),
                    params: vec![scope, from.as_str(), to.as_str()],
                })
                .collect();
            let results = self
                .host
                .run(SqlAccess::Read, "turn_log_ranges", &statements)
                .await?;
            if results.len() != ranges.len() {
                return Err(invalid(format!(
                    "{} range scans returned {} results",
                    ranges.len(),
                    results.len()
                )));
            }
            results
                .into_iter()
                .map(|rows| rows.into_iter().map(row).collect())
                .collect()
        })
    }

    fn load<'a>(
        &'a self,
        scope: &'a str,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>> {
        Box::pin(async move {
            self.prepare().await?;
            let statements = [SqlStatement {
                sql: self.pick(&LOAD),
                params: vec![scope],
            }];
            let rows = self.host.transaction("turn_log_load", &statements).await?;
            rows.into_iter()
                .next()
                .ok_or_else(|| invalid("load returned no result"))?
                .into_iter()
                .map(row)
                .collect()
        })
    }

    fn append<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.append_compacting(
            scope,
            rows,
            Compaction {
                archived: &[],
                dropped: 0..0,
                superseded: &[],
            },
        )
    }

    fn append_compacting<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
        compaction: Compaction<'a>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.prepare().await?;
            let stored = self.stored(rows, &compaction);
            let statements = self.appending(scope, rows, &compaction, &stored, false);
            let results = self
                .host
                .transaction("turn_log_append", &statements)
                .await?;
            self.inserted(rows, &results)
        })
    }

    fn extend<'a>(
        &'a self,
        scope: &'a str,
        extension: Extension<'a>,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        if !self.binary() {
            return None;
        }
        Some(Box::pin(async move {
            self.prepare().await?;
            let numbers = self.numbers(&extension);
            let statements = [self.extending(scope, &extension, &numbers)];
            let rows = self
                .host
                .transaction("turn_log_extend", &statements)
                .await?;
            match rows.first() {
                Some(moved) if !moved.is_empty() => Ok(()),
                _ => Err(StoreError::Fenced),
            }
        }))
    }

    fn carry<'a>(
        &'a self,
        scope: &'a str,
        write: Write<'a>,
        rider: Rider<'a>,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        if rider.host != host_id(&self.host)
            || (!self.binary() && matches!(write, Write::Extend(_)))
        {
            return None;
        }
        Some(Box::pin(async move {
            self.prepare().await?;
            match write {
                Write::Append { rows, compaction } => {
                    let stored = self.stored(rows, &compaction);
                    let riders = !rider.statements.is_empty();
                    let mut statements = self.appending(scope, rows, &compaction, &stored, riders);
                    statements.extend(rider.statements.iter().cloned());
                    let results = self.host.transaction("turn_log_carry", &statements).await?;
                    self.inserted(rows, &results)
                }
                Write::Extend(extension) => {
                    let numbers = self.numbers(&extension);
                    let mut statements = vec![self.extending(scope, &extension, &numbers)];
                    statements.extend(rider.statements.iter().cloned());
                    let rows = self.host.transaction("turn_log_carry", &statements).await?;
                    match rows.first() {
                        Some(moved) if !moved.is_empty() => Ok(()),
                        _ => Err(StoreError::Fenced),
                    }
                }
            }
        }))
    }

    fn checkpoint<'a>(
        &'a self,
        scope: &'a str,
    ) -> Option<StoreFuture<'a, Result<Option<StoredCheckpoint>, StoreError>>> {
        Some(Box::pin(async move {
            self.prepare().await?;
            load_checkpoint(&*self.host, scope).await
        }))
    }

    fn save_checkpoint<'a>(
        &'a self,
        scope: &'a str,
        checkpoint: &'a StoredCheckpoint,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        Some(Box::pin(async move {
            self.prepare().await?;
            store_checkpoint(&*self.host, scope, checkpoint).await
        }))
    }
}

/// The scope's checkpoint from nanocode_checkpoint, which the caller has created.
pub(crate) async fn load_checkpoint<H: Sql + ?Sized>(
    host: &H,
    scope: &str,
) -> Result<Option<StoredCheckpoint>, StoreError> {
    let statements = [SqlStatement {
        sql: host.dialect().pick(&CHECKPOINT_LOAD),
        params: vec![scope],
    }];
    let rows = host
        .run(SqlAccess::Read, "turn_log_checkpoint", &statements)
        .await?;
    let parts = rows
        .into_iter()
        .next()
        .ok_or_else(|| invalid("checkpoint load returned no result"))?;
    joined(parts)
}

/// Replaces the scope's checkpoint in nanocode_checkpoint, which the caller has created, in one
/// transaction, unless it holds a newer one, so a reader sees the newest one saved whole. Writers
/// racing on one scope meet on its part 0 row and never violate its key.
pub(crate) async fn store_checkpoint<H: Sql + ?Sized>(
    host: &H,
    scope: &str,
    checkpoint: &StoredCheckpoint,
) -> Result<(), StoreError> {
    let bodies = split(&checkpoint.body, CHECKPOINT_PART_BYTES);
    let numbers: Vec<String> = (0..bodies.len()).map(|part| part.to_string()).collect();
    let (parts, seq) = (bodies.len().to_string(), checkpoint.seq.to_string());
    let plain = crate::sim::mutated(crate::sim::Mutation::CheckpointPlainInsert);
    let mut statements = Vec::with_capacity(bodies.len() + 1);
    if plain {
        statements.push(SqlStatement {
            sql: host.dialect().pick(&CHECKPOINT_CLEAR),
            params: vec![scope],
        });
    }
    let save = if plain {
        &CHECKPOINT_INSERT
    } else {
        &CHECKPOINT_SAVE
    };
    for (number, body) in numbers.iter().zip(&bodies) {
        statements.push(SqlStatement {
            sql: host.dialect().pick(save),
            params: vec![scope, number, &parts, &seq, &checkpoint.version, body],
        });
    }
    if !plain {
        statements.push(SqlStatement {
            sql: host.dialect().pick(&CHECKPOINT_PRUNE),
            params: vec![scope, &seq, &parts],
        });
    }
    host.transaction("turn_log_save_checkpoint", &statements)
        .await
        .map(drop)
}

/// Splits a body into pieces of at most limit bytes, each ending on a char boundary; an empty
/// body is one empty piece.
fn split(body: &str, limit: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = body;
    loop {
        if rest.len() <= limit {
            pieces.push(rest);
            return pieces;
        }
        let mut at = limit.max(1);
        while !rest.is_char_boundary(at) {
            at -= 1;
        }
        if at == 0 {
            at = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let (piece, tail) = rest.split_at(at);
        pieces.push(piece);
        rest = tail;
    }
}

/// Joins a checkpoint's rows, in part order, into one; none when the scope has no checkpoint
/// or its rows don't make one whole checkpoint.
fn joined(rows: Vec<Vec<Option<String>>>) -> Result<Option<StoredCheckpoint>, StoreError> {
    let total = rows.len() as u64;
    let mut joined: Option<StoredCheckpoint> = None;
    for (index, cells) in rows.into_iter().enumerate() {
        let count = cells.len();
        let Ok(
            [
                Some(part),
                Some(parts),
                Some(seq),
                Some(version),
                Some(body),
            ],
        ) = <[Option<String>; 5]>::try_from(cells)
        else {
            return Err(invalid(format!("checkpoint row with {count} cells")));
        };
        let number = |text: &str| {
            text.parse::<u64>()
                .map_err(|error| invalid(format!("checkpoint {text}: {error}")))
        };
        let (part, parts, seq) = (number(&part)?, number(&parts)?, number(&seq)?);
        if part != index as u64 || parts != total {
            return Ok(None);
        }
        match &mut joined {
            None => {
                joined = Some(StoredCheckpoint { seq, version, body });
            }
            Some(whole) if whole.seq == seq && whole.version == version => {
                whole.body.push_str(&body);
            }
            Some(_) => return Ok(None),
        }
    }
    Ok(joined)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryWrites {
    pub bytes: u64,
    pub rows: u64,
}

#[derive(Clone, Default)]
struct Memory {
    rows: nanocode_sync::OrdMap<(Arc<str>, u64), Arc<str>>,
    checkpoints: nanocode_sync::OrdMap<Arc<str>, Arc<StoredCheckpoint>>,
    writes: MemoryWrites,
}

#[derive(Default)]
pub struct MemoryLog {
    memory: Atom<Memory>,
}

impl MemoryLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn writes(&self) -> MemoryWrites {
        self.memory.read(|memory| memory.writes)
    }

    #[must_use]
    pub fn copied(&self) -> Self {
        let memory = self.memory.read(Clone::clone);
        Self {
            memory: Atom::new(memory),
        }
    }

    /// Every row and checkpoint this log holds, scope by scope in order, so a test can save the
    /// log and open the same bytes again with [`MemoryLog::imaged`].
    #[must_use]
    pub fn image(&self) -> (Vec<(String, ScopeRows)>, Vec<(String, StoredCheckpoint)>) {
        self.memory.read(|memory| {
            let mut scopes: Vec<(String, ScopeRows)> = Vec::new();
            for ((scope, seq), body) in memory.rows.iter() {
                if scopes.last().is_none_or(|(last, _)| **last != **scope) {
                    scopes.push((scope.to_string(), Vec::new()));
                }
                if let Some((_, rows)) = scopes.last_mut() {
                    rows.push((*seq, body.to_string()));
                }
            }
            let checkpoints = memory
                .checkpoints
                .iter()
                .map(|(scope, saved)| (scope.to_string(), (**saved).clone()))
                .collect();
            (scopes, checkpoints)
        })
    }

    /// A log holding the rows and checkpoints an [`MemoryLog::image`] saved.
    #[must_use]
    pub fn imaged(
        scopes: Vec<(String, ScopeRows)>,
        checkpoints: Vec<(String, StoredCheckpoint)>,
    ) -> Self {
        let memory = Memory {
            rows: scopes
                .into_iter()
                .flat_map(|(scope, rows)| {
                    let scope: Arc<str> = Arc::from(scope);
                    rows.into_iter()
                        .map(move |(seq, body)| ((Arc::clone(&scope), seq), Arc::from(body)))
                })
                .collect(),
            checkpoints: checkpoints
                .into_iter()
                .map(|(scope, saved)| (Arc::from(scope), Arc::new(saved)))
                .collect(),
            writes: MemoryWrites::default(),
        };
        Self {
            memory: Atom::new(memory),
        }
    }

    pub fn truncate(&self, seq: u64) {
        self.memory.update(|memory| {
            memory.rows = memory
                .rows
                .iter()
                .filter(|((_, row), _)| *row <= seq)
                .map(|(key, body)| (key.clone(), Arc::clone(body)))
                .collect();
        });
    }
}

impl LogHost for MemoryLog {
    fn call_bound(&self) -> Option<std::time::Duration> {
        None
    }

    fn scan<'a>(
        &'a self,
        scope: &'a str,
        from: u64,
        to: u64,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>> {
        let rows = self.memory.read(|memory| {
            let scope: Arc<str> = Arc::from(scope);
            memory
                .rows
                .range((Arc::clone(&scope), from)..(scope, to))
                .map(|((_, seq), body)| (*seq, body.to_string()))
                .collect()
        });
        Box::pin(async move { Ok(rows) })
    }

    fn load<'a>(
        &'a self,
        scope: &'a str,
    ) -> StoreFuture<'a, Result<Vec<(u64, String)>, StoreError>> {
        let rows = self.memory.read(|memory| {
            let scope: Arc<str> = Arc::from(scope);
            let mut rows = Vec::new();
            for ((_, seq), body) in memory
                .rows
                .range((Arc::clone(&scope), 0)..=(scope, u64::MAX))
                .rev()
            {
                rows.push((*seq, body.to_string()));
                if crate::stamps::tag(body) == Some(crate::codec::SNAPSHOT) {
                    break;
                }
            }
            rows.reverse();
            rows
        });
        Box::pin(async move { Ok(rows) })
    }

    fn append<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.append_compacting(
            scope,
            rows,
            Compaction {
                archived: &[],
                dropped: 0..0,
                superseded: &[],
            },
        )
    }

    fn append_compacting<'a>(
        &'a self,
        scope: &'a str,
        rows: &'a [(u64, String)],
        compaction: Compaction<'a>,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let scope = Arc::<str>::from(scope);
        assert!(
            rows.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "an append's rows rise in seq"
        );
        let result = self.memory.update(|memory| {
            let holes = crate::sim::mutated(crate::sim::Mutation::AppendsIntoHoles);
            let taken = |seq: u64| {
                let from = (Arc::clone(&scope), seq);
                if holes {
                    memory.rows.contains_key(&from)
                } else {
                    memory
                        .rows
                        .range(from..=(Arc::clone(&scope), u64::MAX))
                        .next()
                        .is_some()
                }
            };
            if rows.iter().any(|(seq, _)| taken(*seq)) {
                return Err(StoreError::Fenced);
            }
            for (seq, body) in rows.iter().chain(compaction.archived) {
                memory
                    .rows
                    .insert((Arc::clone(&scope), *seq), Arc::from(body.as_str()));
                memory.writes.rows += 1;
                memory.writes.bytes += body.len() as u64;
            }
            for seq in std::iter::once(&compaction.dropped)
                .chain(compaction.superseded)
                .flat_map(Clone::clone)
            {
                memory.rows.remove(&(Arc::clone(&scope), seq));
            }
            Ok(())
        });
        Box::pin(async move { result })
    }

    fn extend<'a>(
        &'a self,
        scope: &'a str,
        extension: Extension<'a>,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        let scope = Arc::<str>::from(scope);
        let result = self.memory.update(|memory| {
            let moved = (Arc::clone(&scope), extension.seq);
            if memory.rows.contains_key(&moved) {
                return Err(StoreError::Fenced);
            }
            let past = (Arc::clone(&scope), extension.row + 1)..=(Arc::clone(&scope), u64::MAX);
            if memory.rows.range(past).next().is_some()
                && !crate::sim::mutated(crate::sim::Mutation::AppendsIntoHoles)
            {
                return Err(StoreError::Fenced);
            }
            let row = (Arc::clone(&scope), extension.row);
            let Some(body) = memory.rows.get(&row) else {
                return Err(StoreError::Fenced);
            };
            let Some(kept) = body.len().checked_sub(extension.cut) else {
                return Err(StoreError::Backend(format!(
                    "turn log row {} is shorter than its {}-byte seal",
                    extension.row, extension.cut
                )));
            };
            let body = format!("{}{}", &body[..kept], extension.tail);
            memory.rows.remove(&row);
            memory.writes.rows += 1;
            memory.writes.bytes += body.len() as u64;
            memory.rows.insert(moved, Arc::from(body));
            Ok(())
        });
        Some(Box::pin(async move { result }))
    }

    fn checkpoint<'a>(
        &'a self,
        scope: &'a str,
    ) -> Option<StoreFuture<'a, Result<Option<StoredCheckpoint>, StoreError>>> {
        let found = self
            .memory
            .read(|memory| memory.checkpoints.get(scope).map(|saved| (**saved).clone()));
        Some(Box::pin(async move { Ok(found) }))
    }

    fn save_checkpoint<'a>(
        &'a self,
        scope: &'a str,
        checkpoint: &'a StoredCheckpoint,
    ) -> Option<StoreFuture<'a, Result<(), StoreError>>> {
        let saved = Arc::new(checkpoint.clone());
        self.memory.update(|memory| {
            if memory
                .checkpoints
                .get(scope)
                .is_some_and(|kept| kept.seq > saved.seq)
            {
                return;
            }
            memory
                .checkpoints
                .insert(Arc::from(scope), Arc::clone(&saved));
        });
        Some(Box::pin(async move { Ok(()) }))
    }
}
