use crate::{
    EventRow, LogQueryError, ProjectedBatch, SCHEMA, ScopeMeta, ScopeRow, SessionDelta, TurnDelta,
    sim,
};
use nanocode_durability_core::{Settle, Sql, SqlDialect, SqlStatement, migrate_format};

type Dialects = [&'static str; 2];

const CURSOR_TABLE: Dialects = [
    "CREATE TABLE IF NOT EXISTS nanocode_log_cursor (part INTEGER NOT NULL, reader TEXT NOT NULL, pos INTEGER NOT NULL, PRIMARY KEY (part, reader)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nanocode_log_cursor (part INTEGER NOT NULL, reader TEXT NOT NULL, pos BIGINT NOT NULL, PRIMARY KEY (part, reader))",
];

const UPSERT_CURSOR: Dialects = [
    "INSERT INTO nanocode_log_cursor (part, reader, pos) VALUES (CAST(?1 AS INTEGER), ?2, CAST(?3 AS INTEGER)) ON CONFLICT (part, reader) DO UPDATE SET pos = MAX(pos, excluded.pos)",
    "INSERT INTO nanocode_log_cursor (part, reader, pos) VALUES (CAST($1::text AS INTEGER), $2::text, CAST($3::text AS BIGINT)) ON CONFLICT (part, reader) DO UPDATE SET pos = GREATEST(nanocode_log_cursor.pos, EXCLUDED.pos)",
];

macro_rules! guarded_dialects {
 ($name:ident, $sqlite_head:literal, $sqlite_tail:literal, $pg_head:literal, $pg_tail:literal) => {
 const $name: Dialects = [
 concat!(
 $sqlite_head,
 " WHERE COALESCE((SELECT pos FROM nanocode_log_cursor WHERE part = CAST(?2 AS INTEGER) AND reader = ?3), 0) < CAST(?4 AS INTEGER)",
 $sqlite_tail
 ),
 concat!(
 $pg_head,
 " WHERE COALESCE((SELECT pos FROM nanocode_log_cursor WHERE part = CAST($2::text AS INTEGER) AND reader = $3::text), 0) < CAST($4::text AS BIGINT)",
 $pg_tail
 ),
 ];
 };
}

guarded_dialects!(
    UPSERT_SCOPES_GUARDED,
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) SELECT json_extract(value, '$.scope'), json_extract(value, '$.tenant'), json_extract(value, '$.kind'), CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, CAST(json_extract(value, '$.updated_at_ms') AS INTEGER) FROM json_each(?1)",
    " ON CONFLICT(scope) DO UPDATE SET updated_at_ms = MAX(nanocode_log_scopes.updated_at_ms, excluded.updated_at_ms) WHERE nanocode_log_scopes.updated_at_ms < excluded.updated_at_ms",
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) SELECT x.scope, x.tenant, x.kind, x.excluded, x.updated_at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, updated_at_ms BIGINT)",
    " ON CONFLICT (scope) DO UPDATE SET updated_at_ms = GREATEST(nanocode_log_scopes.updated_at_ms, EXCLUDED.updated_at_ms) WHERE nanocode_log_scopes.updated_at_ms < EXCLUDED.updated_at_ms"
);

guarded_dialects!(
    UPSERT_SESSIONS_GUARDED,
    "INSERT INTO nanocode_log_sessions (scope, tenant, kind, excluded, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms) SELECT json_extract(value, '$.scope'), COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), COALESCE(NULLIF(json_extract(value, '$.kind'), ''), s.kind, ''), CASE WHEN COALESCE(json_extract(value, '$.excluded'), s.excluded, 0) THEN 1 ELSE 0 END, json_extract(value, '$.parent_scope'), json_extract(value, '$.title'), json_extract(value, '$.harness'), json_extract(value, '$.model'), CAST(json_extract(value, '$.turn_count') AS INTEGER), CAST(json_extract(value, '$.event_count') AS INTEGER), CAST(json_extract(value, '$.first_at_ms') AS INTEGER), CAST(json_extract(value, '$.updated_at_ms') AS INTEGER) FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope')",
    " ON CONFLICT(scope) DO UPDATE SET tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_sessions.tenant END, kind = CASE WHEN excluded.kind <> '' THEN excluded.kind ELSE nanocode_log_sessions.kind END, parent_scope = COALESCE(excluded.parent_scope, nanocode_log_sessions.parent_scope), title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE nanocode_log_sessions.title END, harness = CASE WHEN excluded.harness <> '' THEN excluded.harness ELSE nanocode_log_sessions.harness END, model = CASE WHEN excluded.model <> '' THEN excluded.model ELSE nanocode_log_sessions.model END, turn_count = nanocode_log_sessions.turn_count + excluded.turn_count, event_count = nanocode_log_sessions.event_count + excluded.event_count, first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN excluded.first_at_ms WHEN excluded.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms ELSE MIN(nanocode_log_sessions.first_at_ms, excluded.first_at_ms) END, updated_at_ms = MAX(nanocode_log_sessions.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_sessions (scope, tenant, kind, excluded, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms) SELECT x.scope, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), COALESCE(NULLIF(x.kind, ''), s.kind, ''), COALESCE(x.excluded, s.excluded, FALSE), x.parent_scope, x.title, x.harness, x.model, x.turn_count, x.event_count, x.first_at_ms, x.updated_at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, parent_scope TEXT, title TEXT, harness TEXT, model TEXT, turn_count BIGINT, event_count BIGINT, first_at_ms BIGINT, updated_at_ms BIGINT) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope",
    " ON CONFLICT (scope) DO UPDATE SET tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_sessions.tenant END, kind = CASE WHEN EXCLUDED.kind <> '' THEN EXCLUDED.kind ELSE nanocode_log_sessions.kind END, parent_scope = COALESCE(EXCLUDED.parent_scope, nanocode_log_sessions.parent_scope), title = CASE WHEN EXCLUDED.title <> '' THEN EXCLUDED.title ELSE nanocode_log_sessions.title END, harness = CASE WHEN EXCLUDED.harness <> '' THEN EXCLUDED.harness ELSE nanocode_log_sessions.harness END, model = CASE WHEN EXCLUDED.model <> '' THEN EXCLUDED.model ELSE nanocode_log_sessions.model END, turn_count = nanocode_log_sessions.turn_count + EXCLUDED.turn_count, event_count = nanocode_log_sessions.event_count + EXCLUDED.event_count, first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN EXCLUDED.first_at_ms WHEN EXCLUDED.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms ELSE LEAST(nanocode_log_sessions.first_at_ms, EXCLUDED.first_at_ms) END, updated_at_ms = GREATEST(nanocode_log_sessions.updated_at_ms, EXCLUDED.updated_at_ms)"
);

