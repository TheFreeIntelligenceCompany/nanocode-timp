use crate::{LogQueryError, quote_identifier};
use nanocode_durability_core::{Migration, Schema};

const PG_V1: &[&str] = &[
    "DO $$ BEGIN CREATE EXTENSION IF NOT EXISTS btree_gin; \
     EXCEPTION WHEN insufficient_privilege OR undefined_file OR feature_not_supported THEN NULL; END $$",
    "CREATE TABLE IF NOT EXISTS nanocode_log_scopes (\
       scope TEXT PRIMARY KEY, tenant TEXT NOT NULL DEFAULT '', \
       kind TEXT NOT NULL DEFAULT '', excluded BOOLEAN NOT NULL DEFAULT FALSE, \
       updated_at_ms BIGINT NOT NULL DEFAULT 0\
     )",
    "CREATE INDEX IF NOT EXISTS nanocode_log_scopes_tenant_kind \
     ON nanocode_log_scopes (tenant, kind, scope) WHERE NOT excluded",
    "CREATE TABLE IF NOT EXISTS nanocode_log_sessions (\
       scope TEXT PRIMARY KEY, tenant TEXT NOT NULL DEFAULT '', \
       kind TEXT NOT NULL DEFAULT '', excluded BOOLEAN NOT NULL DEFAULT FALSE, \
       parent_scope TEXT, title TEXT NOT NULL DEFAULT '', harness TEXT NOT NULL DEFAULT '', \
       model TEXT NOT NULL DEFAULT '', turn_count BIGINT NOT NULL DEFAULT 0, \
       event_count BIGINT NOT NULL DEFAULT 0, first_at_ms BIGINT NOT NULL DEFAULT 0, \
       updated_at_ms BIGINT NOT NULL DEFAULT 0\
     )",
    "CREATE INDEX IF NOT EXISTS nanocode_log_sessions_updated \
     ON nanocode_log_sessions (tenant, updated_at_ms DESC, scope) \
     WHERE NOT excluded",
    "CREATE INDEX IF NOT EXISTS nanocode_log_sessions_parent \
     ON nanocode_log_sessions (parent_scope) WHERE parent_scope IS NOT NULL",
    "CREATE TABLE IF NOT EXISTS nanocode_log_turns (\
       scope TEXT NOT NULL, turn_id TEXT NOT NULL, tenant TEXT NOT NULL DEFAULT '', \
       scope_kind TEXT NOT NULL DEFAULT '', excluded BOOLEAN NOT NULL DEFAULT FALSE, \
       seq BIGINT NOT NULL, status TEXT NOT NULL DEFAULT '', outcome TEXT NOT NULL DEFAULT '', \
       actor TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL DEFAULT '', \
       response TEXT NOT NULL DEFAULT '', started_at_ms BIGINT NOT NULL DEFAULT 0, \
       ended_at_ms BIGINT NOT NULL DEFAULT 0, \
       PRIMARY KEY (scope, turn_id)\
     )",
    "CREATE INDEX IF NOT EXISTS nanocode_log_turns_scope_seq \
     ON nanocode_log_turns (scope, seq) \
     WHERE NOT excluded",
    "CREATE INDEX IF NOT EXISTS nanocode_log_turns_started \
     ON nanocode_log_turns (tenant, started_at_ms DESC, scope) \
     WHERE NOT excluded",
    "CREATE INDEX IF NOT EXISTS nanocode_log_turns_active_status \
     ON nanocode_log_turns (tenant, status, started_at_ms DESC) \
     WHERE status <> 'finished' AND NOT excluded",
    "DO $$ BEGIN \
       IF EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'btree_gin') THEN \
         EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_turns_fts ON nanocode_log_turns USING GIN (tenant, (setweight(to_tsvector(''english'', left(prompt, 8192)), ''A'') || setweight(to_tsvector(''english'', left(response, 8192)), ''B'') || setweight(to_tsvector(''english'', actor || '' '' || status || '' '' || outcome), ''C''))) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded'; \
       ELSE \
         EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_turns_fts ON nanocode_log_turns USING GIN ((setweight(to_tsvector(''english'', left(prompt, 8192)), ''A'') || setweight(to_tsvector(''english'', left(response, 8192)), ''B'') || setweight(to_tsvector(''english'', actor || '' '' || status || '' '' || outcome), ''C''))) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded'; \
       END IF; \
     END $$",
    "CREATE TABLE IF NOT EXISTS nanocode_log_events (\
       scope TEXT NOT NULL, seq BIGINT NOT NULL, ordinal INTEGER NOT NULL, \
       tenant TEXT NOT NULL DEFAULT '', scope_kind TEXT NOT NULL DEFAULT '', \
       excluded BOOLEAN NOT NULL DEFAULT FALSE, turn_id TEXT NOT NULL DEFAULT '', \
       kind TEXT NOT NULL, tool TEXT NOT NULL DEFAULT '', call_id TEXT NOT NULL DEFAULT '', \
       status TEXT NOT NULL DEFAULT '', text TEXT NOT NULL DEFAULT '', \
       payload TEXT NOT NULL DEFAULT '', at_ms BIGINT NOT NULL DEFAULT 0, \
       PRIMARY KEY (scope, seq, ordinal, at_ms)\
     ) PARTITION BY RANGE (at_ms)",
    "CREATE TABLE IF NOT EXISTS nanocode_log_events_default \
     PARTITION OF nanocode_log_events DEFAULT",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_turn \
     ON nanocode_log_events (scope, turn_id, seq, ordinal) \
     WHERE turn_id <> '' AND NOT excluded",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_tenant_at \
     ON nanocode_log_events (tenant, at_ms DESC) \
     WHERE NOT excluded",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_tool \
     ON nanocode_log_events (tenant, tool, at_ms DESC) \
     WHERE tool <> '' AND NOT excluded",
    "DO $$ BEGIN \
       IF EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'btree_gin') THEN \
         EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_events_fts ON nanocode_log_events USING GIN (tenant, (setweight(to_tsvector(''english'', tool || '' '' || kind), ''A'') || setweight(to_tsvector(''english'', left(text, 8192)), ''B''))) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded AND text <> '''''; \
       ELSE \
         EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_events_fts ON nanocode_log_events USING GIN ((setweight(to_tsvector(''english'', tool || '' '' || kind), ''A'') || setweight(to_tsvector(''english'', left(text, 8192)), ''B''))) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded AND text <> '''''; \
       END IF; \
     END $$",
    "CREATE OR REPLACE FUNCTION nanocode_log_ensure_event_partitions(\
       start_ms BIGINT, end_ms BIGINT, step_ms BIGINT DEFAULT 86400000\
     ) RETURNS INTEGER LANGUAGE plpgsql AS $$\
       DECLARE \
         cur BIGINT := start_ms; \
         nxt BIGINT; \
         part_name TEXT; \
         created INTEGER := 0; \
         has_default BOOLEAN := to_regclass('public.nanocode_log_events_default') IS NOT NULL; \
         default_has_rows BOOLEAN := FALSE; \
       BEGIN \
         IF step_ms <= 0 OR end_ms <= start_ms THEN \
           RETURN 0; \
         END IF; \
         IF has_default THEN \
           EXECUTE 'SELECT EXISTS (SELECT 1 FROM public.nanocode_log_events_default LIMIT 1)' \
             INTO default_has_rows; \
           IF NOT default_has_rows THEN \
             EXECUTE 'DROP TABLE public.nanocode_log_events_default'; \
             has_default := FALSE; \
           END IF; \
         END IF; \
         IF NOT has_default AND to_regclass('public.nanocode_log_events_before') IS NULL THEN \
           EXECUTE format(\
             'CREATE TABLE IF NOT EXISTS public.nanocode_log_events_before PARTITION OF public.nanocode_log_events FOR VALUES FROM (MINVALUE) TO (%s)', \
             start_ms\
           ); \
           created := created + 1; \
         END IF; \
         WHILE cur < end_ms LOOP \
           nxt := LEAST(cur + step_ms, end_ms); \
           part_name := 'nanocode_log_events_p_' || replace(cur::text, '-', 'm'); \
           IF to_regclass(format('public.%I', part_name)) IS NULL THEN \
             EXECUTE format(\
               'CREATE TABLE IF NOT EXISTS public.%I PARTITION OF public.nanocode_log_events FOR VALUES FROM (%s) TO (%s)', \
               part_name, cur, nxt\
             ); \
             created := created + 1; \
           END IF; \
           cur := nxt; \
         END LOOP; \
         IF NOT has_default AND to_regclass('public.nanocode_log_events_after') IS NULL THEN \
           EXECUTE format(\
             'CREATE TABLE IF NOT EXISTS public.nanocode_log_events_after PARTITION OF public.nanocode_log_events FOR VALUES FROM (%s) TO (MAXVALUE)', \
             end_ms\
           ); \
           created := created + 1; \
         END IF; \
         RETURN created; \
       END\
     $$",
    "CREATE OR REPLACE FUNCTION nanocode_log_search_events(\
       query_text TEXT, scope_filter TEXT DEFAULT '', tool_filter TEXT DEFAULT '', max_hits INTEGER DEFAULT 20\
     ) RETURNS TABLE (\
       scope TEXT, turn_id TEXT, seq BIGINT, kind TEXT, tool TEXT, snippet TEXT, at_ms BIGINT, rank REAL\
     ) LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = pg_catalog, public SET enable_seqscan = off SET plan_cache_mode = force_generic_plan AS $$\
       #variable_conflict use_column \
       DECLARE \
         tsq TSQUERY := websearch_to_tsquery('english', query_text); \
         req_tenant TEXT := COALESCE(current_setting('nanocode.tenant', true), ''); \
         req_exclude TEXT[] := CASE \
           WHEN COALESCE(current_setting('nanocode.exclude_kinds', true), '') = '' THEN NULL \
           ELSE string_to_array(current_setting('nanocode.exclude_kinds', true), ',') \
         END; \
         lim INTEGER := LEAST(GREATEST(max_hits, 1), 500); \
         cand_lim INTEGER := LEAST(GREATEST(LEAST(GREATEST(max_hits, 1), 500) * 8, 160), 1200); \
       BEGIN \
         IF tsq IS NULL OR tsq = ''::tsquery THEN \
           RETURN; \
         END IF; \
         IF scope_filter <> '' THEN \
           RETURN QUERY \
          WITH top_hits AS MATERIALIZED (\
            SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms, \
              ts_rank((setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')), tsq, 32)::REAL AS rank \
            FROM public.nanocode_log_events e \
            WHERE NOT e.excluded \
              AND e.text <> '' \
              AND e.scope = scope_filter \
              AND e.tenant = req_tenant \
              AND (setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')) @@ tsq \
              AND (tool_filter = '' OR e.tool = tool_filter) \
               AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
             ORDER BY rank DESC, e.at_ms DESC \
             LIMIT lim\
           ) \
           SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
             ts_headline(\
               'english', left(e.text, 2000), tsq, \
               'MaxFragments=2, MaxWords=25, MinWords=8, ShortWord=2'\
             ) AS snippet, \
             h.at_ms, h.rank \
           FROM top_hits h \
           JOIN public.nanocode_log_events e \
             ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
           ORDER BY h.rank DESC, h.at_ms DESC; \
         ELSIF tool_filter <> '' THEN \
           RETURN QUERY \
          WITH matched AS MATERIALIZED (\
            SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms, \
              ts_rank((setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')), tsq, 32)::REAL AS rank \
            FROM public.nanocode_log_events e \
            WHERE NOT e.excluded \
              AND e.text <> '' \
              AND e.tenant = req_tenant \
              AND (setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')) @@ tsq \
              AND e.tool = tool_filter \
               AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
             LIMIT cand_lim\
           ), \
           top_hits AS MATERIALIZED (\
             SELECT m.scope, m.turn_id, m.seq, m.ordinal, m.kind, m.tool, m.at_ms, m.rank \
             FROM matched m \
             ORDER BY m.rank DESC, m.at_ms DESC \
             LIMIT lim\
           ) \
           SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
             ts_headline(\
               'english', left(e.text, 2000), tsq, \
               'MaxFragments=2, MaxWords=25, MinWords=8, ShortWord=2'\
             ) AS snippet, \
             h.at_ms, h.rank \
           FROM top_hits h \
           JOIN public.nanocode_log_events e \
             ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
           ORDER BY h.rank DESC, h.at_ms DESC; \
         ELSE \
           RETURN QUERY \
          WITH matched AS MATERIALIZED (\
            SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms, \
              ts_rank((setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')), tsq, 32)::REAL AS rank \
            FROM public.nanocode_log_events e \
            WHERE NOT e.excluded \
              AND e.text <> '' \
              AND e.tenant = req_tenant \
              AND (setweight(to_tsvector('english', e.tool || ' ' || e.kind), 'A') || setweight(to_tsvector('english', left(e.text, 8192)), 'B')) @@ tsq \
              AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
             LIMIT cand_lim\
           ), \
           top_hits AS MATERIALIZED (\
             SELECT m.scope, m.turn_id, m.seq, m.ordinal, m.kind, m.tool, m.at_ms, m.rank \
             FROM matched m \
             ORDER BY m.rank DESC, m.at_ms DESC \
             LIMIT lim\
           ) \
           SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
             ts_headline(\
               'english', left(e.text, 2000), tsq, \
               'MaxFragments=2, MaxWords=25, MinWords=8, ShortWord=2'\
             ) AS snippet, \
             h.at_ms, h.rank \
           FROM top_hits h \
           JOIN public.nanocode_log_events e \
             ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
           ORDER BY h.rank DESC, h.at_ms DESC; \
         END IF; \
       END\
     $$",
    "CREATE OR REPLACE FUNCTION nanocode_log_search_turns(\
       query_text TEXT, scope_filter TEXT DEFAULT '', max_hits INTEGER DEFAULT 20\
     ) RETURNS TABLE (\
       scope TEXT, turn_id TEXT, seq BIGINT, status TEXT, outcome TEXT, actor TEXT, \
       prompt TEXT, snippet TEXT, started_at_ms BIGINT, rank REAL\
     ) LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = pg_catalog, public SET enable_seqscan = off SET plan_cache_mode = force_generic_plan AS $$\
       #variable_conflict use_column \
       DECLARE \
         tsq TSQUERY := websearch_to_tsquery('english', query_text); \
         req_tenant TEXT := COALESCE(current_setting('nanocode.tenant', true), ''); \
         req_exclude TEXT[] := CASE \
           WHEN COALESCE(current_setting('nanocode.exclude_kinds', true), '') = '' THEN NULL \
           ELSE string_to_array(current_setting('nanocode.exclude_kinds', true), ',') \
         END; \
         lim INTEGER := LEAST(GREATEST(max_hits, 1), 500); \
         cand_lim INTEGER := LEAST(GREATEST(LEAST(GREATEST(max_hits, 1), 500) * 8, 160), 1200); \
       BEGIN \
         IF tsq IS NULL OR tsq = ''::tsquery THEN \
           RETURN; \
         END IF; \
         IF scope_filter <> '' THEN \
           RETURN QUERY \
          WITH top_hits AS MATERIALIZED (\
            SELECT t.scope, t.turn_id, t.seq, t.status, t.outcome, t.actor, t.started_at_ms, \
              ts_rank((setweight(to_tsvector('english', left(t.prompt, 8192)), 'A') || setweight(to_tsvector('english', left(t.response, 8192)), 'B') || setweight(to_tsvector('english', t.actor || ' ' || t.status || ' ' || t.outcome), 'C')), tsq, 32)::REAL AS rank \
            FROM public.nanocode_log_turns t \
            WHERE NOT t.excluded \
              AND t.scope = scope_filter \
              AND t.tenant = req_tenant \
              AND (setweight(to_tsvector('english', left(t.prompt, 8192)), 'A') || setweight(to_tsvector('english', left(t.response, 8192)), 'B') || setweight(to_tsvector('english', t.actor || ' ' || t.status || ' ' || t.outcome), 'C')) @@ tsq \
              AND (req_exclude IS NULL OR NOT (t.scope_kind = ANY(req_exclude))) \
             ORDER BY rank DESC, t.started_at_ms DESC \
             LIMIT lim\
           ) \
           SELECT h.scope, h.turn_id, h.seq, h.status, h.outcome, h.actor, left(t.prompt, 500), \
             ts_headline(\
               'english', left(t.prompt || E'\\n' || t.response, 2000), tsq, \
               'MaxFragments=2, MaxWords=25, MinWords=8, ShortWord=2'\
             ) AS snippet, \
             h.started_at_ms, h.rank \
           FROM top_hits h \
           JOIN public.nanocode_log_turns t ON t.scope = h.scope AND t.turn_id = h.turn_id \
           ORDER BY h.rank DESC, h.started_at_ms DESC; \
         ELSE \
           RETURN QUERY \
          WITH matched AS MATERIALIZED (\
            SELECT t.scope, t.turn_id, t.seq, t.status, t.outcome, t.actor, t.started_at_ms, \
              ts_rank((setweight(to_tsvector('english', left(t.prompt, 8192)), 'A') || setweight(to_tsvector('english', left(t.response, 8192)), 'B') || setweight(to_tsvector('english', t.actor || ' ' || t.status || ' ' || t.outcome), 'C')), tsq, 32)::REAL AS rank \
            FROM public.nanocode_log_turns t \
            WHERE NOT t.excluded \
              AND t.tenant = req_tenant \
              AND (setweight(to_tsvector('english', left(t.prompt, 8192)), 'A') || setweight(to_tsvector('english', left(t.response, 8192)), 'B') || setweight(to_tsvector('english', t.actor || ' ' || t.status || ' ' || t.outcome), 'C')) @@ tsq \
              AND (req_exclude IS NULL OR NOT (t.scope_kind = ANY(req_exclude))) \
             LIMIT cand_lim\
           ), \
           top_hits AS MATERIALIZED (\
             SELECT m.scope, m.turn_id, m.seq, m.status, m.outcome, m.actor, m.started_at_ms, m.rank \
             FROM matched m \
             ORDER BY m.rank DESC, m.started_at_ms DESC \
             LIMIT lim\
           ) \
           SELECT h.scope, h.turn_id, h.seq, h.status, h.outcome, h.actor, left(t.prompt, 500), \
             ts_headline(\
               'english', left(t.prompt || E'\\n' || t.response, 2000), tsq, \
               'MaxFragments=2, MaxWords=25, MinWords=8, ShortWord=2'\
             ) AS snippet, \
             h.started_at_ms, h.rank \
           FROM top_hits h \
           JOIN public.nanocode_log_turns t ON t.scope = h.scope AND t.turn_id = h.turn_id \
           ORDER BY h.rank DESC, h.started_at_ms DESC; \
         END IF; \
       END\
     $$",
];

const SQLITE_V1: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS nanocode_log_scopes (scope TEXT PRIMARY KEY, tenant TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT '', excluded INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS nanocode_log_scopes_tenant_kind ON nanocode_log_scopes (tenant, kind, scope) WHERE excluded = 0",
    "CREATE TABLE IF NOT EXISTS nanocode_log_sessions (scope TEXT PRIMARY KEY, tenant TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL DEFAULT '', excluded INTEGER NOT NULL DEFAULT 0, parent_scope TEXT, title TEXT NOT NULL DEFAULT '', harness TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', turn_count INTEGER NOT NULL DEFAULT 0, event_count INTEGER NOT NULL DEFAULT 0, first_at_ms INTEGER NOT NULL DEFAULT 0, updated_at_ms INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS nanocode_log_sessions_updated ON nanocode_log_sessions (tenant, updated_at_ms DESC, scope) WHERE excluded = 0",
    "CREATE INDEX IF NOT EXISTS nanocode_log_sessions_parent ON nanocode_log_sessions (parent_scope) WHERE parent_scope IS NOT NULL",
    "CREATE TABLE IF NOT EXISTS nanocode_log_turns (scope TEXT NOT NULL, turn_id TEXT NOT NULL, tenant TEXT NOT NULL DEFAULT '', scope_kind TEXT NOT NULL DEFAULT '', excluded INTEGER NOT NULL DEFAULT 0, seq INTEGER NOT NULL, status TEXT NOT NULL DEFAULT '', outcome TEXT NOT NULL DEFAULT '', actor TEXT NOT NULL DEFAULT '', prompt TEXT NOT NULL DEFAULT '', response TEXT NOT NULL DEFAULT '', started_at_ms INTEGER NOT NULL DEFAULT 0, ended_at_ms INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (scope, turn_id)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS nanocode_log_turns_scope_seq ON nanocode_log_turns (scope, seq) WHERE excluded = 0",
    "CREATE INDEX IF NOT EXISTS nanocode_log_turns_started ON nanocode_log_turns (tenant, started_at_ms DESC, scope) WHERE excluded = 0",
    "CREATE TABLE IF NOT EXISTS nanocode_log_events (scope TEXT NOT NULL, seq INTEGER NOT NULL, ordinal INTEGER NOT NULL, tenant TEXT NOT NULL DEFAULT '', scope_kind TEXT NOT NULL DEFAULT '', excluded INTEGER NOT NULL DEFAULT 0, turn_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, tool TEXT NOT NULL DEFAULT '', call_id TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT '', text TEXT NOT NULL DEFAULT '', payload TEXT NOT NULL DEFAULT '', at_ms INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (scope, seq, ordinal)) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_turn ON nanocode_log_events (scope, turn_id, seq, ordinal) WHERE turn_id <> '' AND excluded = 0",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_tenant_at ON nanocode_log_events (tenant, at_ms DESC, scope) WHERE excluded = 0",
    "CREATE INDEX IF NOT EXISTS nanocode_log_events_tool ON nanocode_log_events (tenant, tool, at_ms DESC) WHERE tool <> '' AND excluded = 0",
];

const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [SQLITE_V1, PG_V1],
    adopt: None,
}];

