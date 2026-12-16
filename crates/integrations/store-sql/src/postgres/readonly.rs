use crate::postgres::{PgBounds, PgError, PgPool, Pooled};
use nanocode_durability_core::{SqlDialect, SqlStatement, StoreError, StoreFuture};
use nanocode_log_query::{
    LogQueryError, QueryBounds, QueryResult, ReadOnlySql, SessionSetup, quote_identifier,
    rls_migration_sql, trigram_migration_sql, validate_readonly_sql,
};
use nanocode_platform::Elapsed;
use std::time::Duration;

const SET_LOCAL_CONFIG: &str = "SELECT set_config($1::text, $2::text, true)";

#[derive(Clone)]
pub struct PgReadOnlySql {
    pool: PgPool,
}

impl PgReadOnlySql {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn apply_rls(pool: &PgPool, role: &str) -> Result<(), LogQueryError> {
        let statements = rls_migration_sql(role)?;
        let mut connection = acquire_bounded(pool).await?;
        for statement in &statements {
            connection.simple(statement).await.map_err(pg_store_error)?;
        }
        Ok(())
    }

    pub async fn apply_trigram(pool: &PgPool, role: Option<&str>) -> Result<(), LogQueryError> {
        let statements = trigram_migration_sql(role)?;
        let mut connection = acquire_bounded(pool).await?;
        for statement in &statements {
            connection.simple(statement).await.map_err(pg_store_error)?;
        }
        Ok(())
    }

    async fn run_query(
        &self,
        setup: &SessionSetup,
        bounds: QueryBounds,
        sql: &str,
        params: &[&str],
    ) -> Result<QueryResult, LogQueryError> {
        setup.validate()?;
        bounds.validate()?;
        validate_readonly_sql(sql)?;

        let mut connection = acquire_bounded(&self.pool).await?;
        let key = connection.cancel_key();
        let pg_bounds = PgBounds {
            statement: bounds.statement_timeout,
            lock: bounds.lock_timeout,
            idle_in_transaction: bounds.idle_in_transaction,
        };
        let setup_sql = build_setup_sql(setup)?;
        let answered = nanocode_platform::timeout(
            bounds.statement_timeout,
            connection.query_readonly(
                &setup_sql,
                &setup.settings,
                pg_bounds,
                bounds.work_mem_kb,
                bounds.max_rows,
                bounds.max_bytes,
                sql,
                params,
            ),
        )
        .await;
        match answered {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => {
                if !connection.is_ready() {
                    connection.discard();
                }
                Err(map_pg_error(error))
            }
            Err(Elapsed) => {
                cancel_and_discard(&self.pool, connection, &key).await;
                Err(LogQueryError::Store(StoreError::Unanswered {
                    call: "log_query.readonly",
                    scope: String::new(),
                    within_ms: u64::try_from(bounds.statement_timeout.as_millis())
                        .unwrap_or(u64::MAX),
                }))
            }
        }
    }
}

impl ReadOnlySql for PgReadOnlySql {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::Postgres
    }

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>> {
        Box::pin(async move { self.run_query(setup, bounds, sql, params).await })
    }
}

pub(super) fn set_local_config_statement<'a>(key: &'a str, value: &'a str) -> SqlStatement<'a> {
    SqlStatement {
        sql: SET_LOCAL_CONFIG,
        params: vec![key, value],
    }
}

fn build_setup_sql(setup: &SessionSetup) -> Result<Vec<String>, LogQueryError> {
    let mut statements = Vec::new();
    if let Some(role) = &setup.role {
        let quoted = quote_identifier(role)?;
        statements.push(format!("SET LOCAL ROLE {quoted}"));
    }
    if !setup.search_path.is_empty() {
        let mut quoted = Vec::with_capacity(setup.search_path.len());
        for schema in &setup.search_path {
            quoted.push(quote_identifier(schema)?);
        }
        statements.push(format!("SET LOCAL search_path = {}", quoted.join(", ")));
    }
    Ok(statements)
}

async fn acquire_bounded(pool: &PgPool) -> Result<Pooled, LogQueryError> {
    let wait = pool.limits().acquire;
    match nanocode_platform::timeout(wait, pool.acquire()).await {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(error)) => Err(pg_store_error(error)),
        Err(Elapsed) => Err(LogQueryError::Store(StoreError::Busy)),
    }
}

async fn cancel_and_discard(pool: &PgPool, connection: Pooled, key: &crate::PgCancel) {
    let wait = pool.limits().acquire.min(Duration::from_secs(5));
    let _ = nanocode_platform::timeout(wait, pool.cancel(key)).await;
    connection.discard();
}

fn pg_store_error(error: PgError) -> LogQueryError {
    LogQueryError::Store(StoreError::Backend(error.to_string()))
}

fn map_pg_error(error: PgError) -> LogQueryError {
    match error {
        PgError::Database(db) if db.code == "25006" => LogQueryError::Rejected(format!(
            "read-only transaction refused write: {}",
            db.message
        )),
        PgError::Database(db) if db.code == "42501" => {
            LogQueryError::Policy(format!("permission denied: {}", db.message))
        }
        PgError::Database(db) if db.code == "57014" => LogQueryError::Store(StoreError::Backend(
            format!("query cancelled: {}", db.message),
        )),
        PgError::Database(db) if db.code == "55P03" => {
            LogQueryError::Store(StoreError::Backend(format!("lock timeout: {}", db.message)))
        }
        other => pg_store_error(other),
    }
}