guarded_dialects!(
    UPSERT_SESSIONS_FAST_GUARDED,
    "INSERT INTO nanocode_log_sessions (scope, tenant, kind, excluded, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms) SELECT json_extract(value, '$.scope'), COALESCE(json_extract(value, '$.tenant'), ''), COALESCE(json_extract(value, '$.kind'), ''), CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, json_extract(value, '$.parent_scope'), json_extract(value, '$.title'), json_extract(value, '$.harness'), json_extract(value, '$.model'), CAST(json_extract(value, '$.turn_count') AS INTEGER), CAST(json_extract(value, '$.event_count') AS INTEGER), CAST(json_extract(value, '$.first_at_ms') AS INTEGER), CAST(json_extract(value, '$.updated_at_ms') AS INTEGER) FROM json_each(?1)",
    " ON CONFLICT(scope) DO UPDATE SET tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_sessions.tenant END, kind = CASE WHEN excluded.kind <> '' THEN excluded.kind ELSE nanocode_log_sessions.kind END, parent_scope = COALESCE(excluded.parent_scope, nanocode_log_sessions.parent_scope), title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE nanocode_log_sessions.title END, harness = CASE WHEN excluded.harness <> '' THEN excluded.harness ELSE nanocode_log_sessions.harness END, model = CASE WHEN excluded.model <> '' THEN excluded.model ELSE nanocode_log_sessions.model END, turn_count = nanocode_log_sessions.turn_count + excluded.turn_count, event_count = nanocode_log_sessions.event_count + excluded.event_count, first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN excluded.first_at_ms WHEN excluded.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms ELSE MIN(nanocode_log_sessions.first_at_ms, excluded.first_at_ms) END, updated_at_ms = MAX(nanocode_log_sessions.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_sessions (scope, tenant, kind, excluded, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms) SELECT x.scope, COALESCE(x.tenant, ''), COALESCE(x.kind, ''), COALESCE(x.excluded, FALSE), x.parent_scope, x.title, x.harness, x.model, x.turn_count, x.event_count, x.first_at_ms, x.updated_at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, parent_scope TEXT, title TEXT, harness TEXT, model TEXT, turn_count BIGINT, event_count BIGINT, first_at_ms BIGINT, updated_at_ms BIGINT)",
    " ON CONFLICT (scope) DO UPDATE SET tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_sessions.tenant END, kind = CASE WHEN EXCLUDED.kind <> '' THEN EXCLUDED.kind ELSE nanocode_log_sessions.kind END, parent_scope = COALESCE(EXCLUDED.parent_scope, nanocode_log_sessions.parent_scope), title = CASE WHEN EXCLUDED.title <> '' THEN EXCLUDED.title ELSE nanocode_log_sessions.title END, harness = CASE WHEN EXCLUDED.harness <> '' THEN EXCLUDED.harness ELSE nanocode_log_sessions.harness END, model = CASE WHEN EXCLUDED.model <> '' THEN EXCLUDED.model ELSE nanocode_log_sessions.model END, turn_count = nanocode_log_sessions.turn_count + EXCLUDED.turn_count, event_count = nanocode_log_sessions.event_count + EXCLUDED.event_count, first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN EXCLUDED.first_at_ms WHEN EXCLUDED.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms ELSE LEAST(nanocode_log_sessions.first_at_ms, EXCLUDED.first_at_ms) END, updated_at_ms = GREATEST(nanocode_log_sessions.updated_at_ms, EXCLUDED.updated_at_ms)"
);

guarded_dialects!(
    UPSERT_TURNS_FAST_GUARDED,
    "INSERT INTO nanocode_log_turns (scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms) SELECT json_extract(value, '$.scope'), json_extract(value, '$.turn_id'), COALESCE(json_extract(value, '$.tenant'), ''), COALESCE(json_extract(value, '$.scope_kind'), ''), CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, CAST(json_extract(value, '$.seq') AS INTEGER), json_extract(value, '$.status'), json_extract(value, '$.outcome'), json_extract(value, '$.actor'), json_extract(value, '$.prompt'), json_extract(value, '$.response'), CAST(json_extract(value, '$.started_at_ms') AS INTEGER), CAST(json_extract(value, '$.ended_at_ms') AS INTEGER) FROM json_each(?1)",
    " ON CONFLICT(scope, turn_id) DO UPDATE SET tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_turns.tenant END, scope_kind = CASE WHEN excluded.scope_kind <> '' THEN excluded.scope_kind ELSE nanocode_log_turns.scope_kind END, seq = CASE WHEN nanocode_log_turns.seq = 0 THEN excluded.seq ELSE nanocode_log_turns.seq END, status = CASE WHEN excluded.status <> '' THEN excluded.status ELSE nanocode_log_turns.status END, outcome = CASE WHEN excluded.outcome <> '' THEN excluded.outcome ELSE nanocode_log_turns.outcome END, actor = CASE WHEN excluded.actor <> '' THEN excluded.actor ELSE nanocode_log_turns.actor END, prompt = CASE WHEN excluded.prompt <> '' THEN excluded.prompt ELSE nanocode_log_turns.prompt END, response = CASE WHEN excluded.response <> '' THEN CASE WHEN nanocode_log_turns.response = '' THEN excluded.response ELSE nanocode_log_turns.response || excluded.response END ELSE nanocode_log_turns.response END, started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN excluded.started_at_ms ELSE nanocode_log_turns.started_at_ms END, ended_at_ms = MAX(nanocode_log_turns.ended_at_ms, excluded.ended_at_ms)",
    "INSERT INTO nanocode_log_turns (scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms) SELECT x.scope, x.turn_id, COALESCE(x.tenant, ''), COALESCE(x.scope_kind, ''), COALESCE(x.excluded, FALSE), x.seq, x.status, x.outcome, x.actor, x.prompt, x.response, x.started_at_ms, x.ended_at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, turn_id TEXT, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, seq BIGINT, status TEXT, outcome TEXT, actor TEXT, prompt TEXT, response TEXT, started_at_ms BIGINT, ended_at_ms BIGINT)",
    " ON CONFLICT (scope, turn_id) DO UPDATE SET tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_turns.tenant END, scope_kind = CASE WHEN EXCLUDED.scope_kind <> '' THEN EXCLUDED.scope_kind ELSE nanocode_log_turns.scope_kind END, seq = CASE WHEN nanocode_log_turns.seq = 0 THEN EXCLUDED.seq ELSE nanocode_log_turns.seq END, status = CASE WHEN EXCLUDED.status <> '' THEN EXCLUDED.status ELSE nanocode_log_turns.status END, outcome = CASE WHEN EXCLUDED.outcome <> '' THEN EXCLUDED.outcome ELSE nanocode_log_turns.outcome END, actor = CASE WHEN EXCLUDED.actor <> '' THEN EXCLUDED.actor ELSE nanocode_log_turns.actor END, prompt = CASE WHEN EXCLUDED.prompt <> '' THEN EXCLUDED.prompt ELSE nanocode_log_turns.prompt END, response = CASE WHEN EXCLUDED.response <> '' THEN CASE WHEN nanocode_log_turns.response = '' THEN EXCLUDED.response ELSE left(nanocode_log_turns.response || EXCLUDED.response, 65536) END ELSE nanocode_log_turns.response END, started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN EXCLUDED.started_at_ms ELSE nanocode_log_turns.started_at_ms END, ended_at_ms = GREATEST(nanocode_log_turns.ended_at_ms, EXCLUDED.ended_at_ms)"
);

