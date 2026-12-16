use std::{collections::BTreeSet, sync::Arc};

use nanocode_durability_core::{
    Migrated, Migration, Schema, Settle, Sql, SqlAccess, SqlDialect, SqlRow, SqlStatement,
    StoreError, migrate_format,
};
use nanocode_mcp::{DeliveryMode, DetailedTask, protocol::JsonObject};
use nanocode_platform::unix_millis;
use serde_json::{Value, json};

use crate::{
    sim::{Mutation, mutated},
    traits::{McpEventSink, McpStateStore},
    types::{
        EventInsertOutcome, EventKind, IncomingEvent, McpDelivery, McpFuture, McpSinkError,
        McpStoreError, StoredMcpEvent, SubscriptionRecord, SubscriptionStatus, TaskRecord,
    },
};

pub const NOTIFY_CHANNEL: &str = "nc_events";
const COMPONENT: &str = "mcp_events";

type Dialects = [&'static str; 2];

const CREATE_SUBSCRIPTIONS: Dialects = [
    "CREATE TABLE IF NOT EXISTS nc_mcp_subscriptions (sub_key TEXT PRIMARY KEY, server TEXT NOT NULL, principal TEXT NOT NULL, event_name TEXT NOT NULL, arguments_json TEXT NOT NULL, mode TEXT NOT NULL, webhook_id TEXT, webhook_url TEXT, secret_ref TEXT, cursor TEXT, status TEXT NOT NULL, next_poll_ms INTEGER NOT NULL, refresh_before_ms INTEGER, heartbeat_ms INTEGER, lease_holder TEXT, lease_until_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nc_mcp_subscriptions (sub_key TEXT PRIMARY KEY, server TEXT NOT NULL, principal TEXT NOT NULL, event_name TEXT NOT NULL, arguments_json TEXT NOT NULL, mode TEXT NOT NULL, webhook_id TEXT, webhook_url TEXT, secret_ref TEXT, cursor TEXT, status TEXT NOT NULL, next_poll_ms BIGINT NOT NULL, refresh_before_ms BIGINT, heartbeat_ms BIGINT, lease_holder TEXT, lease_until_ms BIGINT NOT NULL, updated_at_ms BIGINT NOT NULL)",
];
const INDEX_SUBSCRIPTIONS_POLL: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_mcp_subscriptions_poll ON nc_mcp_subscriptions (status, next_poll_ms)",
    "CREATE INDEX IF NOT EXISTS nc_mcp_subscriptions_poll ON nc_mcp_subscriptions (status, next_poll_ms)",
];
const INDEX_SUBSCRIPTIONS_WEBHOOK: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_mcp_subscriptions_webhook ON nc_mcp_subscriptions (webhook_id)",
    "CREATE INDEX IF NOT EXISTS nc_mcp_subscriptions_webhook ON nc_mcp_subscriptions (webhook_id) WHERE webhook_id IS NOT NULL",
];
const CREATE_TASKS: Dialects = [
    "CREATE TABLE IF NOT EXISTS nc_mcp_tasks (task_id TEXT PRIMARY KEY, scope TEXT NOT NULL, call_id TEXT NOT NULL, server TEXT NOT NULL, tool_name TEXT NOT NULL, status TEXT NOT NULL, state_json TEXT NOT NULL, answered_keys_json TEXT NOT NULL, next_poll_ms INTEGER, ttl_deadline_ms INTEGER, updated_at_ms INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nc_mcp_tasks (task_id TEXT PRIMARY KEY, scope TEXT NOT NULL, call_id TEXT NOT NULL, server TEXT NOT NULL, tool_name TEXT NOT NULL, status TEXT NOT NULL, state_json TEXT NOT NULL, answered_keys_json TEXT NOT NULL, next_poll_ms BIGINT, ttl_deadline_ms BIGINT, updated_at_ms BIGINT NOT NULL)",
];
const INDEX_TASKS_POLL: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_mcp_tasks_poll ON nc_mcp_tasks (status, next_poll_ms)",
    "CREATE INDEX IF NOT EXISTS nc_mcp_tasks_poll ON nc_mcp_tasks (status, next_poll_ms)",
];
const INDEX_TASKS_SCOPE: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_mcp_tasks_scope ON nc_mcp_tasks (scope)",
    "CREATE INDEX IF NOT EXISTS nc_mcp_tasks_scope ON nc_mcp_tasks (scope)",
];
const CREATE_EVENTS: Dialects = [
    "CREATE TABLE IF NOT EXISTS nc_events (seq INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, subscription_key TEXT NOT NULL, event_id TEXT NOT NULL, server TEXT NOT NULL, name TEXT NOT NULL, occurred_at_ms INTEGER NOT NULL, received_at_ms INTEGER NOT NULL, payload_json TEXT NOT NULL, cursor TEXT, UNIQUE(subscription_key, event_id))",
    "CREATE TABLE IF NOT EXISTS nc_events (seq BIGSERIAL PRIMARY KEY, kind TEXT NOT NULL, subscription_key TEXT NOT NULL, event_id TEXT NOT NULL, server TEXT NOT NULL, name TEXT NOT NULL, occurred_at_ms BIGINT NOT NULL, received_at_ms BIGINT NOT NULL, payload_json TEXT NOT NULL, cursor TEXT, UNIQUE(subscription_key, event_id))",
];
const INDEX_EVENTS_SUB: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_events_sub ON nc_events (subscription_key, seq)",
    "CREATE INDEX IF NOT EXISTS nc_events_sub ON nc_events (subscription_key, seq)",
];
const INDEX_EVENTS_SERVER: Dialects = [
    "CREATE INDEX IF NOT EXISTS nc_events_server ON nc_events (server, name, seq)",
    "CREATE INDEX IF NOT EXISTS nc_events_server ON nc_events (server, name, seq)",
];
const CREATE_CURSORS: Dialects = [
    "CREATE TABLE IF NOT EXISTS nc_event_cursors (reader TEXT PRIMARY KEY, seq INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nc_event_cursors (reader TEXT PRIMARY KEY, seq BIGINT NOT NULL, updated_at_ms BIGINT NOT NULL)",
];

