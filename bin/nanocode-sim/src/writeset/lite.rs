use std::{sync::Arc, time::Duration};

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
    StoreFuture,
};
use nanocode_sync::Slot;
use rusqlite::{
    Connection, TransactionBehavior,
    types::{Value, ValueRef},
};

pub(crate) struct Lite(Slot<Connection>);

type Each<'a> = dyn FnMut(usize, &[Option<&[u8]>]) -> Result<(), StoreError> + 'a;

impl Lite {
    pub(crate) fn open() -> Result<Arc<Self>, String> {
        Connection::open_in_memory()
            .map(|connection| Arc::new(Self(Slot::new(Some(connection)))))
            .map_err(|error| format!("open the sim SQLite: {error}"))
    }

    pub(crate) fn open_at(path: &std::path::Path) -> Result<Arc<Self>, String> {
        let connection = Connection::open(path)
            .map_err(|error| format!("open the sim SQLite at {}: {error}", path.display()))?;
        // Use DELETE journal mode rather than WAL so on-disk database bytes are deterministic
        // across identical seeds (SQLite WAL headers contain OS-random 64-bit salts).
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA synchronous=OFF; PRAGMA cache_size=-1024;",
            )
            .map_err(|error| format!("configure sim SQLite: {error}"))?;
        Ok(Arc::new(Self(Slot::new(Some(connection)))))
    }

    fn batch(&self, statements: &[(&str, Vec<Value>)], each: &mut Each<'_>) -> Result<(), StoreError> {
        let mut connection = self
            .0
            .take()
            .expect("the sim SQLite connection is home between batches");
        let answer = batch(&mut connection, statements, each);
        assert!(
            self.0.put(connection).is_none(),
            "the sim SQLite connection has one home"
        );
        answer
    }
}

fn batch(
    connection: &mut Connection,
    statements: &[(&str, Vec<Value>)],
    each: &mut Each<'_>,
) -> Result<(), StoreError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(backend)?;
    for (at, (sql, params)) in statements.iter().enumerate() {
        let mut prepared = transaction.prepare_cached(sql).map_err(backend)?;
        let columns = prepared.column_count();
        let mut rows = prepared
            .query(rusqlite::params_from_iter(params.iter()))
            .map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let cells = (0..columns)
                .map(|column| row.get_ref(column).map(cell).map_err(backend))
                .collect::<Result<Vec<_>, _>>()?;
            let cells: Vec<Option<&[u8]>> = cells.iter().map(Option::as_deref).collect();
            each(at, &cells)?;
        }
    }
    transaction.commit().map_err(backend)
}

fn cell(value: ValueRef<'_>) -> Option<Vec<u8>> {
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(number) => Some(number.to_string().into_bytes()),
        ValueRef::Real(number) => Some(number.to_string().into_bytes()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(bytes.to_vec()),
    }
}

fn backend(error: rusqlite::Error) -> StoreError {
    StoreError::Backend(error.to_string())
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn hex_array(values: &[&[u8]]) -> String {
    let mut text = String::from("[");
    for (at, bytes) in values.iter().enumerate() {
        if at > 0 {
            text.push(',');
        }
        text.push('"');
        for byte in *bytes {
            text.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            text.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
        }
        text.push('"');
    }
    text.push(']');
    text
}

fn bound(param: &SqlParam<'_>) -> Value {
    match *param {
        SqlParam::Text(text) => Value::Text(text.to_owned()),
        SqlParam::Int(value) => Value::Integer(value),
        SqlParam::Bytes(bytes) => Value::Blob(bytes.to_vec()),
        SqlParam::BytesArray(values) => Value::Text(hex_array(values)),
    }
}

impl Sql for Lite {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        let owned: Vec<(&str, Vec<Value>)> = statements
            .iter()
            .map(|statement| {
                let params = statement
                    .params
                    .iter()
                    .map(|&param| Value::Text(param.to_owned()));
                (statement.sql, params.collect())
            })
            .collect();
        let mut results: Vec<Vec<SqlRow>> = vec![Vec::new(); statements.len()];
        let mut collect = |at: usize, cells: &[Option<&[u8]>]| {
                let row = cells
                    .iter()
                    .map(|cell| {
                        cell.map(|bytes| {
                            std::str::from_utf8(bytes).map(str::to_owned).map_err(|error| {
                                StoreError::Backend(format!(
                                    "a SQLite column is not UTF-8 text: {error}"
                                ))
                            })
                        })
                        .transpose()
                    })
                    .collect::<Result<SqlRow, _>>()?;
            results[at].push(row);
            Ok(())
        };
        let answer = self.batch(&owned, &mut collect);
        drop(collect);
        let answer = answer.map(|()| results);
        Box::pin(async move { answer })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn binary_rows(&self) -> bool {
        true
    }

    fn stream<'a>(
        &'a self,
        _access: SqlAccess,
        _settle: Settle,
        _operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        let owned: Vec<(&str, Vec<Value>)> = statements
            .iter()
            .map(|statement| (statement.sql, statement.params.iter().map(bound).collect()))
            .collect();
        let answer = self.batch(&owned, &mut |at, cells| sink.row(at, cells));
        Box::pin(async move { answer })
    }
}