guarded_dialects!(
    UPSERT_TURNS_LOOKUP_GUARDED,
    "INSERT INTO nanocode_log_turns (scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms) SELECT json_extract(value, '$.scope'), json_extract(value, '$.turn_id'), COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), COALESCE(NULLIF(json_extract(value, '$.scope_kind'), ''), s.kind, ''), CASE WHEN COALESCE(json_extract(value, '$.excluded'), s.excluded, 0) THEN 1 ELSE 0 END, CAST(json_extract(value, '$.seq') AS INTEGER), json_extract(value, '$.status'), json_extract(value, '$.outcome'), json_extract(value, '$.actor'), json_extract(value, '$.prompt'), json_extract(value, '$.response'), CAST(json_extract(value, '$.started_at_ms') AS INTEGER), CAST(json_extract(value, '$.ended_at_ms') AS INTEGER) FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope')",
    " ON CONFLICT(scope, turn_id) DO UPDATE SET tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_turns.tenant END, scope_kind = CASE WHEN excluded.scope_kind <> '' THEN excluded.scope_kind ELSE nanocode_log_turns.scope_kind END, seq = CASE WHEN nanocode_log_turns.seq = 0 THEN excluded.seq ELSE nanocode_log_turns.seq END, status = CASE WHEN excluded.status <> '' THEN excluded.status ELSE nanocode_log_turns.status END, outcome = CASE WHEN excluded.outcome <> '' THEN excluded.outcome ELSE nanocode_log_turns.outcome END, actor = CASE WHEN excluded.actor <> '' THEN excluded.actor ELSE nanocode_log_turns.actor END, prompt = CASE WHEN excluded.prompt <> '' THEN excluded.prompt ELSE nanocode_log_turns.prompt END, response = CASE WHEN excluded.response <> '' THEN CASE WHEN nanocode_log_turns.response = '' THEN excluded.response ELSE nanocode_log_turns.response || excluded.response END ELSE nanocode_log_turns.response END, started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN excluded.started_at_ms ELSE nanocode_log_turns.started_at_ms END, ended_at_ms = MAX(nanocode_log_turns.ended_at_ms, excluded.ended_at_ms)",
    "INSERT INTO nanocode_log_turns (scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms) SELECT x.scope, x.turn_id, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), COALESCE(NULLIF(x.scope_kind, ''), s.kind, ''), COALESCE(s.excluded, x.excluded, FALSE), x.seq, x.status, x.outcome, x.actor, x.prompt, x.response, x.started_at_ms, x.ended_at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, turn_id TEXT, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, seq BIGINT, status TEXT, outcome TEXT, actor TEXT, prompt TEXT, response TEXT, started_at_ms BIGINT, ended_at_ms BIGINT) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope",
    " ON CONFLICT (scope, turn_id) DO UPDATE SET tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_turns.tenant END, scope_kind = CASE WHEN EXCLUDED.scope_kind <> '' THEN EXCLUDED.scope_kind ELSE nanocode_log_turns.scope_kind END, seq = CASE WHEN nanocode_log_turns.seq = 0 THEN EXCLUDED.seq ELSE nanocode_log_turns.seq END, status = CASE WHEN EXCLUDED.status <> '' THEN EXCLUDED.status ELSE nanocode_log_turns.status END, outcome = CASE WHEN EXCLUDED.outcome <> '' THEN EXCLUDED.outcome ELSE nanocode_log_turns.outcome END, actor = CASE WHEN EXCLUDED.actor <> '' THEN EXCLUDED.actor ELSE nanocode_log_turns.actor END, prompt = CASE WHEN EXCLUDED.prompt <> '' THEN EXCLUDED.prompt ELSE nanocode_log_turns.prompt END, response = CASE WHEN EXCLUDED.response <> '' THEN CASE WHEN nanocode_log_turns.response = '' THEN EXCLUDED.response ELSE left(nanocode_log_turns.response || EXCLUDED.response, 65536) END ELSE nanocode_log_turns.response END, started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN EXCLUDED.started_at_ms ELSE nanocode_log_turns.started_at_ms END, ended_at_ms = GREATEST(nanocode_log_turns.ended_at_ms, EXCLUDED.ended_at_ms)"
);

guarded_dialects!(
    INSERT_EVENTS_FAST_GUARDED,
    "INSERT INTO nanocode_log_events (scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, call_id, status, text, payload, at_ms) SELECT json_extract(value, '$.scope'), CAST(json_extract(value, '$.seq') AS INTEGER), CAST(json_extract(value, '$.ordinal') AS INTEGER), COALESCE(json_extract(value, '$.tenant'), ''), COALESCE(json_extract(value, '$.scope_kind'), ''), CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, json_extract(value, '$.turn_id'), json_extract(value, '$.kind'), json_extract(value, '$.tool'), json_extract(value, '$.call_id'), json_extract(value, '$.status'), json_extract(value, '$.text'), json_extract(value, '$.payload'), CAST(json_extract(value, '$.at_ms') AS INTEGER) FROM json_each(?1)",
    " ON CONFLICT(scope, seq, ordinal) DO NOTHING",
    "INSERT INTO nanocode_log_events (scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, call_id, status, text, payload, at_ms) SELECT x.scope, x.seq, x.ordinal, COALESCE(x.tenant, ''), COALESCE(x.scope_kind, ''), COALESCE(x.excluded, FALSE), x.turn_id, x.kind, x.tool, x.call_id, x.status, x.text, x.payload, x.at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, seq BIGINT, ordinal INTEGER, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, turn_id TEXT, kind TEXT, tool TEXT, call_id TEXT, status TEXT, text TEXT, payload TEXT, at_ms BIGINT)",
    " ON CONFLICT (scope, seq, ordinal, at_ms) DO NOTHING"
);

guarded_dialects!(
    INSERT_EVENTS_LOOKUP_GUARDED,
    "INSERT INTO nanocode_log_events (scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, call_id, status, text, payload, at_ms) SELECT json_extract(value, '$.scope'), CAST(json_extract(value, '$.seq') AS INTEGER), CAST(json_extract(value, '$.ordinal') AS INTEGER), COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), COALESCE(NULLIF(json_extract(value, '$.scope_kind'), ''), s.kind, ''), CASE WHEN COALESCE(json_extract(value, '$.excluded'), s.excluded, 0) THEN 1 ELSE 0 END, json_extract(value, '$.turn_id'), json_extract(value, '$.kind'), json_extract(value, '$.tool'), json_extract(value, '$.call_id'), json_extract(value, '$.status'), json_extract(value, '$.text'), json_extract(value, '$.payload'), CAST(json_extract(value, '$.at_ms') AS INTEGER) FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope')",
    " ON CONFLICT(scope, seq, ordinal) DO NOTHING",
    "INSERT INTO nanocode_log_events (scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, call_id, status, text, payload, at_ms) SELECT x.scope, x.seq, x.ordinal, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), COALESCE(NULLIF(x.scope_kind, ''), s.kind, ''), COALESCE(s.excluded, x.excluded, FALSE), x.turn_id, x.kind, x.tool, x.call_id, x.status, x.text, x.payload, x.at_ms FROM jsonb_to_recordset($1::jsonb) AS x(scope TEXT, seq BIGINT, ordinal INTEGER, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, turn_id TEXT, kind TEXT, tool TEXT, call_id TEXT, status TEXT, text TEXT, payload TEXT, at_ms BIGINT) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope",
    " ON CONFLICT (scope, seq, ordinal, at_ms) DO NOTHING"
);