const SCHEMA_SQLITE: &[&str] = &[
    CREATE_SUBSCRIPTIONS[0],
    INDEX_SUBSCRIPTIONS_POLL[0],
    INDEX_SUBSCRIPTIONS_WEBHOOK[0],
    CREATE_TASKS[0],
    INDEX_TASKS_POLL[0],
    INDEX_TASKS_SCOPE[0],
    CREATE_EVENTS[0],
    INDEX_EVENTS_SUB[0],
    INDEX_EVENTS_SERVER[0],
    CREATE_CURSORS[0],
];
const SCHEMA_POSTGRES: &[&str] = &[
    CREATE_SUBSCRIPTIONS[1],
    INDEX_SUBSCRIPTIONS_POLL[1],
    INDEX_SUBSCRIPTIONS_WEBHOOK[1],
    CREATE_TASKS[1],
    INDEX_TASKS_POLL[1],
    INDEX_TASKS_SCOPE[1],
    CREATE_EVENTS[1],
    INDEX_EVENTS_SUB[1],
    INDEX_EVENTS_SERVER[1],
    CREATE_CURSORS[1],
];
const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [SCHEMA_SQLITE, SCHEMA_POSTGRES],
    adopt: None,
}];

const UPSERT_SUBSCRIPTION: Dialects = [
    "INSERT INTO nc_mcp_subscriptions (sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, next_poll_ms, refresh_before_ms, heartbeat_ms, lease_holder, lease_until_ms, updated_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULLIF(?7, ''), NULLIF(?8, ''), NULLIF(?9, ''), NULLIF(?10, ''), ?11, CAST(?12 AS INTEGER), CASE WHEN ?13 = '' THEN NULL ELSE CAST(?13 AS INTEGER) END, CASE WHEN ?14 = '' THEN NULL ELSE CAST(?14 AS INTEGER) END, NULLIF(?15, ''), CAST(?16 AS INTEGER), CAST(?17 AS INTEGER)) ON CONFLICT (sub_key) DO UPDATE SET server = excluded.server, principal = excluded.principal, event_name = excluded.event_name, arguments_json = excluded.arguments_json, mode = excluded.mode, webhook_id = excluded.webhook_id, webhook_url = excluded.webhook_url, secret_ref = excluded.secret_ref, cursor = excluded.cursor, status = excluded.status, next_poll_ms = excluded.next_poll_ms, refresh_before_ms = excluded.refresh_before_ms, heartbeat_ms = excluded.heartbeat_ms, lease_holder = excluded.lease_holder, lease_until_ms = excluded.lease_until_ms, updated_at_ms = excluded.updated_at_ms",
    "INSERT INTO nc_mcp_subscriptions (sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, next_poll_ms, refresh_before_ms, heartbeat_ms, lease_holder, lease_until_ms, updated_at_ms) VALUES ($1::text, $2::text, $3::text, $4::text, $5::text, $6::text, NULLIF($7::text, ''), NULLIF($8::text, ''), NULLIF($9::text, ''), NULLIF($10::text, ''), $11::text, CAST($12::text AS BIGINT), CAST(NULLIF($13::text, '') AS BIGINT), CAST(NULLIF($14::text, '') AS BIGINT), NULLIF($15::text, ''), CAST($16::text AS BIGINT), CAST($17::text AS BIGINT)) ON CONFLICT (sub_key) DO UPDATE SET server = excluded.server, principal = excluded.principal, event_name = excluded.event_name, arguments_json = excluded.arguments_json, mode = excluded.mode, webhook_id = excluded.webhook_id, webhook_url = excluded.webhook_url, secret_ref = excluded.secret_ref, cursor = excluded.cursor, status = excluded.status, next_poll_ms = excluded.next_poll_ms, refresh_before_ms = excluded.refresh_before_ms, heartbeat_ms = excluded.heartbeat_ms, lease_holder = excluded.lease_holder, lease_until_ms = excluded.lease_until_ms, updated_at_ms = excluded.updated_at_ms",
];
const SELECT_SUB_BY_KEY: Dialects = [
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE sub_key = ?1",
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE sub_key = $1::text",
];
const SELECT_SUB_BY_WEBHOOK: Dialects = [
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE webhook_id = ?1 LIMIT 1",
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE webhook_id = $1::text LIMIT 1",
];
const LIST_SUBS: Dialects = [
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE (?1 = '' OR status = ?1) ORDER BY sub_key",
    "SELECT sub_key, server, principal, event_name, arguments_json, mode, webhook_id, webhook_url, secret_ref, cursor, status, CAST(next_poll_ms AS TEXT), CAST(refresh_before_ms AS TEXT), CAST(heartbeat_ms AS TEXT), lease_holder, CAST(lease_until_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_subscriptions WHERE ($1::text = '' OR status = $1::text) ORDER BY sub_key",
];
const ADVANCE_SUB_CURSOR: Dialects = [
    "UPDATE nc_mcp_subscriptions SET cursor = CASE WHEN ?2 = '' THEN cursor ELSE ?2 END, next_poll_ms = CAST(?3 AS INTEGER), refresh_before_ms = CASE WHEN ?4 = '' THEN refresh_before_ms ELSE CAST(?4 AS INTEGER) END, updated_at_ms = CAST(?5 AS INTEGER) WHERE sub_key = ?1 RETURNING sub_key",
    "UPDATE nc_mcp_subscriptions SET cursor = CASE WHEN $2::text = '' THEN cursor ELSE $2::text END, next_poll_ms = CAST($3::text AS BIGINT), refresh_before_ms = CASE WHEN $4::text = '' THEN refresh_before_ms ELSE CAST($4::text AS BIGINT) END, updated_at_ms = CAST($5::text AS BIGINT) WHERE sub_key = $1::text RETURNING sub_key",
];
const TERMINATE_SUB: Dialects = [
    "UPDATE nc_mcp_subscriptions SET status = 'terminated', updated_at_ms = CAST(?2 AS INTEGER) WHERE sub_key = ?1",
    "UPDATE nc_mcp_subscriptions SET status = 'terminated', updated_at_ms = CAST($2::text AS BIGINT) WHERE sub_key = $1::text",
];
const DELETE_SUB: Dialects = [
    "DELETE FROM nc_mcp_subscriptions WHERE sub_key = ?1",
    "DELETE FROM nc_mcp_subscriptions WHERE sub_key = $1::text",
];
const CLAIM_SUB_LEASE: Dialects = [
    "UPDATE nc_mcp_subscriptions SET lease_holder = ?2, lease_until_ms = CAST(?3 AS INTEGER), updated_at_ms = CAST(?4 AS INTEGER) WHERE sub_key = ?1 AND (lease_holder IS NULL OR lease_holder = ?2 OR lease_until_ms <= CAST(?4 AS INTEGER)) RETURNING sub_key",
    "UPDATE nc_mcp_subscriptions SET lease_holder = $2::text, lease_until_ms = CAST($3::text AS BIGINT), updated_at_ms = CAST($4::text AS BIGINT) WHERE sub_key = $1::text AND (lease_holder IS NULL OR lease_holder = $2::text OR lease_until_ms <= CAST($4::text AS BIGINT)) RETURNING sub_key",
];
const INSERT_EVENT: Dialects = [
    "INSERT INTO nc_events (kind, subscription_key, event_id, server, name, occurred_at_ms, received_at_ms, payload_json, cursor) VALUES (?1, ?2, ?3, ?4, ?5, CAST(?6 AS INTEGER), CAST(?7 AS INTEGER), ?8, NULLIF(?9, '')) ON CONFLICT (subscription_key, event_id) DO NOTHING RETURNING CAST(seq AS TEXT)",
    "INSERT INTO nc_events (kind, subscription_key, event_id, server, name, occurred_at_ms, received_at_ms, payload_json, cursor) VALUES ($1::text, $2::text, $3::text, $4::text, $5::text, CAST($6::text AS BIGINT), CAST($7::text AS BIGINT), $8::text, NULLIF($9::text, '')) ON CONFLICT (subscription_key, event_id) DO NOTHING RETURNING CAST(seq AS TEXT)",
];
const NOTIFY_PG: &str = "SELECT pg_notify('nc_events', $1::text)";
const TAIL_EVENTS: Dialects = [
    "SELECT CAST(seq AS TEXT), kind, subscription_key, event_id, server, name, CAST(occurred_at_ms AS TEXT), CAST(received_at_ms AS TEXT), payload_json, cursor FROM nc_events WHERE seq > CAST(?1 AS INTEGER) ORDER BY seq ASC LIMIT CAST(?2 AS INTEGER)",
    "SELECT CAST(seq AS TEXT), kind, subscription_key, event_id, server, name, CAST(occurred_at_ms AS TEXT), CAST(received_at_ms AS TEXT), payload_json, cursor FROM nc_events WHERE seq > CAST($1::text AS BIGINT) ORDER BY seq ASC LIMIT CAST($2::text AS BIGINT)",
];
const READ_CURSOR: Dialects = [
    "SELECT CAST(seq AS TEXT) FROM nc_event_cursors WHERE reader = ?1",
    "SELECT CAST(seq AS TEXT) FROM nc_event_cursors WHERE reader = $1::text",
];
const COMMIT_CURSOR: Dialects = [
    "INSERT INTO nc_event_cursors (reader, seq, updated_at_ms) VALUES (?1, CAST(?2 AS INTEGER), CAST(?3 AS INTEGER)) ON CONFLICT (reader) DO UPDATE SET seq = MAX(nc_event_cursors.seq, excluded.seq), updated_at_ms = excluded.updated_at_ms",
    "INSERT INTO nc_event_cursors (reader, seq, updated_at_ms) VALUES ($1::text, CAST($2::text AS BIGINT), CAST($3::text AS BIGINT)) ON CONFLICT (reader) DO UPDATE SET seq = GREATEST(nc_event_cursors.seq, excluded.seq), updated_at_ms = excluded.updated_at_ms",
];
const UPSERT_TASK: Dialects = [
    "INSERT INTO nc_mcp_tasks (task_id, scope, call_id, server, tool_name, status, state_json, answered_keys_json, next_poll_ms, ttl_deadline_ms, updated_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CASE WHEN ?9 = '' THEN NULL ELSE CAST(?9 AS INTEGER) END, CASE WHEN ?10 = '' THEN NULL ELSE CAST(?10 AS INTEGER) END, CAST(?11 AS INTEGER)) ON CONFLICT (task_id) DO UPDATE SET scope = excluded.scope, call_id = excluded.call_id, server = excluded.server, tool_name = excluded.tool_name, status = excluded.status, state_json = excluded.state_json, answered_keys_json = excluded.answered_keys_json, next_poll_ms = excluded.next_poll_ms, ttl_deadline_ms = excluded.ttl_deadline_ms, updated_at_ms = excluded.updated_at_ms",
    "INSERT INTO nc_mcp_tasks (task_id, scope, call_id, server, tool_name, status, state_json, answered_keys_json, next_poll_ms, ttl_deadline_ms, updated_at_ms) VALUES ($1::text, $2::text, $3::text, $4::text, $5::text, $6::text, $7::text, $8::text, CAST(NULLIF($9::text, '') AS BIGINT), CAST(NULLIF($10::text, '') AS BIGINT), CAST($11::text AS BIGINT)) ON CONFLICT (task_id) DO UPDATE SET scope = excluded.scope, call_id = excluded.call_id, server = excluded.server, tool_name = excluded.tool_name, status = excluded.status, state_json = excluded.state_json, answered_keys_json = excluded.answered_keys_json, next_poll_ms = excluded.next_poll_ms, ttl_deadline_ms = excluded.ttl_deadline_ms, updated_at_ms = excluded.updated_at_ms",
];
const SELECT_TASK: Dialects = [
    "SELECT task_id, scope, call_id, server, tool_name, state_json, answered_keys_json, CAST(next_poll_ms AS TEXT), CAST(ttl_deadline_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_tasks WHERE task_id = ?1",
    "SELECT task_id, scope, call_id, server, tool_name, state_json, answered_keys_json, CAST(next_poll_ms AS TEXT), CAST(ttl_deadline_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_tasks WHERE task_id = $1::text",
];
const LIST_ACTIVE_TASKS: Dialects = [
    "SELECT task_id, scope, call_id, server, tool_name, state_json, answered_keys_json, CAST(next_poll_ms AS TEXT), CAST(ttl_deadline_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_tasks WHERE status IN ('working', 'input_required') AND (?1 = '' OR (next_poll_ms IS NOT NULL AND next_poll_ms <= CAST(?1 AS INTEGER))) ORDER BY next_poll_ms ASC, task_id ASC",
    "SELECT task_id, scope, call_id, server, tool_name, state_json, answered_keys_json, CAST(next_poll_ms AS TEXT), CAST(ttl_deadline_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nc_mcp_tasks WHERE status IN ('working', 'input_required') AND ($1::text = '' OR (next_poll_ms IS NOT NULL AND next_poll_ms <= CAST($1::text AS BIGINT))) ORDER BY next_poll_ms ASC, task_id ASC",
];

