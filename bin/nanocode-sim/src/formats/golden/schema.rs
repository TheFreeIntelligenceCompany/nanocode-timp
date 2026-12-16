use std::{sync::Mutex, time::Duration};

use nanocode::session_host::SessionLog;
use nanocode_digest::blake3;
use nanocode_durability_core::{
    Schema, Sql, SqlDialect, SqlRow, SqlStatement, SqlStore, StoreError, StoreFuture,
    migrate_format,
};
use nanocode_mcp_events::SqlMcpStore;
use nanocode_sync::block_on;
use nanocode_tool_runtime::remote::accept::SqlRequests;
use nanocode_turnlog::{SqlLog, parted::SqlParts};

use super::Family;

pub(super) const FAMILY: Family = Family {
    name: "sql_schema",
    versions,
    write,
    read,
};

const DIALECTS: [(SqlDialect, &str); 2] = [
    (SqlDialect::Sqlite, "sqlite"),
    (SqlDialect::Postgres, "postgres"),
];
const READ_FORMAT: &str = "FROM nanocode_formats WHERE component";
const LOCK_TIMEOUT: &str = "set_config('lock_timeout'";
const SEPARATOR: char = '.';

fn schemas() -> Vec<Schema> {
    let mut schemas = vec![
        SqlStore::<dyn Sql>::SCHEMA,
        SqlLog::<dyn Sql>::SCHEMA,
        SqlParts::<dyn Sql>::SCHEMA,
        nanocode_workspace_fs::SqlStore::SCHEMA,
        nanocode_scope::SqlCheckpoints::<dyn Sql>::SCHEMA,
        SqlRequests::SCHEMA,
        nanocode_gatelog::SqlGates::<dyn Sql>::SCHEMA,
        nanocode_gatelog::SqlGates::<dyn Sql>::LOG_SCHEMA,
        nanocode_gatelog::ShardGates::<dyn Sql>::SCHEMA,
        SqlMcpStore::<dyn Sql>::SCHEMA,
    ];
    schemas.extend(SessionLog::<dyn Sql>::SCHEMAS);
    schemas
}

fn versions() -> Vec<String> {
    schemas()
        .into_iter()
        .flat_map(|schema| {
            (1..=schema.migrations.len())
                .map(move |count| format!("{}{SEPARATOR}{count}", schema.component))
        })
        .collect()
}

fn parsed(version: &str) -> Result<(Schema, usize), String> {
    let (component, count) = version
        .rsplit_once(SEPARATOR)
        .ok_or_else(|| format!("{version} names no migration count"))?;
    let count: usize = count
        .parse()
        .map_err(|error| format!("{version}: {error}"))?;
    let schema = schemas()
        .into_iter()
        .find(|schema| schema.component == component)
        .ok_or_else(|| format!("no component {component} migrates any more"))?;
    if count > schema.migrations.len() {
        return Err(format!(
            "{component} has {} migrations, fewer than the {count} a database ran",
            schema.migrations.len()
        ));
    }
    Ok((schema, count))
}

/// A fresh database: no component has a format yet, every column an adoption probes is present,
/// and every statement the migration runner sends that changes the database is kept in order
/// (reads are how the runner asks, not the schema).
struct Recorder {
    dialect: SqlDialect,
    sent: Mutex<Vec<String>>,
}

impl Recorder {
    fn answer(&self, statements: &[SqlStatement<'_>]) -> Vec<Vec<SqlRow>> {
        let mut sent = self.sent.lock().expect("the recorder is never poisoned");
        statements
            .iter()
            .map(|statement| {
                if statement.sql.starts_with("SELECT") {
                    return if statement.sql.contains(READ_FORMAT)
                        || statement.sql.contains(LOCK_TIMEOUT)
                    {
                        Vec::new()
                    } else {
                        vec![vec![Some("1".to_owned())]]
                    };
                }
                sent.push(if statement.params.is_empty() {
                    statement.sql.to_owned()
                } else {
                    format!("{} -- {}", statement.sql, statement.params.join(", "))
                });
                Vec::new()
            })
            .collect()
    }
}

impl Sql for Recorder {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        let answer = self.answer(statements);
        Box::pin(async move { Ok(answer) })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> SqlDialect {
        self.dialect
    }
}

fn rendered(schema: Schema, count: usize) -> Result<String, String> {
    let migrations = &schema.migrations[..count];
    let mut text = format!("sql_schema {} {count}\n", schema.component);
    for (dialect, name) in DIALECTS {
        let recorder = Recorder {
            dialect,
            sent: Mutex::new(Vec::new()),
        };
        block_on(migrate_format(&recorder, schema.component, migrations))
            .map_err(|error| format!("{name}: {error}"))?;
        text.push_str(&format!("{name}\n"));
        for sql in recorder
            .sent
            .into_inner()
            .expect("the recorder is never poisoned")
        {
            text.push_str(&format!("  {sql}\n"));
        }
        for (at, migration) in migrations.iter().enumerate() {
            if let Some(adopt) = migration.adopt {
                let index = dialect as usize;
                text.push_str(&format!(
                    "{name} adopt {}\n  probe {}\n  add {}\n",
                    at + 1,
                    adopt.probe[index],
                    adopt.add[index]
                ));
            }
        }
    }
    Ok(text)
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    let (schema, count) = parsed(version)?;
    rendered(schema, count).map(String::into_bytes)
}

fn read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let (schema, count) = parsed(version)?;
    let frozen = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let now = rendered(schema, count)?;
    if let Some((line, (was, is))) = frozen
        .lines()
        .zip(now.lines())
        .enumerate()
        .find(|(_, (was, is))| was != is)
    {
        return Err(format!(
            "the first {count} migrations of {} changed at line {}: froze {was:?}, now {is:?}; append a migration instead",
            schema.component,
            line + 1
        ));
    }
    if frozen.len() != now.len() {
        return Err(format!(
            "the first {count} migrations of {} send {} statement bytes, froze {}; append a migration instead",
            schema.component,
            now.len(),
            frozen.len()
        ));
    }
    let mut lines = vec![format!("sql_schema {} {count}", schema.component)];
    for (_, name) in DIALECTS {
        let section: Vec<&str> = now
            .split(&format!("{name}\n"))
            .nth(1)
            .unwrap_or_default()
            .lines()
            .take_while(|line| line.starts_with("  "))
            .collect();
        lines.push(format!(
            "{name} statements {} {}",
            section.len(),
            blake3(section.join("\n").as_bytes()).to_hex().as_str()
        ));
    }
    Ok(lines.join("\n") + "\n")
}