const UPSERT_SCOPES: Dialects = [
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) \
     SELECT json_extract(value, '$.scope'), json_extract(value, '$.tenant'), \
     json_extract(value, '$.kind'), CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, \
     CAST(json_extract(value, '$.updated_at_ms') AS INTEGER) FROM json_each(?1) WHERE true \
     ON CONFLICT(scope) DO UPDATE SET \
     updated_at_ms = MAX(nanocode_log_scopes.updated_at_ms, excluded.updated_at_ms) \
     WHERE nanocode_log_scopes.updated_at_ms < excluded.updated_at_ms",
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) \
     SELECT x.scope, x.tenant, x.kind, x.excluded, x.updated_at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, updated_at_ms BIGINT\
     ) \
     ON CONFLICT (scope) DO UPDATE SET \
     updated_at_ms = GREATEST(nanocode_log_scopes.updated_at_ms, EXCLUDED.updated_at_ms) \
     WHERE nanocode_log_scopes.updated_at_ms < EXCLUDED.updated_at_ms",
];

const SET_SCOPE_META: Dialects = [
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) \
     VALUES (?1, ?2, ?3, CAST(?4 AS INTEGER), CAST(?5 AS INTEGER)) \
     ON CONFLICT(scope) DO UPDATE SET \
     tenant = excluded.tenant, kind = excluded.kind, excluded = excluded.excluded, \
     updated_at_ms = MAX(nanocode_log_scopes.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) \
     VALUES ($1::text, $2::text, $3::text, $4::boolean, CAST($5::text AS BIGINT)) \
     ON CONFLICT (scope) DO UPDATE SET \
     tenant = EXCLUDED.tenant, kind = EXCLUDED.kind, excluded = EXCLUDED.excluded, \
     updated_at_ms = GREATEST(nanocode_log_scopes.updated_at_ms, EXCLUDED.updated_at_ms)",
];

const SYNC_SESSION_META: Dialects = [
    "UPDATE nanocode_log_sessions SET tenant = ?2, kind = ?3, excluded = CAST(?4 AS INTEGER), \
     updated_at_ms = MAX(updated_at_ms, CAST(?5 AS INTEGER)) WHERE scope = ?1",
    "UPDATE nanocode_log_sessions SET tenant = $2::text, kind = $3::text, excluded = $4::boolean, \
     updated_at_ms = GREATEST(updated_at_ms, CAST($5::text AS BIGINT)) WHERE scope = $1::text",
];

const SYNC_TURNS_META: Dialects = [
    "UPDATE nanocode_log_turns SET tenant = ?2, scope_kind = ?3, excluded = CAST(?4 AS INTEGER) \
     WHERE scope = ?1 AND (tenant <> ?2 OR scope_kind <> ?3 OR excluded <> CAST(?4 AS INTEGER))",
    "UPDATE nanocode_log_turns SET tenant = $2::text, scope_kind = $3::text, excluded = $4::boolean \
     WHERE scope = $1::text AND (tenant <> $2::text OR scope_kind <> $3::text OR excluded <> $4::boolean)",
];

const SYNC_EVENTS_META: Dialects = [
    "UPDATE nanocode_log_events SET tenant = ?2, scope_kind = ?3, excluded = CAST(?4 AS INTEGER) \
     WHERE scope = ?1 AND (tenant <> ?2 OR scope_kind <> ?3 OR excluded <> CAST(?4 AS INTEGER))",
    "UPDATE nanocode_log_events SET tenant = $2::text, scope_kind = $3::text, excluded = $4::boolean \
     WHERE scope = $1::text AND (tenant <> $2::text OR scope_kind <> $3::text OR excluded <> $4::boolean)",
];

const UPSERT_SESSIONS: Dialects = [
    "INSERT INTO nanocode_log_sessions (\
       scope, tenant, kind, excluded, parent_scope, title, harness, model, \
       turn_count, event_count, first_at_ms, updated_at_ms\
     ) \
     SELECT json_extract(value, '$.scope'), \
     COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), \
     COALESCE(NULLIF(json_extract(value, '$.kind'), ''), s.kind, ''), \
     CASE WHEN COALESCE(json_extract(value, '$.excluded'), s.excluded, 0) THEN 1 ELSE 0 END, \
     json_extract(value, '$.parent_scope'), json_extract(value, '$.title'), \
     json_extract(value, '$.harness'), json_extract(value, '$.model'), \
     CAST(json_extract(value, '$.turn_count') AS INTEGER), \
     CAST(json_extract(value, '$.event_count') AS INTEGER), \
     CAST(json_extract(value, '$.first_at_ms') AS INTEGER), \
     CAST(json_extract(value, '$.updated_at_ms') AS INTEGER) \
     FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope') WHERE true \
     ON CONFLICT(scope) DO UPDATE SET \
     tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_sessions.tenant END, \
     kind = CASE WHEN excluded.kind <> '' THEN excluded.kind ELSE nanocode_log_sessions.kind END, \
     parent_scope = COALESCE(excluded.parent_scope, nanocode_log_sessions.parent_scope), \
     title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE nanocode_log_sessions.title END, \
     harness = CASE WHEN excluded.harness <> '' THEN excluded.harness ELSE nanocode_log_sessions.harness END, \
     model = CASE WHEN excluded.model <> '' THEN excluded.model ELSE nanocode_log_sessions.model END, \
     turn_count = nanocode_log_sessions.turn_count + excluded.turn_count, \
     event_count = nanocode_log_sessions.event_count + excluded.event_count, \
     first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN excluded.first_at_ms \
       WHEN excluded.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms \
       ELSE MIN(nanocode_log_sessions.first_at_ms, excluded.first_at_ms) END, \
     updated_at_ms = MAX(nanocode_log_sessions.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_sessions (\
       scope, tenant, kind, excluded, parent_scope, title, harness, model, \
       turn_count, event_count, first_at_ms, updated_at_ms\
     ) \
     SELECT x.scope, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), \
     COALESCE(NULLIF(x.kind, ''), s.kind, ''), COALESCE(x.excluded, s.excluded, FALSE), \
     x.parent_scope, x.title, x.harness, x.model, x.turn_count, x.event_count, \
     x.first_at_ms, x.updated_at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, parent_scope TEXT, title TEXT, \
       harness TEXT, model TEXT, turn_count BIGINT, event_count BIGINT, first_at_ms BIGINT, \
       updated_at_ms BIGINT\
     ) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope \
     ON CONFLICT (scope) DO UPDATE SET \
     tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_sessions.tenant END, \
     kind = CASE WHEN EXCLUDED.kind <> '' THEN EXCLUDED.kind ELSE nanocode_log_sessions.kind END, \
     parent_scope = COALESCE(EXCLUDED.parent_scope, nanocode_log_sessions.parent_scope), \
     title = CASE WHEN EXCLUDED.title <> '' THEN EXCLUDED.title ELSE nanocode_log_sessions.title END, \
     harness = CASE WHEN EXCLUDED.harness <> '' THEN EXCLUDED.harness ELSE nanocode_log_sessions.harness END, \
     model = CASE WHEN EXCLUDED.model <> '' THEN EXCLUDED.model ELSE nanocode_log_sessions.model END, \
     turn_count = nanocode_log_sessions.turn_count + EXCLUDED.turn_count, \
     event_count = nanocode_log_sessions.event_count + EXCLUDED.event_count, \
     first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN EXCLUDED.first_at_ms \
       WHEN EXCLUDED.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms \
       ELSE LEAST(nanocode_log_sessions.first_at_ms, EXCLUDED.first_at_ms) END, \
     updated_at_ms = GREATEST(nanocode_log_sessions.updated_at_ms, EXCLUDED.updated_at_ms)",
];