pub struct SqlMcpStore<H: ?Sized> {
    host: Arc<H>,
    notify: bool,
}

impl<H: Sql + ?Sized> SqlMcpStore<H> {
    pub const SCHEMA: Schema = Schema {
        component: COMPONENT,
        migrations: &MIGRATIONS,
    };

    pub fn new(host: Arc<H>, migrated: &Migrated) -> Self {
        migrated.assert_opens(COMPONENT, &MIGRATIONS);
        Self { host, notify: true }
    }

    #[must_use]
    pub const fn assumed_migrated(host: Arc<H>) -> Self {
        Self { host, notify: true }
    }

    #[must_use]
    pub const fn with_notify(mut self, notify: bool) -> Self {
        self.notify = notify;
        self
    }

    pub async fn migrate(host: &H) -> Result<(), StoreError> {
        migrate_format(host, COMPONENT, &MIGRATIONS).await
    }

    async fn send_notify(&self, payload: &str) {
        if !self.notify || self.host.dialect() != SqlDialect::Postgres {
            return;
        }
        let _ = self
            .host
            .write(
                Settle::Ordered,
                "mcp_events_notify",
                &[SqlStatement {
                    sql: NOTIFY_PG,
                    params: vec![payload],
                }],
            )
            .await;
    }
}

