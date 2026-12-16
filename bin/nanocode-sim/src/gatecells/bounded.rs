use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError, StoreFuture,
};

use super::meter::Reads;
use crate::writeset::Lite;

const DO_BOUND_PARAMS: usize = 100;

pub(super) struct Bounded {
    inner: Arc<Lite>,
    calls: AtomicU64,
    bytes: AtomicU64,
}

impl Bounded {
    pub(super) fn new(inner: Arc<Lite>) -> Self {
        Self {
            inner,
            calls: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    pub(super) fn reads(&self) -> Reads {
        Reads {
            calls: self.calls.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }
}

struct Counted<'s> {
    sink: &'s mut dyn SqlSink,
    bytes: &'s AtomicU64,
}

impl SqlSink for Counted<'_> {
    fn row(&mut self, statement: usize, columns: &[Option<&[u8]>]) -> Result<(), StoreError> {
        let bytes: usize = columns.iter().flatten().map(|column| column.len()).sum();
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.sink.row(statement, columns)
    }
}

impl Sql for Bounded {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.inner.transaction(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        self.inner.call_bound()
    }

    fn binary_rows(&self) -> bool {
        self.inner.binary_rows()
    }

    fn stream<'a>(
        &'a self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(statement) = statements
                .iter()
                .find(|statement| statement.params.len() > DO_BOUND_PARAMS)
            {
                return Err(StoreError::Backend(format!(
                    "{operation} binds {} parameters in one statement, more than a Durable Object's {DO_BOUND_PARAMS}",
                    statement.params.len()
                )));
            }
            if access == SqlAccess::Read {
                self.calls.fetch_add(1, Ordering::Relaxed);
            }
            let mut counted = Counted {
                sink,
                bytes: &self.bytes,
            };
            self.inner
                .stream(access, settle, operation, statements, &mut counted)
                .await
        })
    }
}