const UPSERT_SESSIONS_FAST: Dialects = [
    "INSERT INTO nanocode_log_sessions (       scope, tenant, kind, excluded, parent_scope, title, harness, model,        turn_count, event_count, first_at_ms, updated_at_ms     )      SELECT json_extract(value, '$.scope'),      COALESCE(json_extract(value, '$.tenant'), ''),      COALESCE(json_extract(value, '$.kind'), ''),      CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END,      json_extract(value, '$.parent_scope'), json_extract(value, '$.title'),      json_extract(value, '$.harness'), json_extract(value, '$.model'),      CAST(json_extract(value, '$.turn_count') AS INTEGER),      CAST(json_extract(value, '$.event_count') AS INTEGER),      CAST(json_extract(value, '$.first_at_ms') AS INTEGER),      CAST(json_extract(value, '$.updated_at_ms') AS INTEGER)      FROM json_each(?1) WHERE true      ON CONFLICT(scope) DO UPDATE SET      tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_sessions.tenant END,      kind = CASE WHEN excluded.kind <> '' THEN excluded.kind ELSE nanocode_log_sessions.kind END,      parent_scope = COALESCE(excluded.parent_scope, nanocode_log_sessions.parent_scope),      title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE nanocode_log_sessions.title END,      harness = CASE WHEN excluded.harness <> '' THEN excluded.harness ELSE nanocode_log_sessions.harness END,      model = CASE WHEN excluded.model <> '' THEN excluded.model ELSE nanocode_log_sessions.model END,      turn_count = nanocode_log_sessions.turn_count + excluded.turn_count,      event_count = nanocode_log_sessions.event_count + excluded.event_count,      first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN excluded.first_at_ms        WHEN excluded.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms        ELSE MIN(nanocode_log_sessions.first_at_ms, excluded.first_at_ms) END,      updated_at_ms = MAX(nanocode_log_sessions.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_sessions (       scope, tenant, kind, excluded, parent_scope, title, harness, model,        turn_count, event_count, first_at_ms, updated_at_ms     )      SELECT x.scope, COALESCE(x.tenant, ''), COALESCE(x.kind, ''), COALESCE(x.excluded, FALSE),      x.parent_scope, x.title, x.harness, x.model, x.turn_count, x.event_count,      x.first_at_ms, x.updated_at_ms      FROM jsonb_to_recordset($1::jsonb) AS x(       scope TEXT, tenant TEXT, kind TEXT, excluded BOOLEAN, parent_scope TEXT, title TEXT,        harness TEXT, model TEXT, turn_count BIGINT, event_count BIGINT, first_at_ms BIGINT,        updated_at_ms BIGINT     )      ON CONFLICT (scope) DO UPDATE SET      tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_sessions.tenant END,      kind = CASE WHEN EXCLUDED.kind <> '' THEN EXCLUDED.kind ELSE nanocode_log_sessions.kind END,      parent_scope = COALESCE(EXCLUDED.parent_scope, nanocode_log_sessions.parent_scope),      title = CASE WHEN EXCLUDED.title <> '' THEN EXCLUDED.title ELSE nanocode_log_sessions.title END,      harness = CASE WHEN EXCLUDED.harness <> '' THEN EXCLUDED.harness ELSE nanocode_log_sessions.harness END,      model = CASE WHEN EXCLUDED.model <> '' THEN EXCLUDED.model ELSE nanocode_log_sessions.model END,      turn_count = nanocode_log_sessions.turn_count + EXCLUDED.turn_count,      event_count = nanocode_log_sessions.event_count + EXCLUDED.event_count,      first_at_ms = CASE WHEN nanocode_log_sessions.first_at_ms = 0 THEN EXCLUDED.first_at_ms        WHEN EXCLUDED.first_at_ms = 0 THEN nanocode_log_sessions.first_at_ms        ELSE LEAST(nanocode_log_sessions.first_at_ms, EXCLUDED.first_at_ms) END,      updated_at_ms = GREATEST(nanocode_log_sessions.updated_at_ms, EXCLUDED.updated_at_ms)",
];