impl<H: Sql + Send + Sync + ?Sized + 'static> McpStateStore for SqlMcpStore<H> {
    fn upsert_subscription<'a>(
        &'a self,
        record: &'a SubscriptionRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let arguments_json = serde_json::to_string(&record.arguments)
                .map_err(|error| McpStoreError::Decode(error.to_string()))?;
            let next_poll = record.next_poll_ms.to_string();
            let refresh_before = opt_u64(record.refresh_before_ms);
            let heartbeat = opt_u64(record.heartbeat_ms);
            let lease_until = record.lease_until_ms.to_string();
            let updated_at = record.updated_at_ms.to_string();
            let webhook_id = record.webhook_id.as_deref().unwrap_or("");
            let webhook_url = record.webhook_url.as_deref().unwrap_or("");
            let secret_ref = record.secret_ref.as_deref().unwrap_or("");
            let cursor = record.cursor.as_deref().unwrap_or("");
            let lease_holder = record.lease_holder.as_deref().unwrap_or("");
            self.host
                .run(
                    SqlAccess::Write,
                    "mcp_sub_upsert",
                    &[SqlStatement {
                        sql: dialect.pick(&UPSERT_SUBSCRIPTION),
                        params: vec![
                            &record.sub_key,
                            &record.server,
                            &record.principal,
                            &record.event_name,
                            &arguments_json,
                            record.mode.as_str(),
                            webhook_id,
                            webhook_url,
                            secret_ref,
                            cursor,
                            record.status.as_str(),
                            &next_poll,
                            &refresh_before,
                            &heartbeat,
                            lease_holder,
                            &lease_until,
                            &updated_at,
                        ],
                    }],
                )
                .await?;
            Ok(())
        })
    }

    fn get_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_sub_get",
                    &[SqlStatement {
                        sql: dialect.pick(&SELECT_SUB_BY_KEY),
                        params: vec![sub_key],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.first().map(decode_subscription).transpose()
        })
    }

    fn get_subscription_by_webhook_id<'a>(
        &'a self,
        webhook_id: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_sub_by_webhook",
                    &[SqlStatement {
                        sql: dialect.pick(&SELECT_SUB_BY_WEBHOOK),
                        params: vec![webhook_id],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.first().map(decode_subscription).transpose()
        })
    }

    fn list_subscriptions<'a>(
        &'a self,
        status: Option<SubscriptionStatus>,
    ) -> McpFuture<'a, Result<Vec<SubscriptionRecord>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let filter = status.map_or("", SubscriptionStatus::as_str);
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_sub_list",
                    &[SqlStatement {
                        sql: dialect.pick(&LIST_SUBS),
                        params: vec![filter],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.iter().map(decode_subscription).collect()
        })
    }

    fn advance_subscription_cursor<'a>(
        &'a self,
        sub_key: &'a str,
        cursor: Option<&'a str>,
        next_poll_ms: u64,
        refresh_before_ms: Option<u64>,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let next_poll = next_poll_ms.to_string();
            let refresh = opt_u64(refresh_before_ms);
            let now = now_ms.to_string();
            let mut results = self
                .host
                .run(
                    SqlAccess::Write,
                    "mcp_sub_advance",
                    &[SqlStatement {
                        sql: dialect.pick(&ADVANCE_SUB_CURSOR),
                        params: vec![sub_key, cursor.unwrap_or(""), &next_poll, &refresh, &now],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            if rows.is_empty() {
                return Err(McpStoreError::NotFound(sub_key.to_owned()));
            }
            Ok(())
        })
    }

    fn set_subscription_terminated<'a>(
        &'a self,
        sub_key: &'a str,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let now = now_ms.to_string();
            self.host
                .run(
                    SqlAccess::Write,
                    "mcp_sub_terminate",
                    &[SqlStatement {
                        sql: dialect.pick(&TERMINATE_SUB),
                        params: vec![sub_key, &now],
                    }],
                )
                .await?;
            Ok(())
        })
    }

    fn delete_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            self.host
                .run(
                    SqlAccess::Write,
                    "mcp_sub_delete",
                    &[SqlStatement {
                        sql: dialect.pick(&DELETE_SUB),
                        params: vec![sub_key],
                    }],
                )
                .await?;
            Ok(())
        })
    }

    fn claim_subscription_lease<'a>(
        &'a self,
        sub_key: &'a str,
        holder: &'a str,
        now_ms: u64,
        lease_ms: u64,
    ) -> McpFuture<'a, Result<bool, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let until = now_ms.saturating_add(lease_ms).to_string();
            let now = now_ms.to_string();
            let mut results = self
                .host
                .run(
                    SqlAccess::Write,
                    "mcp_sub_lease",
                    &[SqlStatement {
                        sql: dialect.pick(&CLAIM_SUB_LEASE),
                        params: vec![sub_key, holder, &until, &now],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            Ok(!rows.is_empty())
        })
    }

    fn record_event_if_new<'a>(
        &'a self,
        event: &'a IncomingEvent,
    ) -> McpFuture<'a, Result<EventInsertOutcome, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let event_id_owned;
            let event_id = if mutated(Mutation::SkipEventDedupe) {
                event_id_owned = format!("{}:{}", event.event_id, nanocode_platform::uuid_v4());
                event_id_owned.as_str()
            } else {
                event.event_id.as_str()
            };
            let occurred = event.occurred_at_ms.to_string();
            let received = event.received_at_ms.to_string();
            let payload_json = serde_json::to_string(&event.payload)
                .map_err(|error| McpStoreError::Decode(error.to_string()))?;
            let cursor = event.cursor.as_deref().unwrap_or("");
            let mut results = self
                .host
                .run(
                    SqlAccess::Write,
                    "mcp_event_insert",
                    &[SqlStatement {
                        sql: dialect.pick(&INSERT_EVENT),
                        params: vec![
                            event.kind.as_str(),
                            &event.subscription_key,
                            event_id,
                            &event.server,
                            &event.name,
                            &occurred,
                            &received,
                            &payload_json,
                            cursor,
                        ],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            let Some(row) = rows.first() else {
                return Ok(EventInsertOutcome::Duplicate);
            };
            let seq = col_u64(row, 0, "seq")?;
            let notify_payload = format!(
                "{seq}:{}:{}:{}",
                event.kind.as_str(),
                event.server,
                event.name
            );
            self.send_notify(&notify_payload).await;
            Ok(EventInsertOutcome::Inserted { seq })
        })
    }

    fn tail_events<'a>(
        &'a self,
        after_seq: u64,
        limit: u32,
    ) -> McpFuture<'a, Result<Vec<StoredMcpEvent>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let after = after_seq.to_string();
            let limit_text = limit.to_string();
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_event_tail",
                    &[SqlStatement {
                        sql: dialect.pick(&TAIL_EVENTS),
                        params: vec![&after, &limit_text],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.iter().map(decode_event).collect()
        })
    }

    fn read_cursor<'a>(&'a self, reader: &'a str) -> McpFuture<'a, Result<u64, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_cursor_read",
                    &[SqlStatement {
                        sql: dialect.pick(&READ_CURSOR),
                        params: vec![reader],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            match rows.first() {
                Some(row) => col_u64(row, 0, "seq"),
                None => Ok(0),
            }
        })
    }

    fn commit_cursor<'a>(
        &'a self,
        reader: &'a str,
        seq: u64,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let seq_text = seq.to_string();
            let now_text = now_ms.to_string();
            self.host
                .run(
                    SqlAccess::Write,
                    "mcp_cursor_commit",
                    &[SqlStatement {
                        sql: dialect.pick(&COMMIT_CURSOR),
                        params: vec![reader, &seq_text, &now_text],
                    }],
                )
                .await?;
            Ok(())
        })
    }

    fn upsert_task<'a>(
        &'a self,
        record: &'a TaskRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let state_json = serde_json::to_string(&record.task)
                .map_err(|error| McpStoreError::Decode(error.to_string()))?;
            let answered_json = serde_json::to_string(&record.answered_keys)
                .map_err(|error| McpStoreError::Decode(error.to_string()))?;
            let next_poll = opt_u64(record.next_poll_ms);
            let ttl_deadline = opt_u64(record.ttl_deadline_ms);
            let updated_at = record.updated_at_ms.to_string();
            self.host
                .run(
                    SqlAccess::Write,
                    "mcp_task_upsert",
                    &[SqlStatement {
                        sql: dialect.pick(&UPSERT_TASK),
                        params: vec![
                            &record.task_id,
                            &record.scope,
                            &record.call_id,
                            &record.server,
                            &record.tool_name,
                            record.task.status().as_str(),
                            &state_json,
                            &answered_json,
                            &next_poll,
                            &ttl_deadline,
                            &updated_at,
                        ],
                    }],
                )
                .await?;
            Ok(())
        })
    }

    fn get_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> McpFuture<'a, Result<Option<TaskRecord>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_task_get",
                    &[SqlStatement {
                        sql: dialect.pick(&SELECT_TASK),
                        params: vec![task_id],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.first().map(decode_task).transpose()
        })
    }

    fn list_active_tasks<'a>(
        &'a self,
        due_before_ms: Option<u64>,
    ) -> McpFuture<'a, Result<Vec<TaskRecord>, McpStoreError>> {
        Box::pin(async move {
            let dialect = self.host.dialect();
            let cutoff = opt_u64(due_before_ms);
            let mut results = self
                .host
                .run(
                    SqlAccess::Read,
                    "mcp_task_list_active",
                    &[SqlStatement {
                        sql: dialect.pick(&LIST_ACTIVE_TASKS),
                        params: vec![&cutoff],
                    }],
                )
                .await?;
            let rows = results.pop().unwrap_or_default();
            rows.iter().map(decode_task).collect()
        })
    }
}

