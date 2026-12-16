use nanocode_durability_core::{Sql, SqlAccess, SqlDialect, SqlStatement, StoreFuture};
use nanocode_log_query::{LogIndexWriter, LogQueryError, MemoryLogIndex, ProjectedBatch};
use nanocode_partitions::Partition;
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::Atom;
use std::{collections::BTreeMap, sync::Arc};

const READ_CURSOR_SQLITE: &str = "SELECT CAST(pos AS TEXT) FROM nanocode_log_cursor WHERE part = CAST(?1 AS INTEGER) AND reader = ?2";
const READ_CURSOR_PG: &str = "SELECT CAST(pos AS TEXT) FROM nanocode_log_cursor WHERE part = CAST($1::text AS INTEGER) AND reader = $2::text";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectedStats {
    pub entries: u64,
    pub scopes: u64,
    pub events: u64,
    pub last_pos: u64,
}

pub trait LogSink: MaybeSend + MaybeSync {
    fn cursor<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
    ) -> StoreFuture<'a, Result<u64, LogQueryError>>;

    fn flush<'a>(&'a self, batch: &'a ProjectedBatch)
    -> StoreFuture<'a, Result<(), LogQueryError>>;

    fn advance<'a>(
        &'a self,
        part: Partition,
        _reader: &'a str,
        pos: u64,
    ) -> StoreFuture<'a, Result<(), LogQueryError>>;

    fn commit<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
        batch: &'a ProjectedBatch,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            self.flush(batch).await?;
            self.advance(part, reader, pos).await
        })
    }
}

pub trait LogCatchUp: Send + Sync {
    fn catch_up<'a>(&'a self, scope: Option<&'a str>)
    -> StoreFuture<'a, Result<(), LogQueryError>>;
}

pub struct SqlLogSink {
    sql: Arc<dyn Sql>,
}

impl SqlLogSink {
    #[must_use]
    pub const fn new(sql: Arc<dyn Sql>) -> Self {
        Self { sql }
    }
}

impl LogSink for SqlLogSink {
    fn cursor<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
    ) -> StoreFuture<'a, Result<u64, LogQueryError>> {
        Box::pin(async move {
            let part_text = part.0.to_string();
            let query = match self.sql.dialect() {
                SqlDialect::Sqlite => READ_CURSOR_SQLITE,
                SqlDialect::Postgres => READ_CURSOR_PG,
            };
            let statement = SqlStatement {
                sql: query,
                params: vec![part_text.as_str(), reader],
            };
            let rows = self
                .sql
                .run(SqlAccess::Read, "log_query.cursor", &[statement])
                .await?;
            let pos = rows
                .first()
                .and_then(|set| set.first())
                .and_then(|row| row.first())
                .and_then(Option::as_deref)
                .and_then(|text| text.parse::<u64>().ok())
                .unwrap_or(0);
            Ok(pos)
        })
    }

    fn flush<'a>(
        &'a self,
        batch: &'a ProjectedBatch,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move { LogIndexWriter::flush_batch(self.sql.as_ref(), batch).await })
    }

    fn advance<'a>(
        &'a self,
        _part: Partition,
        _reader: &'a str,
        _pos: u64,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async { Ok(()) })
    }

    fn commit<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
        batch: &'a ProjectedBatch,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            LogIndexWriter::flush_batch_at(self.sql.as_ref(), batch, part.0, reader, pos).await
        })
    }
}

#[derive(Clone)]
pub struct MemoryLogSink {
    index: MemoryLogIndex,
    cursors: Arc<Atom<BTreeMap<(u32, String), u64>>>,
}

impl MemoryLogSink {
    #[must_use]
    pub fn new(index: MemoryLogIndex) -> Self {
        Self {
            index,
            cursors: Arc::new(Atom::default()),
        }
    }

    #[must_use]
    pub const fn index(&self) -> &MemoryLogIndex {
        &self.index
    }
}

impl LogSink for MemoryLogSink {
    fn cursor<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
    ) -> StoreFuture<'a, Result<u64, LogQueryError>> {
        Box::pin(async move {
            Ok(self
                .cursors
                .read(|map| map.get(&(part.0, reader.to_owned())).copied().unwrap_or(0)))
        })
    }

    fn flush<'a>(
        &'a self,
        batch: &'a ProjectedBatch,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            self.index.apply(batch);
            Ok(())
        })
    }

    fn advance<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            self.cursors.update(|map| {
                let entry = map.entry((part.0, reader.to_owned())).or_insert(0);
                if pos > *entry {
                    *entry = pos;
                }
            });
            Ok(())
        })
    }

    fn commit<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
        batch: &'a ProjectedBatch,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            let mut should_apply = true;
            let mutate =
                crate::gate_sim::mutated(crate::gate_sim::GateMutation::ReplayNonIdempotent);
            self.cursors.update(|map| {
                let entry = map.entry((part.0, reader.to_owned())).or_insert(0);
                if pos <= *entry && !mutate {
                    should_apply = false;
                } else if pos > *entry {
                    *entry = pos;
                }
            });
            if should_apply {
                self.index.apply(batch);
            }
            Ok(())
        })
    }
}