const UPSERT_TURNS_FAST: Dialects = [
    "INSERT INTO nanocode_log_turns (\
       scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, \
       prompt, response, started_at_ms, ended_at_ms\
     ) \
     SELECT json_extract(value, '$.scope'), json_extract(value, '$.turn_id'), \
     COALESCE(json_extract(value, '$.tenant'), ''), \
     COALESCE(json_extract(value, '$.scope_kind'), ''), \
     CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, \
     CAST(json_extract(value, '$.seq') AS INTEGER), json_extract(value, '$.status'), \
     json_extract(value, '$.outcome'), json_extract(value, '$.actor'), \
     json_extract(value, '$.prompt'), json_extract(value, '$.response'), \
     CAST(json_extract(value, '$.started_at_ms') AS INTEGER), \
     CAST(json_extract(value, '$.ended_at_ms') AS INTEGER) FROM json_each(?1) WHERE true \
     ON CONFLICT(scope, turn_id) DO UPDATE SET \
     tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_turns.tenant END, \
     scope_kind = CASE WHEN excluded.scope_kind <> '' THEN excluded.scope_kind ELSE nanocode_log_turns.scope_kind END, \
     seq = CASE WHEN nanocode_log_turns.seq = 0 THEN excluded.seq ELSE nanocode_log_turns.seq END, \
     status = CASE WHEN excluded.status <> '' THEN excluded.status ELSE nanocode_log_turns.status END, \
     outcome = CASE WHEN excluded.outcome <> '' THEN excluded.outcome ELSE nanocode_log_turns.outcome END, \
     actor = CASE WHEN excluded.actor <> '' THEN excluded.actor ELSE nanocode_log_turns.actor END, \
     prompt = CASE WHEN excluded.prompt <> '' THEN excluded.prompt ELSE nanocode_log_turns.prompt END, \
     response = CASE WHEN excluded.response <> '' THEN \
       CASE WHEN nanocode_log_turns.response = '' THEN excluded.response \
       ELSE nanocode_log_turns.response || excluded.response END \
       ELSE nanocode_log_turns.response END, \
     started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN excluded.started_at_ms \
       ELSE nanocode_log_turns.started_at_ms END, \
     ended_at_ms = MAX(nanocode_log_turns.ended_at_ms, excluded.ended_at_ms)",
    "INSERT INTO nanocode_log_turns (\
       scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, \
       prompt, response, started_at_ms, ended_at_ms\
     ) \
     SELECT x.scope, x.turn_id, COALESCE(x.tenant, ''), COALESCE(x.scope_kind, ''), \
     COALESCE(x.excluded, FALSE), x.seq, x.status, x.outcome, x.actor, \
     x.prompt, x.response, x.started_at_ms, x.ended_at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, turn_id TEXT, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, seq BIGINT, \
       status TEXT, outcome TEXT, actor TEXT, prompt TEXT, response TEXT, \
       started_at_ms BIGINT, ended_at_ms BIGINT\
     ) \
     ON CONFLICT (scope, turn_id) DO UPDATE SET \
     tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_turns.tenant END, \
     scope_kind = CASE WHEN EXCLUDED.scope_kind <> '' THEN EXCLUDED.scope_kind ELSE nanocode_log_turns.scope_kind END, \
     seq = CASE WHEN nanocode_log_turns.seq = 0 THEN EXCLUDED.seq ELSE nanocode_log_turns.seq END, \
     status = CASE WHEN EXCLUDED.status <> '' THEN EXCLUDED.status ELSE nanocode_log_turns.status END, \
     outcome = CASE WHEN EXCLUDED.outcome <> '' THEN EXCLUDED.outcome ELSE nanocode_log_turns.outcome END, \
     actor = CASE WHEN EXCLUDED.actor <> '' THEN EXCLUDED.actor ELSE nanocode_log_turns.actor END, \
     prompt = CASE WHEN EXCLUDED.prompt <> '' THEN EXCLUDED.prompt ELSE nanocode_log_turns.prompt END, \
     response = CASE WHEN EXCLUDED.response <> '' THEN \
       CASE WHEN nanocode_log_turns.response = '' THEN EXCLUDED.response \
       ELSE left(nanocode_log_turns.response || EXCLUDED.response, 65536) END \
       ELSE nanocode_log_turns.response END, \
     started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN EXCLUDED.started_at_ms \
       ELSE nanocode_log_turns.started_at_ms END, \
     ended_at_ms = GREATEST(nanocode_log_turns.ended_at_ms, EXCLUDED.ended_at_ms)",
];

const UPSERT_TURNS_LOOKUP: Dialects = [
    "INSERT INTO nanocode_log_turns (\
       scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, \
       prompt, response, started_at_ms, ended_at_ms\
     ) \
     SELECT json_extract(value, '$.scope'), json_extract(value, '$.turn_id'), \
     COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), \
     COALESCE(NULLIF(json_extract(value, '$.scope_kind'), ''), s.kind, ''), \
     CASE WHEN COALESCE(json_extract(value, '$.excluded'), s.excluded, 0) THEN 1 ELSE 0 END, \
     CAST(json_extract(value, '$.seq') AS INTEGER), json_extract(value, '$.status'), \
     json_extract(value, '$.outcome'), json_extract(value, '$.actor'), \
     json_extract(value, '$.prompt'), json_extract(value, '$.response'), \
     CAST(json_extract(value, '$.started_at_ms') AS INTEGER), \
     CAST(json_extract(value, '$.ended_at_ms') AS INTEGER) \
     FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope') WHERE true \
     ON CONFLICT(scope, turn_id) DO UPDATE SET \
     tenant = CASE WHEN excluded.tenant <> '' THEN excluded.tenant ELSE nanocode_log_turns.tenant END, \
     scope_kind = CASE WHEN excluded.scope_kind <> '' THEN excluded.scope_kind ELSE nanocode_log_turns.scope_kind END, \
     seq = CASE WHEN nanocode_log_turns.seq = 0 THEN excluded.seq ELSE nanocode_log_turns.seq END, \
     status = CASE WHEN excluded.status <> '' THEN excluded.status ELSE nanocode_log_turns.status END, \
     outcome = CASE WHEN excluded.outcome <> '' THEN excluded.outcome ELSE nanocode_log_turns.outcome END, \
     actor = CASE WHEN excluded.actor <> '' THEN excluded.actor ELSE nanocode_log_turns.actor END, \
     prompt = CASE WHEN excluded.prompt <> '' THEN excluded.prompt ELSE nanocode_log_turns.prompt END, \
     response = CASE WHEN excluded.response <> '' THEN \
       CASE WHEN nanocode_log_turns.response = '' THEN excluded.response \
       ELSE nanocode_log_turns.response || excluded.response END \
       ELSE nanocode_log_turns.response END, \
     started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN excluded.started_at_ms \
       ELSE nanocode_log_turns.started_at_ms END, \
     ended_at_ms = MAX(nanocode_log_turns.ended_at_ms, excluded.ended_at_ms)",
    "INSERT INTO nanocode_log_turns (\
       scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, \
       prompt, response, started_at_ms, ended_at_ms\
     ) \
     SELECT x.scope, x.turn_id, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), \
     COALESCE(NULLIF(x.scope_kind, ''), s.kind, ''), COALESCE(s.excluded, x.excluded, FALSE), \
     x.seq, x.status, x.outcome, x.actor, x.prompt, x.response, x.started_at_ms, x.ended_at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, turn_id TEXT, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, seq BIGINT, \
       status TEXT, outcome TEXT, actor TEXT, prompt TEXT, response TEXT, \
       started_at_ms BIGINT, ended_at_ms BIGINT\
     ) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope \
     ON CONFLICT (scope, turn_id) DO UPDATE SET \
     tenant = CASE WHEN EXCLUDED.tenant <> '' THEN EXCLUDED.tenant ELSE nanocode_log_turns.tenant END, \
     scope_kind = CASE WHEN EXCLUDED.scope_kind <> '' THEN EXCLUDED.scope_kind ELSE nanocode_log_turns.scope_kind END, \
     seq = CASE WHEN nanocode_log_turns.seq = 0 THEN EXCLUDED.seq ELSE nanocode_log_turns.seq END, \
     status = CASE WHEN EXCLUDED.status <> '' THEN EXCLUDED.status ELSE nanocode_log_turns.status END, \
     outcome = CASE WHEN EXCLUDED.outcome <> '' THEN EXCLUDED.outcome ELSE nanocode_log_turns.outcome END, \
     actor = CASE WHEN EXCLUDED.actor <> '' THEN EXCLUDED.actor ELSE nanocode_log_turns.actor END, \
     prompt = CASE WHEN EXCLUDED.prompt <> '' THEN EXCLUDED.prompt ELSE nanocode_log_turns.prompt END, \
     response = CASE WHEN EXCLUDED.response <> '' THEN \
       CASE WHEN nanocode_log_turns.response = '' THEN EXCLUDED.response \
       ELSE left(nanocode_log_turns.response || EXCLUDED.response, 65536) END \
       ELSE nanocode_log_turns.response END, \
     started_at_ms = CASE WHEN nanocode_log_turns.started_at_ms = 0 THEN EXCLUDED.started_at_ms \
       ELSE nanocode_log_turns.started_at_ms END, \
     ended_at_ms = GREATEST(nanocode_log_turns.ended_at_ms, EXCLUDED.ended_at_ms)",
];