impl<H: Sql + Send + Sync + ?Sized + 'static> McpEventSink for SqlMcpStore<H> {
    fn emit<'a>(&'a self, delivery: McpDelivery) -> McpFuture<'a, Result<(), McpSinkError>> {
        Box::pin(async move {
            if delivery.seq().is_some() {
                return Ok(());
            }
            let now_ms = unix_millis();
            let incoming = match delivery {
                McpDelivery::Event {
                    subscription_key,
                    server,
                    occurrence,
                    ..
                } => IncomingEvent {
                    kind: EventKind::Event,
                    subscription_key,
                    event_id: occurrence.event_id,
                    server,
                    name: occurrence.name,
                    occurred_at_ms: now_ms,
                    received_at_ms: now_ms,
                    payload: occurrence.data,
                    cursor: occurrence.cursor,
                },
                McpDelivery::Gap {
                    subscription_key,
                    server,
                    name,
                    cursor,
                    ..
                } => IncomingEvent {
                    kind: EventKind::Gap,
                    subscription_key,
                    event_id: format!("gap:{now_ms}:{}", cursor.as_deref().unwrap_or("none")),
                    server,
                    name,
                    occurred_at_ms: now_ms,
                    received_at_ms: now_ms,
                    payload: json!({ "cursor": cursor }),
                    cursor,
                },
                McpDelivery::Terminated {
                    subscription_key,
                    server,
                    name,
                    error,
                    ..
                } => IncomingEvent {
                    kind: EventKind::Terminated,
                    subscription_key,
                    event_id: format!("terminated:{}:{now_ms}", error.code),
                    server,
                    name,
                    occurred_at_ms: now_ms,
                    received_at_ms: now_ms,
                    payload: serde_json::to_value(&error).unwrap_or(Value::Null),
                    cursor: None,
                },
                McpDelivery::TaskUpdated {
                    scope,
                    call_id,
                    server,
                    task,
                    ..
                } => {
                    let mut payload = serde_json::to_value(&task).unwrap_or(Value::Null);
                    if let Some(object) = payload.as_object_mut() {
                        object
                            .entry("scope".to_owned())
                            .or_insert_with(|| Value::String(scope));
                        object
                            .entry("callId".to_owned())
                            .or_insert_with(|| Value::String(call_id));
                    }
                    IncomingEvent {
                        kind: EventKind::TaskUpdated,
                        subscription_key: format!("task:{}", task.task_id()),
                        event_id: format!(
                            "task:{}:{}:{}",
                            task.task_id(),
                            task.status().as_str(),
                            task.meta().last_updated_at
                        ),
                        server,
                        name: task.task_id().to_owned(),
                        occurred_at_ms: now_ms,
                        received_at_ms: now_ms,
                        payload,
                        cursor: None,
                    }
                }
            };
            self.record_event_if_new(&incoming)
                .await
                .map(|_| ())
                .map_err(|error| McpSinkError::Backend(error.to_string()))
        })
    }
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(String::new, |number| number.to_string())
}

