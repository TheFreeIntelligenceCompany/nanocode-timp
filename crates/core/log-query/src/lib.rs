mod error;
mod fold;
mod memory;
mod schema;
mod select;
pub mod sim;
mod sql;
mod store;

pub use error::LogQueryError;
pub use fold::{
    DefaultClassifier, EventRow, MAX_PAYLOAD_BYTES, MAX_TEXT_BYTES, PrefixClassifier,
    ProjectedBatch, ScopeClassifier, ScopeMeta, ScopeRow, SessionDelta, TurnDelta, append_bounded,
    bounded, field_of, text_of,
};
pub use memory::MemoryLogIndex;
pub use schema::{SCHEMA, TABLES_SUMMARY, rls_migration_sql, trigram_migration_sql};
pub use select::{
    LogSource, LogTable, Reach, RowSink, Scan, Visibility, contains_ignore_ascii_case, select,
};
pub use sql::{
    AllowAll, QueryBounds, QueryContext, QueryResult, ReadOnlySql, ReadPolicy, SessionSetup,
    StaticSetup, TenantContext, TenantPolicy, quote_identifier, validate_identifier,
    validate_readonly_sql,
};
pub use store::LogIndexWriter;