const INSERT_EVENTS_FAST: Dialects = [
    "INSERT INTO nanocode_log_events (\
       scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, \
       call_id, status, text, payload, at_ms\
     ) \
     SELECT json_extract(value, '$.scope'), CAST(json_extract(value, '$.seq') AS INTEGER), \
     CAST(json_extract(value, '$.ordinal') AS INTEGER), \
     COALESCE(json_extract(value, '$.tenant'), ''), \
     COALESCE(json_extract(value, '$.scope_kind'), ''), \
     CASE WHEN json_extract(value, '$.excluded') THEN 1 ELSE 0 END, \
     json_extract(value, '$.turn_id'), json_extract(value, '$.kind'), \
     json_extract(value, '$.tool'), json_extract(value, '$.call_id'), \
     json_extract(value, '$.status'), json_extract(value, '$.text'), \
     json_extract(value, '$.payload'), CAST(json_extract(value, '$.at_ms') AS INTEGER) \
     FROM json_each(?1) WHERE true ON CONFLICT(scope, seq, ordinal) DO NOTHING",
    "INSERT INTO nanocode_log_events (\
       scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, \
       call_id, status, text, payload, at_ms\
     ) \
     SELECT x.scope, x.seq, x.ordinal, COALESCE(x.tenant, ''), COALESCE(x.scope_kind, ''), \
     COALESCE(x.excluded, FALSE), x.turn_id, x.kind, x.tool, x.call_id, x.status, \
     x.text, x.payload, x.at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, seq BIGINT, ordinal INTEGER, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, \
       turn_id TEXT, kind TEXT, tool TEXT, call_id TEXT, status TEXT, text TEXT, \
       payload TEXT, at_ms BIGINT\
     ) ON CONFLICT (scope, seq, ordinal, at_ms) DO NOTHING",
];

const INSERT_EVENTS_LOOKUP: Dialects = [
    "INSERT INTO nanocode_log_events (\
       scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, \
       call_id, status, text, payload, at_ms\
     ) \
     SELECT json_extract(value, '$.scope'), CAST(json_extract(value, '$.seq') AS INTEGER), \
     CAST(json_extract(value, '$.ordinal') AS INTEGER), \
     COALESCE(NULLIF(json_extract(value, '$.tenant'), ''), s.tenant, ''), \
     COALESCE(NULLIF(json_extract(value, '$.scope_kind'), ''), s.kind, ''), \
     CASE WHEN COALESCE(s.excluded, json_extract(value, '$.excluded'), 0) THEN 1 ELSE 0 END, \
     json_extract(value, '$.turn_id'), json_extract(value, '$.kind'), \
     json_extract(value, '$.tool'), json_extract(value, '$.call_id'), \
     json_extract(value, '$.status'), json_extract(value, '$.text'), \
     json_extract(value, '$.payload'), CAST(json_extract(value, '$.at_ms') AS INTEGER) \
     FROM json_each(?1) LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope') WHERE true \
     ON CONFLICT(scope, seq, ordinal) DO NOTHING",
    "INSERT INTO nanocode_log_events (\
       scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, \
       call_id, status, text, payload, at_ms\
     ) \
     SELECT x.scope, x.seq, x.ordinal, COALESCE(NULLIF(x.tenant, ''), s.tenant, ''), \
     COALESCE(NULLIF(x.scope_kind, ''), s.kind, ''), COALESCE(s.excluded, x.excluded, FALSE), \
     x.turn_id, x.kind, x.tool, x.call_id, x.status, x.text, x.payload, x.at_ms \
     FROM jsonb_to_recordset($1::jsonb) AS x(\
       scope TEXT, seq BIGINT, ordinal INTEGER, tenant TEXT, scope_kind TEXT, excluded BOOLEAN, \
       turn_id TEXT, kind TEXT, tool TEXT, call_id TEXT, status TEXT, text TEXT, \
       payload TEXT, at_ms BIGINT\
     ) LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope \
     ON CONFLICT (scope, seq, ordinal, at_ms) DO NOTHING",
];

const ENSURE_EVENT_PARTITIONS_PG: &str = "SELECT nanocode_log_ensure_event_partitions(CAST($1::text AS BIGINT), CAST($2::text AS BIGINT), CAST($3::text AS BIGINT))";

pub struct LogIndexWriter;

impl LogIndexWriter {
    pub async fn migrate(sql: &dyn Sql) -> Result<(), LogQueryError> {
        migrate_format(sql, SCHEMA.component, SCHEMA.migrations).await?;
        let cursor = [SqlStatement {
            sql: sql.dialect().pick(&CURSOR_TABLE),
            params: Vec::new(),
        }];
        sql.write(Settle::Durable, "log_query.cursor_table", &cursor)
            .await?;
        Ok(())
    }

    pub async fn ensure_event_partitions(
        sql: &dyn Sql,
        start_ms: i64,
        end_ms: i64,
        step_ms: i64,
    ) -> Result<(), LogQueryError> {
        if sql.dialect() != SqlDialect::Postgres {
            return Ok(());
        }
        let start = start_ms.to_string();
        let end = end_ms.to_string();
        let step = step_ms.to_string();
        let statement = SqlStatement {
            sql: ENSURE_EVENT_PARTITIONS_PG,
            params: vec![start.as_str(), end.as_str(), step.as_str()],
        };
        sql.write(
            Settle::Durable,
            "log_query.ensure_event_partitions",
            &[statement],
        )
        .await?;
        Ok(())
    }

    pub async fn flush_batch(sql: &dyn Sql, batch: &ProjectedBatch) -> Result<(), LogQueryError> {
        Self::flush_inner(sql, batch, None).await
    }