fn col_str<'a>(row: &'a SqlRow, index: usize, name: &str) -> Result<&'a str, McpStoreError> {
    row.get(index)
        .and_then(Option::as_deref)
        .ok_or_else(|| McpStoreError::Decode(format!("missing column {name}")))
}

fn col_opt_str(row: &SqlRow, index: usize) -> Option<String> {
    row.get(index).and_then(|value| value.clone())
}

fn col_u64(row: &SqlRow, index: usize, name: &str) -> Result<u64, McpStoreError> {
    col_str(row, index, name)?
        .parse::<u64>()
        .map_err(|error| McpStoreError::Decode(format!("invalid {name}: {error}")))
}

fn col_opt_u64(row: &SqlRow, index: usize, name: &str) -> Result<Option<u64>, McpStoreError> {
    match row.get(index).and_then(Option::as_deref) {
        None | Some("") => Ok(None),
        Some(text) => text
            .parse::<u64>()
            .map(Some)
            .map_err(|error| McpStoreError::Decode(format!("invalid {name}: {error}"))),
    }
}

fn parse_mode(text: &str) -> Result<DeliveryMode, McpStoreError> {
    match text {
        "poll" => Ok(DeliveryMode::Poll),
        "push" => Ok(DeliveryMode::Push),
        "webhook" => Ok(DeliveryMode::Webhook),
        other => Err(McpStoreError::Decode(format!(
            "unknown delivery mode {other}"
        ))),
    }
}