pub const SCHEMA: Schema = Schema {
    component: "nanocode_log_query",
    migrations: &MIGRATIONS,
};

pub const TABLES_SUMMARY: &str = "nanocode_log_scopes(scope, tenant, kind, excluded, updated_at_ms)
nanocode_log_sessions(scope, tenant, kind, excluded, parent_scope, title, harness, model, turn_count, event_count, first_at_ms, updated_at_ms)
nanocode_log_turns(scope, turn_id, tenant, scope_kind, excluded, seq, status, outcome, actor, prompt, response, started_at_ms, ended_at_ms)
nanocode_log_events(scope, seq, ordinal, tenant, scope_kind, excluded, turn_id, kind, tool, call_id, status, text, payload, at_ms)
nanocode_log_search_events(query_text, scope_filter, tool_filter, max_hits) -> (scope, turn_id, seq, kind, tool, snippet, at_ms, rank)
nanocode_log_search_turns(query_text, scope_filter, max_hits) -> (scope, turn_id, seq, status, outcome, actor, prompt, snippet, started_at_ms, rank)
nanocode_log_grep_events(pattern, scope_filter, tool_filter, max_hits) -> (scope, turn_id, seq, kind, tool, snippet, at_ms) [opt-in pg_trgm]";

pub fn rls_migration_sql(role: &str) -> Result<Vec<String>, LogQueryError> {
    let quoted = quote_identifier(role)?;
    let literal = role.replace('\'', "''");
    Ok(vec![
        format!(
            "DO $$ BEGIN CREATE ROLE {quoted} NOLOGIN NOBYPASSRLS; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        ),
        format!("GRANT {quoted} TO CURRENT_USER"),
        format!(
            "GRANT SELECT ON nanocode_log_scopes, nanocode_log_sessions, \
             nanocode_log_turns, nanocode_log_events TO {quoted}"
        ),
        format!(
            "GRANT EXECUTE ON FUNCTION nanocode_log_search_events(TEXT, TEXT, TEXT, INTEGER), \
             nanocode_log_search_turns(TEXT, TEXT, INTEGER) TO {quoted}"
        ),
        "ALTER TABLE nanocode_log_scopes ENABLE ROW LEVEL SECURITY".to_owned(),
        "ALTER TABLE nanocode_log_sessions ENABLE ROW LEVEL SECURITY".to_owned(),
        "ALTER TABLE nanocode_log_turns ENABLE ROW LEVEL SECURITY".to_owned(),
        "ALTER TABLE nanocode_log_events ENABLE ROW LEVEL SECURITY".to_owned(),
        direct_policy("nanocode_log_scopes", "kind", &quoted),
        direct_policy("nanocode_log_sessions", "kind", &quoted),
        direct_policy("nanocode_log_turns", "scope_kind", &quoted),
        direct_policy("nanocode_log_events", "scope_kind", &quoted),
        format!("COMMENT ON ROLE {quoted} IS 'nanocode read-only log query role ({literal})'"),
    ])
}

pub fn trigram_migration_sql(role: Option<&str>) -> Result<Vec<String>, LogQueryError> {
    let mut statements = vec![
        "CREATE EXTENSION IF NOT EXISTS pg_trgm".to_owned(),
        "DO $$ BEGIN \
           IF EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'btree_gin') THEN \
             EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_events_text_trgm ON nanocode_log_events USING GIN (tenant, left(text, 8192) gin_trgm_ops) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded AND text <> '''''; \
           ELSE \
             EXECUTE 'CREATE INDEX IF NOT EXISTS nanocode_log_events_text_trgm ON nanocode_log_events USING GIN (left(text, 8192) gin_trgm_ops) WITH (fastupdate = on, gin_pending_list_limit = 4096) WHERE NOT excluded AND text <> '''''; \
           END IF; \
         END $$"
            .to_owned(),
        "CREATE OR REPLACE FUNCTION nanocode_log_grep_events(\
           pattern TEXT, scope_filter TEXT DEFAULT '', tool_filter TEXT DEFAULT '', max_hits INTEGER DEFAULT 20\
         ) RETURNS TABLE (\
           scope TEXT, turn_id TEXT, seq BIGINT, kind TEXT, tool TEXT, snippet TEXT, at_ms BIGINT\
         ) LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path = pg_catalog, public SET enable_seqscan = off SET plan_cache_mode = force_generic_plan AS $$\
           #variable_conflict use_column \
          DECLARE \
            like_pat TEXT := '%' || replace(replace(replace(pattern, E'\\\\', E'\\\\\\\\'), '%', E'\\\\%'), '_', E'\\\\_') || '%'; \
            needle TEXT := lower(pattern); \
            has_trgm BOOLEAN := pattern ~ '[[:alnum:]]{3}'; \
            req_tenant TEXT := COALESCE(current_setting('nanocode.tenant', true), ''); \
            req_exclude TEXT[] := CASE \
              WHEN COALESCE(current_setting('nanocode.exclude_kinds', true), '') = '' THEN NULL \
              ELSE string_to_array(current_setting('nanocode.exclude_kinds', true), ',') \
            END; \
            lim INTEGER := LEAST(GREATEST(max_hits, 1), 500); \
            cand_lim INTEGER := LEAST(GREATEST(LEAST(GREATEST(max_hits, 1), 500) * 8, 160), 1200); \
          BEGIN \
            IF pattern IS NULL OR pattern = '' THEN \
              RETURN; \
            END IF; \
            IF scope_filter <> '' THEN \
              IF has_trgm THEN \
                RETURN QUERY \
                WITH top_hits AS MATERIALIZED (\
                  SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms \
                  FROM public.nanocode_log_events e \
                  WHERE NOT e.excluded \
                    AND e.text <> '' \
                    AND e.scope = scope_filter \
                    AND e.tenant = req_tenant \
                    AND left(e.text, 8192) ILIKE like_pat ESCAPE E'\\\\' \
                    AND (tool_filter = '' OR e.tool = tool_filter) \
                    AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
                  ORDER BY e.at_ms DESC \
                  LIMIT lim\
                ) \
                SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
                  substr(left(e.text, 8192), GREATEST(strpos(lower(left(e.text, 8192)), needle) - 80, 1), 240) AS snippet, \
                  h.at_ms \
                FROM top_hits h \
                JOIN public.nanocode_log_events e \
                  ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
                ORDER BY h.at_ms DESC; \
              ELSE \
                RETURN QUERY \
                WITH top_hits AS MATERIALIZED (\
                  SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms \
                  FROM public.nanocode_log_events e \
                  WHERE NOT e.excluded \
                    AND e.text <> '' \
                    AND e.scope = scope_filter \
                    AND e.tenant = req_tenant \
                    AND (left(e.text, 8192) || '') ILIKE like_pat ESCAPE E'\\\\' \
                    AND (tool_filter = '' OR e.tool = tool_filter) \
                    AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
                  ORDER BY e.at_ms DESC \
                  LIMIT lim\
                ) \
                SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
                  substr(left(e.text, 8192), GREATEST(strpos(lower(left(e.text, 8192)), needle) - 80, 1), 240) AS snippet, \
                  h.at_ms \
                FROM top_hits h \
                JOIN public.nanocode_log_events e \
                  ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
                ORDER BY h.at_ms DESC; \
              END IF; \
            ELSE \
              IF NOT has_trgm THEN \
                RAISE EXCEPTION 'nanocode_log_grep_events requires at least 3 consecutive alphanumeric characters when unscoped (or pass scope_filter)' USING ERRCODE = '22023'; \
              END IF; \
              RETURN QUERY \
               WITH matched AS MATERIALIZED (\
                 SELECT e.scope, e.turn_id, e.seq, e.ordinal, e.kind, e.tool, e.at_ms \
                 FROM public.nanocode_log_events e \
                 WHERE NOT e.excluded \
                   AND e.text <> '' \
                   AND e.tenant = req_tenant \
                   AND left(e.text, 8192) ILIKE like_pat ESCAPE E'\\\\' \
                   AND (tool_filter = '' OR e.tool = tool_filter) \
                   AND (req_exclude IS NULL OR NOT (e.scope_kind = ANY(req_exclude))) \
                 LIMIT cand_lim\
               ), \
               top_hits AS MATERIALIZED (\
                 SELECT m.scope, m.turn_id, m.seq, m.ordinal, m.kind, m.tool, m.at_ms \
                 FROM matched m \
                 ORDER BY m.at_ms DESC \
                 LIMIT lim\
               ) \
               SELECT h.scope, h.turn_id, h.seq, h.kind, h.tool, \
                 substr(left(e.text, 8192), GREATEST(strpos(lower(left(e.text, 8192)), needle) - 80, 1), 240) AS snippet, \
                 h.at_ms \
               FROM top_hits h \
               JOIN public.nanocode_log_events e \
                 ON e.scope = h.scope AND e.seq = h.seq AND e.ordinal = h.ordinal AND e.at_ms = h.at_ms \
               ORDER BY h.at_ms DESC; \
             END IF; \
           END\
         $$"
            .to_owned(),
    ];
    if let Some(role) = role {
        let quoted = quote_identifier(role)?;
        statements.push(format!(
            "GRANT EXECUTE ON FUNCTION nanocode_log_grep_events(TEXT, TEXT, TEXT, INTEGER) TO {quoted}"
        ));
    }
    Ok(statements)
}

fn direct_policy(table: &str, kind_col: &str, quoted_role: &str) -> String {
    format!(
        "DROP POLICY IF EXISTS {table}_visible ON {table}; \
         CREATE POLICY {table}_visible ON {table} FOR SELECT TO {quoted_role} USING (\
           NOT excluded \
           AND tenant = (SELECT COALESCE(current_setting('nanocode.tenant', true), '')) \
           AND ((SELECT NULLIF(COALESCE(current_setting('nanocode.exclude_kinds', true), ''), '')) IS NULL \
             OR NOT ({kind_col} = ANY((SELECT string_to_array(current_setting('nanocode.exclude_kinds', true), ',')))))\
         )"
    )
}