    /// Atomically flush a projected batch and advance `nanocode_log_cursor` in one transaction.
    /// If `nanocode_log_cursor` for `(part, reader)` is already at or past `pos`, every
    /// mutation in the transaction is skipped so crash-replays never inflate counts or duplicate
    /// concatenated turn responses.
    pub async fn flush_batch_at(
        sql: &dyn Sql,
        batch: &ProjectedBatch,
        part: u32,
        reader: &str,
        pos: u64,
    ) -> Result<(), LogQueryError> {
        if sim::mutated(sim::Mutation::ReplayNonIdempotent) {
            Self::flush_batch(sql, batch).await?;
            let dialect = sql.dialect();
            let part_s = part.to_string();
            let pos_s = pos.to_string();
            let statements = [SqlStatement {
                sql: dialect.pick(&UPSERT_CURSOR),
                params: vec![part_s.as_str(), reader, pos_s.as_str()],
            }];
            sql.write(Settle::Ordered, "log_query.flush_batch", &statements)
                .await?;
            return Ok(());
        }
        Self::flush_inner(sql, batch, Some((part, reader, pos))).await
    }

    async fn flush_inner(
        sql: &dyn Sql,
        batch: &ProjectedBatch,
        cursor: Option<(u32, &str, u64)>,
    ) -> Result<(), LogQueryError> {
        let dialect = sql.dialect();
        if batch.is_empty() {
            if let Some((part, reader, pos)) = cursor {
                let part_s = part.to_string();
                let pos_s = pos.to_string();
                let statements = [SqlStatement {
                    sql: dialect.pick(&UPSERT_CURSOR),
                    params: vec![part_s.as_str(), reader, pos_s.as_str()],
                }];
                sql.write(Settle::Ordered, "log_query.flush_batch", &statements)
                    .await?;
            }
            return Ok(());
        }
        let scopes: Vec<&ScopeRow> = batch.scopes.values().collect();
        let sessions: Vec<&SessionDelta> = batch.sessions.values().collect();
        let turns: Vec<&TurnDelta> = batch.turns.values().collect();
        let events: &[EventRow] = &batch.events;

        let turns_need_lookup = turns.iter().any(|row| row.tenant.is_empty());
        let events_need_lookup = events.iter().any(|row| row.tenant.is_empty());
        let sessions_need_lookup = sessions.iter().any(|row| row.tenant.is_empty());

        let scopes_json = encode_json(&scopes)?;
        let sessions_json = encode_json(&sessions)?;
        let turns_json = encode_json(&turns)?;
        let events_json = encode_json(events)?;

        let (part_s, reader_s, pos_s) = match cursor {
            Some((part, reader, pos)) => (part.to_string(), reader, pos.to_string()),
            None => (String::new(), "", String::new()),
        };
        let guarded = cursor.is_some();
        let scopes_sql = dialect.pick(if guarded {
            &UPSERT_SCOPES_GUARDED
        } else {
            &UPSERT_SCOPES
        });
        let sessions_sql = dialect.pick(match (guarded, sessions_need_lookup) {
            (true, true) => &UPSERT_SESSIONS_GUARDED,
            (true, false) => &UPSERT_SESSIONS_FAST_GUARDED,
            (false, true) => &UPSERT_SESSIONS,
            (false, false) => &UPSERT_SESSIONS_FAST,
        });
        let turns_sql = dialect.pick(match (guarded, turns_need_lookup) {
            (true, true) => &UPSERT_TURNS_LOOKUP_GUARDED,
            (true, false) => &UPSERT_TURNS_FAST_GUARDED,
            (false, true) => &UPSERT_TURNS_LOOKUP,
            (false, false) => &UPSERT_TURNS_FAST,
        });
        let events_sql = dialect.pick(match (guarded, events_need_lookup) {
            (true, true) => &INSERT_EVENTS_LOOKUP_GUARDED,
            (true, false) => &INSERT_EVENTS_FAST_GUARDED,
            (false, true) => &INSERT_EVENTS_LOOKUP,
            (false, false) => &INSERT_EVENTS_FAST,
        });

        let mut statements = Vec::with_capacity(5);
        if !scopes.is_empty() {
            statements.push(SqlStatement {
                sql: scopes_sql,
                params: if guarded {
                    vec![
                        scopes_json.as_str(),
                        part_s.as_str(),
                        reader_s,
                        pos_s.as_str(),
                    ]
                } else {
                    vec![scopes_json.as_str()]
                },
            });
        }
        if !sessions.is_empty() {
            statements.push(SqlStatement {
                sql: sessions_sql,
                params: if guarded {
                    vec![
                        sessions_json.as_str(),
                        part_s.as_str(),
                        reader_s,
                        pos_s.as_str(),
                    ]
                } else {
                    vec![sessions_json.as_str()]
                },
            });
        }
        if !turns.is_empty() {
            statements.push(SqlStatement {
                sql: turns_sql,
                params: if guarded {
                    vec![
                        turns_json.as_str(),
                        part_s.as_str(),
                        reader_s,
                        pos_s.as_str(),
                    ]
                } else {
                    vec![turns_json.as_str()]
                },
            });
        }
        if !events.is_empty() {
            statements.push(SqlStatement {
                sql: events_sql,
                params: if guarded {
                    vec![
                        events_json.as_str(),
                        part_s.as_str(),
                        reader_s,
                        pos_s.as_str(),
                    ]
                } else {
                    vec![events_json.as_str()]
                },
            });
        }
        if guarded {
            statements.push(SqlStatement {
                sql: dialect.pick(&UPSERT_CURSOR),
                params: vec![part_s.as_str(), reader_s, pos_s.as_str()],
            });
        }
        sql.write(Settle::Ordered, "log_query.flush_batch", &statements)
            .await?;
        Ok(())
    }

    pub async fn set_scope_meta(
        sql: &dyn Sql,
        scope: &str,
        meta: &ScopeMeta,
        updated_at_ms: i64,
    ) -> Result<(), LogQueryError> {
        let dialect = sql.dialect();
        let excluded = match (dialect, meta.excluded) {
            (SqlDialect::Postgres, true) => "true",
            (SqlDialect::Postgres, false) => "false",
            (SqlDialect::Sqlite, true) => "1",
            (SqlDialect::Sqlite, false) => "0",
        };
        let updated = updated_at_ms.to_string();
        let statements = [
            SqlStatement {
                sql: dialect.pick(&SET_SCOPE_META),
                params: vec![scope, &meta.tenant, &meta.kind, excluded, &updated],
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_SESSION_META),
                params: vec![scope, &meta.tenant, &meta.kind, excluded, &updated],
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_TURNS_META),
                params: vec![scope, &meta.tenant, &meta.kind, excluded],
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_EVENTS_META),
                params: vec![scope, &meta.tenant, &meta.kind, excluded],
            },
        ];
        sql.write(Settle::Durable, "log_query.set_scope_meta", &statements)
            .await?;
        Ok(())
    }
}

fn encode_json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, LogQueryError> {
    serde_json::to_string(value)
        .map_err(|error| LogQueryError::Decode(format!("serialize projection batch: {error}")))
}