fn decode_subscription(row: &SqlRow) -> Result<SubscriptionRecord, McpStoreError> {
    let arguments: JsonObject = serde_json::from_str(col_str(row, 4, "arguments_json")?)
        .map_err(|error| McpStoreError::Decode(error.to_string()))?;
    let status_text = col_str(row, 10, "status")?;
    let status = SubscriptionStatus::parse(status_text)
        .ok_or_else(|| McpStoreError::Decode(format!("unknown status {status_text}")))?;
    Ok(SubscriptionRecord {
        sub_key: col_str(row, 0, "sub_key")?.to_owned(),
        server: col_str(row, 1, "server")?.to_owned(),
        principal: col_str(row, 2, "principal")?.to_owned(),
        event_name: col_str(row, 3, "event_name")?.to_owned(),
        arguments,
        mode: parse_mode(col_str(row, 5, "mode")?)?,
        webhook_id: col_opt_str(row, 6),
        webhook_url: col_opt_str(row, 7),
        secret_ref: col_opt_str(row, 8),
        cursor: col_opt_str(row, 9),
        status,
        next_poll_ms: col_u64(row, 11, "next_poll_ms")?,
        refresh_before_ms: col_opt_u64(row, 12, "refresh_before_ms")?,
        heartbeat_ms: col_opt_u64(row, 13, "heartbeat_ms")?,
        lease_holder: col_opt_str(row, 14),
        lease_until_ms: col_u64(row, 15, "lease_until_ms")?,
        updated_at_ms: col_u64(row, 16, "updated_at_ms")?,
    })
}

fn decode_event(row: &SqlRow) -> Result<StoredMcpEvent, McpStoreError> {
    let kind_text = col_str(row, 1, "kind")?;
    let kind = EventKind::parse(kind_text)
        .ok_or_else(|| McpStoreError::Decode(format!("unknown event kind {kind_text}")))?;
    let payload: Value = serde_json::from_str(col_str(row, 8, "payload_json")?)
        .map_err(|error| McpStoreError::Decode(error.to_string()))?;
    Ok(StoredMcpEvent {
        seq: col_u64(row, 0, "seq")?,
        kind,
        subscription_key: col_str(row, 2, "subscription_key")?.to_owned(),
        event_id: col_str(row, 3, "event_id")?.to_owned(),
        server: col_str(row, 4, "server")?.to_owned(),
        name: col_str(row, 5, "name")?.to_owned(),
        occurred_at_ms: col_u64(row, 6, "occurred_at_ms")?,
        received_at_ms: col_u64(row, 7, "received_at_ms")?,
        payload,
        cursor: col_opt_str(row, 9),
    })
}

fn decode_task(row: &SqlRow) -> Result<TaskRecord, McpStoreError> {
    let task: DetailedTask = serde_json::from_str(col_str(row, 5, "state_json")?)
        .map_err(|error| McpStoreError::Decode(error.to_string()))?;
    let answered_keys: BTreeSet<String> =
        serde_json::from_str(col_str(row, 6, "answered_keys_json")?)
            .map_err(|error| McpStoreError::Decode(error.to_string()))?;
    Ok(TaskRecord {
        task_id: col_str(row, 0, "task_id")?.to_owned(),
        scope: col_str(row, 1, "scope")?.to_owned(),
        call_id: col_str(row, 2, "call_id")?.to_owned(),
        server: col_str(row, 3, "server")?.to_owned(),
        tool_name: col_str(row, 4, "tool_name")?.to_owned(),
        task,
        answered_keys,
        next_poll_ms: col_opt_u64(row, 7, "next_poll_ms")?,
        ttl_deadline_ms: col_opt_u64(row, 8, "ttl_deadline_ms")?,
        updated_at_ms: col_u64(row, 9, "updated_at_ms")?,
    })
}
