use std::borrow::Cow;
use std::collections::BTreeMap;

use nanocode_durability_core::{
    Migration, Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlSink, StoreError, migrate_format,
    migrate_format_after_miss,
};

use std::sync::atomic::Ordering;

use crate::delta::{Undelta, Undone, is_delta, keyframe_floor, keyframed};
use crate::formats::{LOG_FAMILY, LOG_VERSION};
use crate::sql::{Rows, SqlGates, invalid, signed, unsigned};
use crate::store::{
    ChunkKey, ChunkSink, GateError, Head, LiveSink, Opened, OpenedLive, Resolution, Session,
    SnapshotRows, SnapshotSink, Tip, check, resolve, snapshot_chunks_range, snapshot_key,
    snapshot_rows_range,
};
use crate::wire::{CHECK_BYTES, Encoded, FRAME_HASH, GateChunks, HASH_BYTES, Hash, Kind};

const SCHEMA_LOG: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_log_owner (session BIGINT PRIMARY KEY, epoch BIGINT NOT NULL, id TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_log (session BIGINT NOT NULL, seq BIGINT NOT NULL, body BYTEA NOT NULL, templates BYTEA[], PRIMARY KEY (session, seq)) WITH (fillfactor = 100, toast_tuple_target = 8160)",
    "ALTER TABLE mws_log ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_log_base (session BIGINT NOT NULL, seq BIGINT NOT NULL, PRIMARY KEY (session, seq)) WITH (fillfactor = 100)",
    "CREATE TABLE IF NOT EXISTS mws_log_chunk (session BIGINT NOT NULL, seq BIGINT NOT NULL, ord INTEGER NOT NULL, hash BYTEA NOT NULL, body BYTEA NOT NULL, PRIMARY KEY (session, seq, ord)) WITH (fillfactor = 100, toast_tuple_target = 8160)",
    "ALTER TABLE mws_log_chunk ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_log_template (digest BYTEA PRIMARY KEY, body BYTEA NOT NULL)",
    "ALTER TABLE mws_log_template ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE OR REPLACE FUNCTION mws_log_fence(s bigint, e bigint) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $fence$ BEGIN IF current_setting('transaction_isolation') <> 'read committed' THEN RAISE EXCEPTION 'mws_log_fence: a gate fences only under read committed, not %', current_setting('transaction_isolation'); END IF; PERFORM pg_advisory_xact_lock_shared(s); RETURN EXISTS (SELECT 1 FROM mws_log_owner o WHERE o.session = s AND o.epoch = e); END $fence$",
    "CREATE OR REPLACE FUNCTION mws_log_claim(s bigint, who text, f bigint) RETURNS TABLE (claimed bigint, last_seq bigint, root_seq bigint) LANGUAGE plpgsql VOLATILE AS $claim$ BEGIN IF NOT EXISTS (SELECT 1 FROM nanocode_formats n WHERE n.component = 'gatelog_log' AND n.version = f) THEN RAISE EXCEPTION 'mws_log_claim: the gatelog_log format is not %', f; END IF; PERFORM pg_advisory_xact_lock(s); INSERT INTO mws_log_owner AS o (session, epoch, id) VALUES (s, 1, who) ON CONFLICT (session) DO UPDATE SET epoch = o.epoch + 1 WHERE o.id = excluded.id RETURNING o.epoch INTO claimed; IF claimed IS NULL THEN RETURN; END IF; SELECT coalesce(max(l.seq), 0) INTO last_seq FROM mws_log l WHERE l.session = s; SELECT coalesce(max(b.seq), 0) INTO root_seq FROM mws_log_base b WHERE b.session = s; RETURN NEXT; END $claim$",
];

const PART_FORMAT: i64 = -2;

const PART_SNAPSHOT: i64 = -1;

const PART_HEAD: i64 = 0;

const PART_TEMPLATE: i64 = 1;

const PART_CHUNK: i64 = 2;

const PART_GATE: i64 = 3;

pub(crate) const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [&[], SCHEMA_LOG],
    adopt: None,
}];

const CLAIM: &str = "WITH chk AS (SELECT 1 / (SELECT count(*) FROM nanocode_formats n WHERE n.component = 'gatelog_log' AND n.version = $3::bigint) AS ok), l AS (SELECT pg_advisory_xact_lock($1::bigint) FROM chk), owner AS (INSERT INTO mws_log_owner AS o (session, epoch, id) SELECT $1::bigint, 1, $2::text FROM l ON CONFLICT (session) DO UPDATE SET epoch = o.epoch + 1 WHERE o.id = excluded.id RETURNING o.epoch) SELECT o.epoch, coalesce((SELECT max(g.seq) FROM mws_log g WHERE g.session = $1::bigint), 0), coalesce((SELECT max(b.seq) FROM mws_log_base b WHERE b.session = $1::bigint), 0) FROM owner o";

const TIP: &str = "SELECT o.epoch, coalesce(l.seq, 0), (SELECT coalesce(max(b.seq), 0) FROM mws_log_base b WHERE b.session = o.session), l.tail FROM mws_log_owner o LEFT JOIN LATERAL (SELECT g.seq, substring(g.body FROM octet_length(g.body) - 7) AS tail FROM mws_log g WHERE g.session = o.session ORDER BY g.seq DESC LIMIT 1) l ON true WHERE o.session = $1::bigint";

const GATE_SIMPLE: &str = "WITH l AS (SELECT pg_advisory_xact_lock_shared($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), f AS (SELECT EXISTS (SELECT 1 FROM mws_log_owner o WHERE o.session = $1::bigint AND o.epoch = $2::bigint) AS held FROM l), g AS (INSERT INTO mws_log (session, seq, body) SELECT $1::bigint, $3::bigint, $4::bytea FROM f WHERE f.held AND NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING 1) SELECT count(*) FROM g";

const GATE: &str = "WITH l AS (SELECT pg_advisory_xact_lock_shared($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), f AS (SELECT EXISTS (SELECT 1 FROM mws_log_owner o WHERE o.session = $1::bigint AND o.epoch = $2::bigint) AS held FROM l), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, $3::bigint, $5::bytea, CASE WHEN cardinality($8::bytea[]) = 0 THEN NULL ELSE $8::bytea[] END FROM f WHERE f.held AND NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING seq), b AS (INSERT INTO mws_log_base (session, seq) SELECT $1::bigint, $4::bigint FROM g WHERE $4::bigint > 0 RETURNING 1), c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT $1::bigint, g.seq, CAST(u.ord AS integer) - 1, u.hash, u.body FROM g, unnest($6::bytea[], $7::bytea[]) WITH ORDINALITY AS u(hash, body, ord) RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($9::bytea[], $10::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1), dg AS (DELETE FROM mws_log x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1), dc AS (DELETE FROM mws_log_chunk x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1), db AS (DELETE FROM mws_log_base x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM b), (SELECT count(*) FROM c)";

const GATE_KEEP: &str = "WITH l AS (SELECT pg_advisory_xact_lock_shared($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), f AS (SELECT EXISTS (SELECT 1 FROM mws_log_owner o WHERE o.session = $1::bigint AND o.epoch = $2::bigint) AS held FROM l), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, $3::bigint, $5::bytea, CASE WHEN cardinality($8::bytea[]) = 0 THEN NULL ELSE $8::bytea[] END FROM f WHERE f.held AND NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING seq), b AS (INSERT INTO mws_log_base (session, seq) SELECT $1::bigint, $4::bigint FROM g WHERE $4::bigint > 0 RETURNING 1), c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT $1::bigint, g.seq, CAST(u.ord AS integer) - 1, u.hash, u.body FROM g, unnest($6::bytea[], $7::bytea[]) WITH ORDINALITY AS u(hash, body, ord) RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($9::bytea[], $10::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM b), (SELECT count(*) FROM c)";

const CLAIM_AND_GATE_FRESH_SIMPLE: &str = "WITH l AS (SELECT pg_advisory_xact_lock($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), owner AS (INSERT INTO mws_log_owner (session, epoch, id) SELECT $1::bigint, 1, $2::text FROM l ON CONFLICT (session) DO NOTHING RETURNING epoch), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, 1, $3::bytea, CASE WHEN cardinality($4::bytea[]) = 0 THEN NULL ELSE $4::bytea[] END FROM owner ON CONFLICT (session, seq) DO NOTHING RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($5::bytea[], $6::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1) SELECT count(*) FROM g";

const CLAIM_AND_GATE_FRESH_PLAIN: &str = "WITH l AS (SELECT pg_advisory_xact_lock($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), owner AS (INSERT INTO mws_log_owner (session, epoch, id) SELECT $1::bigint, 1, $2::text FROM l ON CONFLICT (session) DO NOTHING RETURNING epoch), g AS (INSERT INTO mws_log (session, seq, body) SELECT $1::bigint, 1, $3::bytea FROM owner ON CONFLICT (session, seq) DO NOTHING RETURNING 1) SELECT count(*) FROM g";

const CLAIM_AND_GATE_EXISTING_SIMPLE: &str = "WITH l AS (SELECT pg_advisory_xact_lock($1::bigint) WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), cur AS (SELECT o.epoch, coalesce((SELECT max(x.seq) FROM mws_log x WHERE x.session = $1::bigint), 0) AS last_seq, coalesce((SELECT max(x.seq) FROM mws_log_base x WHERE x.session = $1::bigint), 0) AS root_seq FROM l, mws_log_owner o WHERE o.session = $1::bigint AND o.id = $2::text), owner AS (UPDATE mws_log_owner o SET epoch = o.epoch + 1 FROM cur WHERE o.session = $1::bigint AND cur.epoch = $5::bigint AND cur.last_seq = $6::bigint AND cur.root_seq = $7::bigint RETURNING o.epoch), g AS (INSERT INTO mws_log (session, seq, body) SELECT $1::bigint, $3::bigint, $4::bytea FROM owner WHERE NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING 1) SELECT count(*) FROM g";

const CLAIM_AND_GATE_FRESH: &str = "WITH chk AS (SELECT 1 / (SELECT count(*) FROM nanocode_formats n WHERE n.component = 'gatelog_log' AND n.version = $11::bigint) AS ok WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), l AS (SELECT pg_advisory_xact_lock($1::bigint) FROM chk), owner AS (INSERT INTO mws_log_owner (session, epoch, id) SELECT $1::bigint, 1, $2::text FROM l ON CONFLICT (session) DO NOTHING RETURNING epoch), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, $3::bigint, $5::bytea, CASE WHEN cardinality($8::bytea[]) = 0 THEN NULL ELSE $8::bytea[] END FROM owner WHERE $3::bigint = 1 ON CONFLICT (session, seq) DO NOTHING RETURNING seq), b AS (INSERT INTO mws_log_base (session, seq) SELECT $1::bigint, $4::bigint FROM g WHERE $4::bigint > 0 RETURNING 1), c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT $1::bigint, g.seq, CAST(u.ord AS integer) - 1, u.hash, u.body FROM g, unnest($6::bytea[], $7::bytea[]) WITH ORDINALITY AS u(hash, body, ord) RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($9::bytea[], $10::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM b), (SELECT count(*) FROM c)";

const CLAIM_AND_GATE_EXISTING: &str = "WITH chk AS (SELECT 1 / (SELECT count(*) FROM nanocode_formats n WHERE n.component = 'gatelog_log' AND n.version = $11::bigint) AS ok WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), l AS (SELECT pg_advisory_xact_lock($1::bigint) FROM chk), cur AS (SELECT o.epoch, coalesce((SELECT x.seq FROM mws_log x WHERE x.session = $1::bigint ORDER BY x.seq DESC LIMIT 1), 0) AS last_seq, coalesce((SELECT x.seq FROM mws_log_base x WHERE x.session = $1::bigint ORDER BY x.seq DESC LIMIT 1), 0) AS root_seq FROM l, mws_log_owner o WHERE o.session = $1::bigint AND o.id = $2::text), owner AS (UPDATE mws_log_owner o SET epoch = o.epoch + 1 FROM cur WHERE o.session = $1::bigint AND cur.epoch = $12::bigint AND cur.last_seq = $13::bigint AND cur.root_seq = $14::bigint RETURNING o.epoch), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, $3::bigint, $5::bytea, CASE WHEN cardinality($8::bytea[]) = 0 THEN NULL ELSE $8::bytea[] END FROM owner WHERE NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING seq), b AS (INSERT INTO mws_log_base (session, seq) SELECT $1::bigint, $4::bigint FROM g WHERE $4::bigint > 0 RETURNING 1), c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT $1::bigint, g.seq, CAST(u.ord AS integer) - 1, u.hash, u.body FROM g, unnest($6::bytea[], $7::bytea[]) WITH ORDINALITY AS u(hash, body, ord) RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($9::bytea[], $10::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1), dg AS (DELETE FROM mws_log x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1), dc AS (DELETE FROM mws_log_chunk x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1), db AS (DELETE FROM mws_log_base x WHERE x.session = $1::bigint AND x.seq < $4::bigint AND EXISTS (SELECT 1 FROM b) RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM b), (SELECT count(*) FROM c)";

const CLAIM_AND_GATE_EXISTING_KEEP: &str = "WITH chk AS (SELECT 1 / (SELECT count(*) FROM nanocode_formats n WHERE n.component = 'gatelog_log' AND n.version = $11::bigint) AS ok WHERE (1 / CASE WHEN current_setting('transaction_isolation') = 'read committed' THEN 1 ELSE 0 END) = 1), l AS (SELECT pg_advisory_xact_lock($1::bigint) FROM chk), cur AS (SELECT o.epoch, coalesce((SELECT x.seq FROM mws_log x WHERE x.session = $1::bigint ORDER BY x.seq DESC LIMIT 1), 0) AS last_seq, coalesce((SELECT x.seq FROM mws_log_base x WHERE x.session = $1::bigint ORDER BY x.seq DESC LIMIT 1), 0) AS root_seq FROM l, mws_log_owner o WHERE o.session = $1::bigint AND o.id = $2::text), owner AS (UPDATE mws_log_owner o SET epoch = o.epoch + 1 FROM cur WHERE o.session = $1::bigint AND cur.epoch = $12::bigint AND cur.last_seq = $13::bigint AND cur.root_seq = $14::bigint RETURNING o.epoch), g AS (INSERT INTO mws_log (session, seq, body, templates) SELECT $1::bigint, $3::bigint, $5::bytea, CASE WHEN cardinality($8::bytea[]) = 0 THEN NULL ELSE $8::bytea[] END FROM owner WHERE NOT EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint) AND ($3::bigint = 1 OR EXISTS (SELECT 1 FROM mws_log p WHERE p.session = $1::bigint AND p.seq = $3::bigint - 1)) RETURNING seq), b AS (INSERT INTO mws_log_base (session, seq) SELECT $1::bigint, $4::bigint FROM g WHERE $4::bigint > 0 RETURNING 1), c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT $1::bigint, g.seq, CAST(u.ord AS integer) - 1, u.hash, u.body FROM g, unnest($6::bytea[], $7::bytea[]) WITH ORDINALITY AS u(hash, body, ord) RETURNING 1), t AS (INSERT INTO mws_log_template (digest, body) SELECT u.digest, u.body FROM g, unnest($9::bytea[], $10::bytea[]) AS u(digest, body) ON CONFLICT (digest) DO NOTHING RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM b), (SELECT count(*) FROM c)";

const VACUUM_LOG: &str = "VACUUM (SKIP_LOCKED) mws_log, mws_log_chunk, mws_log_base, mws_log_template";

const OPEN_LIVE_CHECKED: &str = "WITH fmt AS MATERIALIZED (SELECT version::bigint AS ver FROM nanocode_formats WHERE component = $3::text), snap AS MATERIALIZED (SELECT body FROM mws_log_template WHERE digest = $2::bytea AND EXISTS (SELECT 1 FROM fmt WHERE ver = $4::bigint)), h AS MATERIALIZED (SELECT o.epoch, coalesce((SELECT max(g.seq) FROM mws_log g WHERE g.session = o.session), 0) AS last, coalesce((SELECT max(b.seq) FROM mws_log_base b WHERE b.session = o.session), 0) AS root FROM mws_log_owner o WHERE o.session = $1::bigint AND EXISTS (SELECT 1 FROM fmt WHERE ver = $4::bigint)), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h JOIN mws_log l ON l.session = $1::bigint WHERE h.last > 0 AND ((EXISTS (SELECT 1 FROM snap) AND l.seq = h.last) OR (NOT EXISTS (SELECT 1 FROM snap) AND l.seq >= CASE WHEN h.root > 0 THEN h.root ELSE 1 END AND l.seq <= h.last))) SELECT ver AS epoch, NULL::bigint AS last, NULL::bigint AS root, NULL::bigint AS seq, NULL::bytea AS body, NULL::bytea AS hash, -2::bigint AS part, NULL::bigint AS ord FROM fmt UNION ALL SELECT NULL, NULL, NULL, NULL, snap.body, NULL, -1, NULL FROM snap UNION ALL SELECT h.epoch, h.last, h.root, NULL, NULL, NULL, 0, NULL FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE NOT EXISTS (SELECT 1 FROM snap) AND EXISTS (SELECT 1 FROM g WHERE t.digest = ANY(g.templates)) UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part NULLS LAST, seq";

const OPEN_LIVE: &str = "WITH snap AS MATERIALIZED (SELECT body FROM mws_log_template WHERE digest = $2::bytea), h AS MATERIALIZED (SELECT o.epoch, coalesce((SELECT max(g.seq) FROM mws_log g WHERE g.session = o.session), 0) AS last, coalesce((SELECT max(b.seq) FROM mws_log_base b WHERE b.session = o.session), 0) AS root FROM mws_log_owner o WHERE o.session = $1::bigint), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h JOIN mws_log l ON l.session = $1::bigint WHERE h.last > 0 AND ((EXISTS (SELECT 1 FROM snap) AND l.seq = h.last) OR (NOT EXISTS (SELECT 1 FROM snap) AND l.seq >= CASE WHEN h.root > 0 THEN h.root ELSE 1 END AND l.seq <= h.last))) SELECT NULL::bigint AS epoch, NULL::bigint AS last, NULL::bigint AS root, NULL::bigint AS seq, snap.body AS body, NULL::bytea AS hash, -1::bigint AS part, NULL::bigint AS ord FROM snap UNION ALL SELECT h.epoch, h.last, h.root, NULL, NULL, NULL, 0, NULL FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE NOT EXISTS (SELECT 1 FROM snap) AND EXISTS (SELECT 1 FROM g WHERE t.digest = ANY(g.templates)) UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part NULLS LAST, seq";

const SEQ_MAX: u64 = i64::MAX.unsigned_abs();

const LIVE: &str = "WITH h AS MATERIALIZED (SELECT o.epoch, (SELECT coalesce(max(g.seq), 0) FROM mws_log g WHERE g.session = o.session) AS last, (SELECT coalesce(max(b.seq), 0) FROM mws_log_base b WHERE b.session = o.session) AS root FROM mws_log_owner o WHERE o.session = $1::bigint), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h CROSS JOIN mws_log l WHERE l.session = $1::bigint AND l.seq >= greatest(h.root, 1) AND l.seq <= h.last) SELECT h.epoch, h.last, h.root, NULL::bigint AS seq, NULL::bytea AS body, NULL::bytea AS hash, 0::bigint AS part, NULL::bigint AS ord FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE t.digest IN (SELECT unnest(g.templates) FROM g WHERE g.templates IS NOT NULL) UNION ALL SELECT NULL, NULL, NULL, c.seq, c.body, c.hash, 2, c.ord FROM h CROSS JOIN mws_log_chunk c WHERE c.session = $1::bigint AND c.seq >= greatest(h.root, 1) AND c.seq <= h.last UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part, seq, ord";

const LIVE_AFTER: &str = "WITH h AS MATERIALIZED (SELECT o.epoch, (SELECT coalesce(max(g.seq), 0) FROM mws_log g WHERE g.session = o.session) AS last, (SELECT coalesce(max(b.seq), 0) FROM mws_log_base b WHERE b.session = o.session) AS root FROM mws_log_owner o WHERE o.session = $1::bigint), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h CROSS JOIN mws_log l WHERE l.session = $1::bigint AND l.seq >= greatest(h.root, $2::bigint + 1, 1) AND l.seq <= h.last) SELECT h.epoch, h.last, h.root, NULL::bigint AS seq, NULL::bytea AS body, NULL::bytea AS hash, 0::bigint AS part, NULL::bigint AS ord FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE t.digest IN (SELECT unnest(g.templates) FROM g WHERE g.templates IS NOT NULL) UNION ALL SELECT NULL, NULL, NULL, c.seq, c.body, c.hash, 2, c.ord FROM h CROSS JOIN mws_log_chunk c WHERE c.session = $1::bigint AND c.seq >= greatest(h.root, $2::bigint + 1, 1) AND c.seq <= h.last UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part, seq, ord";

const LIVE_RANGE: &str = "WITH h AS MATERIALIZED (SELECT o.epoch, (SELECT coalesce(max(g.seq), 0) FROM mws_log g WHERE g.session = o.session) AS last, (SELECT coalesce(max(b.seq), 0) FROM mws_log_base b WHERE b.session = o.session) AS root FROM mws_log_owner o WHERE o.session = $1::bigint), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h CROSS JOIN mws_log l WHERE l.session = $1::bigint AND l.seq >= greatest(h.root, $2::bigint + 1, 1) AND l.seq <= least(h.last, $3::bigint)) SELECT h.epoch, h.last, h.root, NULL::bigint AS seq, NULL::bytea AS body, NULL::bytea AS hash, 0::bigint AS part, NULL::bigint AS ord FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE t.digest IN (SELECT unnest(g.templates) FROM g WHERE g.templates IS NOT NULL) UNION ALL SELECT NULL, NULL, NULL, c.seq, c.body, c.hash, 2, c.ord FROM h CROSS JOIN mws_log_chunk c WHERE c.session = $1::bigint AND c.seq >= greatest(h.root, $2::bigint + 1, 1) AND c.seq <= least(h.last, $3::bigint) UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part, seq, ord";

const GATES_AFTER: &str = "WITH h AS MATERIALIZED (SELECT o.epoch, (SELECT coalesce(max(g.seq), 0) FROM mws_log g WHERE g.session = o.session) AS last, (SELECT coalesce(max(b.seq), 0) FROM mws_log_base b WHERE b.session = o.session) AS root FROM mws_log_owner o WHERE o.session = $1::bigint), g AS MATERIALIZED (SELECT l.seq, l.body, l.templates FROM h CROSS JOIN mws_log l WHERE l.session = $1::bigint AND l.seq >= greatest(h.root, $2::bigint + 1, 1) AND l.seq <= least(h.last, $3::bigint)) SELECT h.epoch, h.last, h.root, NULL::bigint AS seq, NULL::bytea AS body, NULL::bytea AS hash, 0::bigint AS part, NULL::bigint AS ord FROM h UNION ALL SELECT NULL, NULL, NULL, NULL, t.body, t.digest, 1, NULL FROM mws_log_template t WHERE t.digest IN (SELECT unnest(g.templates) FROM g WHERE g.templates IS NOT NULL) UNION ALL SELECT NULL, NULL, NULL, c.seq, c.body, c.hash, 2, c.ord FROM h CROSS JOIN mws_log_chunk c WHERE c.session = $1::bigint AND c.seq >= greatest(h.root, $2::bigint + 1, 1) AND c.seq <= least(h.last, $3::bigint) AND c.ord = 0 UNION ALL SELECT NULL, NULL, NULL, g.seq, g.body, NULL, NULL, NULL FROM g ORDER BY part, seq, ord";

const SESSION_TIPS: &str = "SELECT o.id, coalesce((SELECT g.seq FROM mws_log g WHERE g.session = o.session ORDER BY g.seq DESC LIMIT 1), 0) FROM mws_log_owner o ORDER BY o.id";

/// The chunk rows the keys name, and for a framed gate the one row holding all its chunks.
const CHUNKS: &str = "SELECT DISTINCT ON (c.seq, c.ord) c.seq, c.ord::bigint, c.hash, c.body FROM unnest(CAST(string_to_array($2::text, ',') AS BIGINT[]), CAST(string_to_array($3::text, ',') AS INTEGER[])) AS k(seq, ord) JOIN mws_log_chunk c ON c.session = $1::bigint AND c.seq = k.seq AND (c.ord = k.ord OR (c.ord = 0 AND c.hash = $4::bytea)) ORDER BY c.seq, c.ord";

const CHUNKS_INT4: &str = "SELECT DISTINCT ON (c.seq, c.ord) c.seq, c.ord, c.hash, c.body FROM unnest(CAST(string_to_array($2::text, ',') AS BIGINT[]), CAST(string_to_array($3::text, ',') AS INTEGER[])) AS k(seq, ord) JOIN mws_log_chunk c ON c.session = $1::bigint AND c.seq = k.seq AND (c.ord = k.ord OR (c.ord = 0 AND c.hash = $4::bytea)) ORDER BY c.seq, c.ord";

pub(crate) const TEMPLATE: &str = "SELECT body FROM mws_log_template WHERE digest = $1::bytea";

pub(crate) const SNAPSHOT_ROWS_BY_KEYS: &str =
    "SELECT digest, body FROM mws_log_template WHERE digest = ANY($1::bytea[]) ORDER BY digest";

const PUT_TEMPLATE: &str = "INSERT INTO mws_log_template (digest, body) VALUES ($1::bytea, $2::bytea) ON CONFLICT (digest) DO NOTHING";

const SNAPSHOT_ROWS: &str = "SELECT digest, body FROM mws_log_template WHERE digest >= $1::bytea AND digest < $2::bytea ORDER BY digest";

const READ_FORMAT_LOG: &str = "SELECT version FROM nanocode_formats WHERE component = $1::text";

const PUT_SNAPSHOT: &str = "INSERT INTO mws_log_template (digest, body) VALUES ($1::bytea, $2::bytea) ON CONFLICT (digest) DO UPDATE SET body = excluded.body";

const RECLAIM: &str = "WITH r AS (SELECT coalesce(max(b.seq), 0) AS root FROM mws_log_base b WHERE b.session = $1::bigint), g AS (DELETE FROM mws_log x USING r WHERE x.session = $1::bigint AND x.seq < r.root RETURNING 1), c AS (DELETE FROM mws_log_chunk x USING r WHERE x.session = $1::bigint AND x.seq < r.root RETURNING 1), b AS (DELETE FROM mws_log_base x USING r WHERE x.session = $1::bigint AND x.seq < r.root RETURNING 1) SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM c), (SELECT count(*) FROM b)";

const FORGET: &str = "WITH o AS (DELETE FROM mws_log_owner WHERE session = $1::bigint AND id = $2::text RETURNING session), g AS (DELETE FROM mws_log x USING o WHERE x.session = o.session RETURNING 1), c AS (DELETE FROM mws_log_chunk x USING o WHERE x.session = o.session RETURNING 1), b AS (DELETE FROM mws_log_base x USING o WHERE x.session = o.session RETURNING 1), s AS (DELETE FROM mws_log_template WHERE digest >= $3::bytea AND digest < $4::bytea RETURNING 1) SELECT (SELECT count(*) FROM o), (SELECT count(*) FROM g), (SELECT count(*) FROM c), (SELECT count(*) FROM b)";

const PARTITIONED_HEAD: &str =
    "SELECT epoch, last, root, id FROM mws_head WHERE session = $1::bigint";

const PARTITIONED_SESSIONS: &str = "SELECT session, epoch, id FROM mws_head";

const HAS_PARTITIONED: &str =
    "SELECT EXISTS (SELECT 1 FROM pg_class WHERE relname = 'mws_head' AND relkind = 'r')";

const MIGRATE_OWNER: &str = "INSERT INTO mws_log_owner (session, epoch, id) SELECT session, epoch, id FROM mws_head WHERE session = $1::bigint ON CONFLICT (session) DO NOTHING RETURNING epoch";

const MIGRATE_GATES: &str = "WITH g AS (INSERT INTO mws_log (session, seq, body) SELECT session, seq, body FROM mws_gate WHERE session = $1::bigint ORDER BY seq ON CONFLICT (session, seq) DO NOTHING RETURNING 1) SELECT count(*) FROM g";

const MIGRATE_BASE: &str = "INSERT INTO mws_log_base (session, seq) SELECT session, root FROM mws_head WHERE session = $1::bigint AND root > 0 ON CONFLICT (session, seq) DO NOTHING";

const MIGRATE_CHUNKS: &str = "WITH c AS (INSERT INTO mws_log_chunk (session, seq, ord, hash, body) SELECT session, seq, ord, hash, body FROM mws_chunk WHERE session = $1::bigint ON CONFLICT (session, seq, ord) DO NOTHING RETURNING 1) SELECT count(*) FROM c";

const MIGRATE_TEMPLATES: &str = "WITH t AS (INSERT INTO mws_log_template (digest, body) SELECT digest, body FROM mws_template ON CONFLICT (digest) DO NOTHING RETURNING 1) SELECT count(*) FROM t";

const VERIFY_PARTITION: &str = "SELECT (SELECT count(*) FROM mws_gate WHERE session = $1::bigint AND seq >= $2::bigint), (SELECT count(*) FROM mws_chunk WHERE session = $1::bigint AND seq >= $2::bigint), (SELECT substring(g.body FROM octet_length(g.body) - 7) FROM mws_gate g WHERE g.session = $1::bigint ORDER BY g.seq DESC LIMIT 1)";

const VERIFY_LOG: &str = "SELECT (SELECT count(*) FROM mws_log WHERE session = $1::bigint AND seq >= $2::bigint), (SELECT count(*) FROM mws_log_chunk WHERE session = $1::bigint AND seq >= $2::bigint), (SELECT substring(g.body FROM octet_length(g.body) - 7) FROM mws_log g WHERE g.session = $1::bigint ORDER BY g.seq DESC LIMIT 1)";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigratedSession {
    pub gates: u64,
    pub chunks: u64,
    pub verified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reclaimed {
    pub gates: u64,
    pub chunks: u64,
    pub bases: u64,
}

impl<H: Sql + ?Sized> SqlGates<H> {
    async fn log_query(
        &self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        sql: &'static str,
        params: Vec<SqlParam<'_>>,
        sink: &mut dyn SqlSink,
    ) -> Result<(), StoreError> {
        self.ensure_log().await?;
        let statements = [SqlQuery { sql, params }];
        self.host
            .stream(access, settle, operation, &statements, sink)
            .await
    }

    async fn ensure_log(&self) -> Result<(), StoreError> {
        if self.checked.load(Ordering::Acquire) {
            return Ok(());
        }
        migrate_format(self.host.as_ref(), LOG_FAMILY, &MIGRATIONS).await?;
        self.checked.store(true, Ordering::Release);
        Ok(())
    }

    async fn ensure_log_after_miss(&self) -> Result<bool, StoreError> {
        if self.checked.load(Ordering::Acquire) {
            return Ok(false);
        }
        let fresh = migrate_format_after_miss(self.host.as_ref(), LOG_FAMILY, &MIGRATIONS).await?;
        self.checked.store(true, Ordering::Release);
        if fresh {
            self.has_partitioned.store(1, Ordering::Release);
        }
        Ok(fresh)
    }

    async fn log_ints<const N: usize>(
        &self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        sql: &'static str,
        params: Vec<SqlParam<'_>>,
    ) -> Result<Option<[i64; N]>, StoreError> {
        let rows = self.log_rows()?;
        let mut read = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if read.is_some() {
                return Err(invalid(format!("{operation} answered more than one row")));
            }
            let mut values = [0; N];
            for (at, value) in values.iter_mut().enumerate() {
                *value = rows.int(columns, at)?;
            }
            read = Some(values);
            Ok(())
        };
        self.log_query(access, settle, operation, sql, params, &mut sink)
            .await?;
        Ok(read)
    }

    pub async fn reclaim(&self, session: &Session) -> Result<Reclaimed, StoreError> {
        match self
            .log_ints::<3>(
                SqlAccess::Write,
                Settle::Durable,
                "mws_log_reclaim",
                RECLAIM,
                vec![SqlParam::Int(signed(session.key()))],
            )
            .await?
        {
            Some([gates, chunks, bases]) => Ok(Reclaimed {
                gates: unsigned(gates),
                chunks: unsigned(chunks),
                bases: unsigned(bases),
            }),
            None => Err(invalid("mws_log_reclaim answered no row")),
        }
    }

    pub(crate) async fn forget_log(&self, session: &Session) -> Result<bool, StoreError> {
        let (snap, snap_end) = snapshot_rows_range(session);
        match self
            .log_ints::<4>(
                SqlAccess::Write,
                Settle::Durable,
                "mws_log_forget",
                FORGET,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Bytes(&snap),
                    SqlParam::Bytes(&snap_end),
                ],
            )
            .await?
        {
            Some([owners, ..]) => Ok(owners == 1),
            None => Err(invalid("mws_log_forget answered no row")),
        }
    }

    pub(crate) async fn claim_log(&self, session: &Session) -> Result<Head, StoreError> {
        match self
            .log_ints::<3>(
                SqlAccess::Write,
                Settle::Ordered,
                "mws_log_claim",
                CLAIM,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Int(i64::from(LOG_VERSION)),
                ],
            )
            .await?
        {
            Some([epoch, last, root]) => Ok(Head {
                epoch: unsigned(epoch),
                last: unsigned(last),
                root: unsigned(root),
                deferred_base: 0,
            }),
            None => Err(StoreError::NotCommitted(format!(
                "session {} shares its key with another session",
                session.id()
            ))),
        }
    }

    pub(crate) async fn tip_log(&self, session: &Session) -> Result<Option<Tip>, StoreError> {
        let rows = self.log_rows()?;
        let mut read: Option<Tip> = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if read.is_some() {
                return Err(invalid("mws_log_tip answered more than one row"));
            }
            read = Some(Self::parse_tip_log(rows, columns)?);
            Ok(())
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_tip",
            TIP,
            vec![SqlParam::Int(signed(session.key()))],
            &mut sink,
        )
        .await?;
        Ok(read)
    }

    fn parse_tip_log(rows: Rows, columns: &[Option<&[u8]>]) -> Result<Tip, StoreError> {
        let head = rows.head(columns)?;
        let check = match columns.get(3).copied().flatten() {
            None => None,
            Some(_) => {
                let tail = rows.bytes(columns, 3)?;
                if tail.len() != CHECK_BYTES {
                    return Err(invalid(format!(
                        "gate {} is shorter than its check",
                        head.last
                    )));
                }
                check(&tail)
            }
        };
        if check.is_none() != (head.last == 0) {
            return Err(invalid("a tip's check and last gate disagree"));
        }
        Ok(Tip { head, check })
    }

    pub(crate) async fn append_log(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
        templates: &[Hash],
        uploads: &[(Hash, &[u8])],
    ) -> Result<Head, GateError> {
        let seq = gate.header.seq;
        if crate::sim::mutated(crate::sim::Mutation::SqlGateSplit) {
            self.tip_log(session).await.map_err(GateError::Backend)?;
        }
        if gate.header.epoch != head.epoch || seq != head.next() {
            return Err(self.fenced_log(session).await);
        }
        let deferred = if gate.header.kind == Kind::Compaction {
            0_i64
        } else {
            signed(head.deferred_base)
        };
        let rows = self.log_rows().map_err(GateError::Backend)?;
        let delta = crate::formats::gate_deltas_written().then(|| {
            let whole = (keyframed(seq)
                && !crate::sim::mutated(crate::sim::Mutation::DeltaKeyframeSkipped))
                || (gate.header.kind == Kind::Compaction
                    && !crate::sim::mutated(crate::sim::Mutation::DeltaCompactionChained));
            crate::delta::encode_next(
                &self.deltas,
                session.key(),
                seq,
                whole,
                &gate.bytes,
                gate.plain_bytes.as_ref().map(|(lvl, buf)| (*lvl, buf.as_slice())),
            )
        });
        let stored: &[u8] = delta
            .as_ref()
            .and_then(|delta| delta.row.as_deref())
            .unwrap_or(&gate.bytes);
        let stored_len = stored.len() as u64;
        let mut answer = None;
        let simple =
            gate.chunks.is_empty() && templates.is_empty() && uploads.is_empty() && deferred == 0;
        let ran = if simple {
            let params = vec![
                SqlParam::Int(signed(session.key())),
                SqlParam::Int(signed(head.epoch)),
                SqlParam::Int(signed(seq)),
                SqlParam::Bytes(stored),
            ];
            let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
                answer = Some([unsigned(rows.int(columns, 0)?), 0, 0]);
                Ok(())
            };
            self.log_query(
                SqlAccess::Write,
                Settle::Durable,
                "mws_log_gate",
                GATE_SIMPLE,
                params,
                &mut sink,
            )
            .await
        } else {
            let hashes: Vec<&[u8]> = gate.chunks.iter().map(|row| row.hash.as_slice()).collect();
            let bodies: Vec<&[u8]> = gate.chunks.iter().map(|row| row.body.as_slice()).collect();
            let named: Vec<&[u8]> = templates.iter().map(<[u8; HASH_BYTES]>::as_slice).collect();
            let digests: Vec<&[u8]> = uploads
                .iter()
                .map(|(digest, _)| digest.as_slice())
                .collect();
            let texts: Vec<&[u8]> = uploads.iter().map(|(_, body)| *body).collect();
            let params = vec![
                SqlParam::Int(signed(session.key())),
                SqlParam::Int(signed(head.epoch)),
                SqlParam::Int(signed(seq)),
                SqlParam::Int(deferred),
                SqlParam::Bytes(stored),
                SqlParam::BytesArray(&hashes),
                SqlParam::BytesArray(&bodies),
                SqlParam::BytesArray(&named),
                SqlParam::BytesArray(&digests),
                SqlParam::BytesArray(&texts),
            ];
            let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
                let mut counts = [0; 3];
                for (at, count) in counts.iter_mut().enumerate() {
                    *count = unsigned(rows.int(columns, at)?);
                }
                answer = Some(counts);
                Ok(())
            };
            let gate_sql = if crate::sim::mutated(crate::sim::Mutation::CompactionRowsKept) {
                GATE_KEEP
            } else {
                GATE
            };
            self.log_query(
                SqlAccess::Write,
                Settle::Durable,
                "mws_log_gate",
                gate_sql,
                params,
                &mut sink,
            )
            .await
        };
        match (&ran, answer.map(|[gates, _, _]| gates), delta) {
            (
                Ok(()),
                Some(1),
                Some(crate::delta::Delta {
                    row,
                    plain: Some(plain),
                }),
            ) => {
                crate::delta::remember(&self.deltas, session.key(), seq, row.is_some(), &plain);
            }
            (_, _, None) => {}
            _ => {
                self.deltas.remove_if(&session.key(), |_| true);
            }
        }
        if matches!((&ran, answer.map(|[gates, _, _]| gates)), (Ok(()), Some(1))) {
            self.last_stored.insert(session.key(), stored_len);
            if deferred > 0 && !crate::sim::mutated(crate::sim::Mutation::CompactionRowsKept) {
                self.retired_log
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        match ran {
            Ok(()) => {}
            Err(StoreError::Unadmitted { .. } | StoreError::Queued { .. }) => {
                return Err(GateError::Backend(StoreError::NotCommitted(
                    "the gate was never sent".to_owned(),
                )));
            }
            Err(_) => return Err(GateError::Uncertain),
        }
        let [gates, bases, chunks] = answer
            .ok_or_else(|| GateError::Backend(invalid("the gate statement answered no row")))?;
        let base = u64::from(deferred > 0);
        match gates {
            1 if chunks == gate.chunks.len() as u64 && bases == base => {
                Ok(head.after_log(gate.header.kind, seq))
            }
            1 => Err(GateError::Backend(invalid(format!(
                "gate {seq} landed {chunks} of {} chunk rows and {bases} of {base} base rows",
                gate.chunks.len()
            )))),
            0 if crate::sim::mutated(crate::sim::Mutation::SqlFenceUnchecked) => {
                Ok(head.after_log(gate.header.kind, seq))
            }
            0 => {
                let tip = self
                    .tip_log(session)
                    .await
                    .map_err(|_| GateError::Uncertain)?
                    .ok_or_else(|| {
                        GateError::Backend(StoreError::NotCommitted(
                            "the session was never claimed".to_owned(),
                        ))
                    })?;
                match resolve(gate, head, tip) {
                    Resolution::Committed(_) => Ok(head.after_log(gate.header.kind, seq)),
                    Resolution::Retry | Resolution::Fenced(_) => {
                        Err(GateError::Fenced { head: tip.head })
                    }
                }
            }
            landed => Err(GateError::Backend(invalid(format!(
                "gate {seq} landed {landed} gate rows"
            )))),
        }
    }

    pub(crate) async fn claim_and_append_log(
        &self,
        session: &Session,
        expected: Head,
        gate: &Encoded,
        templates: &[Hash],
        uploads: &[(Hash, &[u8])],
    ) -> Result<Head, GateError> {
        let next_epoch = expected.epoch.checked_add(1).ok_or_else(|| {
            GateError::Backend(invalid("session epoch overflowed"))
        })?;
        let seq = gate.header.seq;
        let head = Head {
            epoch: next_epoch,
            ..expected
        };
        if gate.header.epoch != next_epoch || seq != head.next() {
            return Err(self.fenced_log(session).await);
        }
        let deferred = if gate.header.kind == Kind::Compaction {
            0_i64
        } else {
            signed(head.deferred_base)
        };
        let rows = self.log_rows().map_err(GateError::Backend)?;
        let delta = crate::formats::gate_deltas_written().then(|| {
            let whole = (keyframed(seq)
                && !crate::sim::mutated(crate::sim::Mutation::DeltaKeyframeSkipped))
                || (gate.header.kind == Kind::Compaction
                    && !crate::sim::mutated(crate::sim::Mutation::DeltaCompactionChained));
            crate::delta::encode_next(
                &self.deltas,
                session.key(),
                seq,
                whole,
                &gate.bytes,
                gate.plain_bytes.as_ref().map(|(lvl, buf)| (*lvl, buf.as_slice())),
            )
        });
        let stored: &[u8] = delta
            .as_ref()
            .and_then(|delta| delta.row.as_deref())
            .unwrap_or(&gate.bytes);
        let stored_len = stored.len() as u64;
        let simple = gate.chunks.is_empty() && deferred == 0 && self.checked.load(Ordering::Acquire);
        let hashes: Vec<&[u8]> = gate.chunks.iter().map(|row| row.hash.as_slice()).collect();
        let bodies: Vec<&[u8]> = gate.chunks.iter().map(|row| row.body.as_slice()).collect();
        let named: Vec<&[u8]> = templates.iter().map(<[u8; HASH_BYTES]>::as_slice).collect();
        let digests: Vec<&[u8]> = uploads
            .iter()
            .map(|(digest, _)| digest.as_slice())
            .collect();
        let texts: Vec<&[u8]> = uploads.iter().map(|(_, body)| *body).collect();
        let (sql, params, single_col) = if simple && expected.epoch == 0 && seq == 1 && templates.is_empty() && uploads.is_empty() {
            (
                CLAIM_AND_GATE_FRESH_PLAIN,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Bytes(stored),
                ],
                true,
            )
        } else if simple && expected.epoch == 0 && seq == 1 {
            (
                CLAIM_AND_GATE_FRESH_SIMPLE,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Bytes(stored),
                    SqlParam::BytesArray(&named),
                    SqlParam::BytesArray(&digests),
                    SqlParam::BytesArray(&texts),
                ],
                true,
            )
        } else if simple && expected.epoch > 0 && templates.is_empty() && uploads.is_empty() {
            (
                CLAIM_AND_GATE_EXISTING_SIMPLE,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Int(signed(seq)),
                    SqlParam::Bytes(stored),
                    SqlParam::Int(signed(expected.epoch)),
                    SqlParam::Int(signed(expected.last)),
                    SqlParam::Int(signed(expected.root)),
                ],
                true,
            )
        } else if expected.epoch == 0 {
            (
                CLAIM_AND_GATE_FRESH,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Int(signed(seq)),
                    SqlParam::Int(deferred),
                    SqlParam::Bytes(stored),
                    SqlParam::BytesArray(&hashes),
                    SqlParam::BytesArray(&bodies),
                    SqlParam::BytesArray(&named),
                    SqlParam::BytesArray(&digests),
                    SqlParam::BytesArray(&texts),
                    SqlParam::Int(i64::from(LOG_VERSION)),
                ],
                false,
            )
        } else {
            let claim_sql = if crate::sim::mutated(crate::sim::Mutation::CompactionRowsKept) {
                CLAIM_AND_GATE_EXISTING_KEEP
            } else {
                CLAIM_AND_GATE_EXISTING
            };
            (
                claim_sql,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                    SqlParam::Int(signed(seq)),
                    SqlParam::Int(deferred),
                    SqlParam::Bytes(stored),
                    SqlParam::BytesArray(&hashes),
                    SqlParam::BytesArray(&bodies),
                    SqlParam::BytesArray(&named),
                    SqlParam::BytesArray(&digests),
                    SqlParam::BytesArray(&texts),
                    SqlParam::Int(i64::from(LOG_VERSION)),
                    SqlParam::Int(signed(expected.epoch)),
                    SqlParam::Int(signed(expected.last)),
                    SqlParam::Int(signed(expected.root)),
                ],
                false,
            )
        };
        let mut answer = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if single_col {
                answer = Some([unsigned(rows.int(columns, 0)?), 0, 0]);
            } else {
                let mut counts = [0; 3];
                for (at, count) in counts.iter_mut().enumerate() {
                    *count = unsigned(rows.int(columns, at)?);
                }
                answer = Some(counts);
            }
            Ok(())
        };
        let ran = self
            .log_query(
                SqlAccess::Write,
                Settle::Durable,
                "mws_log_claim_gate",
                sql,
                params,
                &mut sink,
            )
            .await;
        match (&ran, answer.map(|[gates, _, _]| gates), delta) {
            (
                Ok(()),
                Some(1),
                Some(crate::delta::Delta {
                    row,
                    plain: Some(plain),
                }),
            ) => {
                crate::delta::remember(&self.deltas, session.key(), seq, row.is_some(), &plain);
                self.last_stored.insert(session.key(), stored_len);
            }
            (Ok(()), Some(1), None) => {
                self.last_stored.insert(session.key(), stored_len);
            }
            (_, _, None) => {}
            _ => {
                self.deltas.remove_if(&session.key(), |_| true);
            }
        }
        match ran {
            Ok(()) => {}
            Err(StoreError::Unadmitted { .. } | StoreError::Queued { .. }) => {
                return Err(GateError::Backend(StoreError::NotCommitted(
                    "the gate was never sent".to_owned(),
                )));
            }
            Err(_) => return Err(GateError::Uncertain),
        }
        let [gates, bases, chunks] = answer
            .ok_or_else(|| GateError::Backend(invalid("the gate statement answered no row")))?;
        let base = u64::from(deferred > 0);
        match gates {
            1 if chunks == gate.chunks.len() as u64 && bases == base => {
                if deferred > 0 && !crate::sim::mutated(crate::sim::Mutation::CompactionRowsKept) {
                    self.retired_log
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                Ok(head.after_log(gate.header.kind, seq))
            }
            1 => Err(GateError::Backend(invalid(format!(
                "gate {seq} landed {chunks} of {} chunk rows and {bases} of {base} base rows",
                gate.chunks.len()
            )))),
            0 => {
                let tip = self
                    .tip_log(session)
                    .await
                    .map_err(|_| GateError::Uncertain)?
                    .ok_or_else(|| {
                        GateError::Backend(StoreError::NotCommitted(
                            "the session was never claimed".to_owned(),
                        ))
                    })?;
                match resolve(gate, head, tip) {
                    Resolution::Committed(_) => Ok(head.after_log(gate.header.kind, seq)),
                    Resolution::Retry | Resolution::Fenced(_) => {
                        Err(GateError::Fenced { head: tip.head })
                    }
                }
            }
            landed => Err(GateError::Backend(invalid(format!(
                "gate {seq} landed {landed} gate rows"
            )))),
        }
    }

    pub(crate) async fn open_live_log(
        &self,
        session: &Session,
        snapshot: &mut dyn SnapshotSink,
        live_sink: &mut dyn LiveSink,
    ) -> Result<OpenedLive, StoreError> {
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let key = signed(session.key());
        let rows = self.log_rows()?;
        let known = u64::from(LOG_VERSION);
        let source = self.row_source();
        if let Some(ref source) = source {
            snapshot.rows(source, &start);
        }
        let checked = self.checked.load(Ordering::Acquire);
        let mut found_snap = false;
        let mut tip: Option<Tip> = None;
        let mut format_ok = checked;
        let mut live_rows = LiveRows::new(session.key(), rows, live_sink);
        let ran = if !checked {
            let statements = [SqlQuery {
                sql: OPEN_LIVE_CHECKED,
                params: vec![
                    SqlParam::Int(key),
                    SqlParam::Bytes(&start),
                    SqlParam::Text(LOG_FAMILY),
                    SqlParam::Int(i64::from(LOG_VERSION)),
                ],
            }];
            let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                let part = match columns.get(6).copied().flatten() {
                    Some(_) => rows.int(columns, 6)?,
                    None => PART_GATE,
                };
                match part {
                    PART_FORMAT => {
                        let stored = unsigned(rows.int(columns, 0)?);
                        if stored > known {
                            return Err(StoreError::UnsupportedFormat {
                                component: LOG_FAMILY,
                                stored,
                                known: u32::from(LOG_VERSION),
                            });
                        }
                        if stored == known {
                            format_ok = true;
                        }
                        Ok(())
                    }
                    PART_SNAPSHOT => {
                        found_snap = true;
                        snapshot.row(&[], &rows.bytes(columns, 4)?)
                    }
                    PART_HEAD => {
                        let head = rows.head(columns)?;
                        tip = Some(Tip { head, check: None });
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                    PART_GATE => {
                        let seq = unsigned(rows.int(columns, 3)?);
                        if let Some(ref mut t) = tip
                            && seq == t.head.last
                        {
                            let body = rows.bytes(columns, 4)?;
                            if body.len() < CHECK_BYTES {
                                return Err(invalid(format!(
                                    "gate {} is shorter than its check",
                                    t.head.last
                                )));
                            }
                            t.check = check(&body[body.len() - CHECK_BYTES..]);
                        }
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                    _ => {
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                }
            };
            self.host
                .stream(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_open_live",
                    &statements,
                    &mut each,
                )
                .await
        } else {
            let statements = [SqlQuery {
                sql: OPEN_LIVE,
                params: vec![SqlParam::Int(key), SqlParam::Bytes(&start)],
            }];
            let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                let part = match columns.get(6).copied().flatten() {
                    Some(_) => rows.int(columns, 6)?,
                    None => PART_GATE,
                };
                match part {
                    PART_SNAPSHOT => {
                        found_snap = true;
                        snapshot.row(&[], &rows.bytes(columns, 4)?)
                    }
                    PART_HEAD => {
                        let head = rows.head(columns)?;
                        tip = Some(Tip { head, check: None });
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                    PART_GATE => {
                        let seq = unsigned(rows.int(columns, 3)?);
                        if let Some(ref mut t) = tip
                            && seq == t.head.last
                        {
                            let body = rows.bytes(columns, 4)?;
                            if body.len() < CHECK_BYTES {
                                return Err(invalid(format!(
                                    "gate {} is shorter than its check",
                                    t.head.last
                                )));
                            }
                            t.check = check(&body[body.len() - CHECK_BYTES..]);
                        }
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                    _ => {
                        if !found_snap {
                            live_rows.row(columns)?;
                        }
                        Ok(())
                    }
                }
            };
            self.host
                .stream(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_open_live",
                    &statements,
                    &mut each,
                )
                .await
        };
        if !checked {
            match ran {
                Ok(()) if format_ok => {
                    self.checked.store(true, Ordering::Release);
                }
                Err(error @ StoreError::UnsupportedFormat { .. }) => return Err(error),
                Ok(()) | Err(_) => {
                    if self.ensure_log_after_miss().await? {
                        return Ok(OpenedLive::Absent);
                    }
                    // Retry now that schema is ensured.
                    return Box::pin(self.open_live_log(session, snapshot, live_sink)).await;
                }
            }
        } else {
            ran?;
        }
        if found_snap {
            if let Some(tip) = tip {
                if let Some(ref source) = source {
                    if let Some(missing) = snapshot.lazy_rows(source, &start) {
                        if !missing.is_empty() {
                            let slices: Vec<&[u8]> = missing.iter().map(Vec::as_slice).collect();
                            let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                                let digest = rows.bytes(columns, 0)?;
                                let suffix = digest.get(prefix..).ok_or_else(|| {
                                    invalid("a snapshot row's key is shorter than its session's")
                                })?;
                                snapshot.row(suffix, &rows.bytes(columns, 1)?)
                            };
                            self.log_query(
                                SqlAccess::Read,
                                Settle::Durable,
                                "mws_log_snapshot_missing",
                                SNAPSHOT_ROWS_BY_KEYS,
                                vec![SqlParam::BytesArray(&slices)],
                                &mut each,
                            )
                            .await?;
                        }
                        return Ok(OpenedLive::Snapshot(tip));
                    }
                }
                let mut from = start;
                from.push(0);
                let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                    let digest = rows.bytes(columns, 0)?;
                    let suffix = digest.get(prefix..).ok_or_else(|| {
                        invalid("a snapshot row's key is shorter than its session's")
                    })?;
                    snapshot.row(suffix, &rows.bytes(columns, 1)?)
                };
                self.log_query(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_snapshot_rows",
                    SNAPSHOT_ROWS,
                    vec![SqlParam::Bytes(&from), SqlParam::Bytes(&end)],
                    &mut each,
                )
                .await?;
                return Ok(OpenedLive::Snapshot(tip));
            }
        }
        let Some(tip) = tip else {
            if self.has_partitioned.load(Ordering::Acquire) != 1 {
                if let Ok(Some(_)) = self.migrate_session(session).await {
                    let head = self.live_log_once(session, live_sink).await?;
                    return Ok(OpenedLive::Live(head, None));
                }
            }
            return Ok(OpenedLive::Absent);
        };
        if tip.head.last == 0 {
            return Ok(OpenedLive::Live(tip.head, None));
        }
        let head = live_rows.finish()?;
        Ok(OpenedLive::Live(head, tip.check))
    }

    async fn fenced_log(&self, session: &Session) -> GateError {
        match self.tip_log(session).await {
            Ok(Some(tip)) => GateError::Fenced { head: tip.head },
            Ok(None) => GateError::Backend(StoreError::NotCommitted(
                "the session was never claimed".to_owned(),
            )),
            Err(error) => GateError::Backend(error),
        }
    }

    pub(crate) async fn live_log(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let read = self.live_log_once(session, sink).await;
        if !matches!(read, Err(StoreError::NotCommitted(_))) {
            return read;
        }
        match self.migrate_session(session).await {
            Ok(Some(_)) => self.live_log_once(session, sink).await,
            Ok(None) | Err(_) => read,
        }
    }

    async fn live_log_once(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let mut live = LiveRows::new(session.key(), self.log_rows()?, sink);
        let mut gates = |_: usize, columns: &[Option<&[u8]>]| live.row(columns);
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_live",
            LIVE,
            vec![SqlParam::Int(signed(session.key()))],
            &mut gates,
        )
        .await?;
        live.finish()
    }

    pub(crate) async fn live_after_log(
        &self,
        session: &Session,
        after: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        if after == 0 {
            return self.live_log(session, sink).await;
        }
        let read = self.live_after_log_once(session, after, sink).await;
        if !matches!(read, Err(StoreError::NotCommitted(_))) {
            return read;
        }
        match self.migrate_session(session).await {
            Ok(Some(_)) => self.live_after_log_once(session, after, sink).await,
            Ok(None) | Err(_) => read,
        }
    }

    async fn live_after_log_once(
        &self,
        session: &Session,
        after: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let rows = self.log_rows()?;
        for floored in [false, true] {
            let mut live = LiveRows::new_after(session.key(), rows, after, &mut *sink);
            if floored {
                live = live.floored();
            }
            let from = live.from();
            let ran = {
                let mut gates = |_: usize, columns: &[Option<&[u8]>]| live.row(columns);
                self.log_query(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_live_after",
                    LIVE_AFTER,
                    vec![
                        SqlParam::Int(signed(session.key())),
                        SqlParam::Int(signed(from)),
                    ],
                    &mut gates,
                )
                .await
            };
            if ran.is_err() && !floored && live.orphaned() {
                continue;
            }
            ran?;
            return live.finish();
        }
        Err(invalid("a delta gate read found no keyframe"))
    }

    pub(crate) async fn gates_after_log(
        &self,
        session: &Session,
        after: u64,
        limit: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let mut after = after;
        for _ in 0..2 {
            match self.gates_after_log_from(session, after, limit, sink).await {
                (Ok(head), None) => return Ok(head),
                (_, Some(root)) => {
                    after = root.saturating_sub(1);
                }
                (Err(error), None) => return Err(error),
            }
        }
        Err(invalid("a retired gate read moved root twice"))
    }

    async fn gates_after_log_from(
        &self,
        session: &Session,
        after: u64,
        limit: u64,
        sink: &mut dyn LiveSink,
    ) -> (Result<Head, StoreError>, Option<u64>) {
        let until = after.saturating_add(limit).min(SEQ_MAX);
        let rows = match self.log_rows() {
            Ok(rows) => rows,
            Err(error) => return (Err(error), None),
        };
        for floored in [false, true] {
            let mut live = LiveRows::new_history(session.key(), rows, after, until, &mut *sink);
            if floored {
                live = live.floored();
            }
            let from = live.from();
            let ran = {
                let mut gates = |_: usize, columns: &[Option<&[u8]>]| live.row(columns);
                self.log_query(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_gates_after",
                    GATES_AFTER,
                    vec![
                        SqlParam::Int(signed(session.key())),
                        SqlParam::Int(signed(from)),
                        SqlParam::Int(signed(until)),
                    ],
                    &mut gates,
                )
                .await
            };
            if ran.is_err() && !floored && live.orphaned() {
                continue;
            }
            if let Err(error) = ran {
                return (Err(error), None);
            }
            let root_retry = live.retired_root();
            match live.finish() {
                Ok(head) => return (Ok(head), None),
                Err(error) => return (Err(error), root_retry),
            }
        }
        (Err(invalid("a delta gate read found no keyframe")), None)
    }

    pub(crate) async fn session_tips_log(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let rows = self.log_rows()?;
        let mut tips = Vec::new();
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            let id_bytes = columns
                .first()
                .copied()
                .flatten()
                .ok_or_else(|| invalid("mws_log_owner session id is null"))?;
            let id = String::from_utf8(id_bytes.to_vec())
                .map_err(|_| invalid("mws_log_owner session id is not utf-8"))?;
            let last = unsigned(rows.int(columns, 1)?);
            tips.push((id, last));
            Ok(())
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_session_tips",
            SESSION_TIPS,
            Vec::new(),
            &mut sink,
        )
        .await?;
        Ok(tips)
    }

    pub(crate) async fn live_range_log(
        &self,
        session: &Session,
        after: u64,
        until: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let read = self.live_range_log_once(session, after, until, sink).await;
        if !matches!(read, Err(StoreError::NotCommitted(_))) {
            return read;
        }
        match self.migrate_session(session).await {
            Ok(Some(_)) => self.live_range_log_once(session, after, until, sink).await,
            Ok(None) | Err(_) => read,
        }
    }

    async fn live_range_log_once(
        &self,
        session: &Session,
        after: u64,
        until: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let until = until.min(SEQ_MAX);
        let rows = self.log_rows()?;
        for floored in [false, true] {
            let mut live = LiveRows::new_range(session.key(), rows, after, until, &mut *sink);
            if floored {
                live = live.floored();
            }
            let from = live.from();
            let ran = {
                let mut gates = |_: usize, columns: &[Option<&[u8]>]| live.row(columns);
                self.log_query(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_live_range",
                    LIVE_RANGE,
                    vec![
                        SqlParam::Int(signed(session.key())),
                        SqlParam::Int(signed(from)),
                        SqlParam::Int(signed(until)),
                    ],
                    &mut gates,
                )
                .await
            };
            if ran.is_err() && !floored && live.orphaned() {
                continue;
            }
            ran?;
            return live.finish();
        }
        Err(invalid("a delta gate read found no keyframe"))
    }

    pub(crate) async fn open_log(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Opened, StoreError> {
        if !self.checked.load(Ordering::Acquire) {
            match self.open_log_once(session, sink).await {
                Ok(opened) => {
                    self.checked.store(true, Ordering::Release);
                    return Ok(opened);
                }
                Err(_) => {
                    self.ensure_log().await?;
                }
            }
        }
        if self.tip_log(session).await?.is_none() {
            let _ = self.migrate_session(session).await;
        }
        self.open_log_once(session, sink).await
    }

    async fn open_log_once(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Opened, StoreError> {
        let rows = self.log_rows()?;
        let mut claimed: Option<Head> = None;
        let mut live = LiveRows::new(session.key(), rows, sink);
        let mut answer = |statement: usize, columns: &[Option<&[u8]>]| {
            if statement == 0 {
                if claimed.is_some() {
                    return Err(invalid("mws_log_claim answered more than one row"));
                }
                claimed = Some(rows.head(columns)?);
                return Ok(());
            }
            if claimed.is_none() {
                return Ok(());
            }
            live.row(columns)
        };
        let key = SqlParam::Int(signed(session.key()));
        let statements = [
            SqlQuery {
                sql: CLAIM,
                params: vec![
                    key,
                    SqlParam::Text(session.id()),
                    SqlParam::Int(i64::from(LOG_VERSION)),
                ],
            },
            SqlQuery {
                sql: LIVE,
                params: vec![key],
            },
        ];
        let streamed = self
            .host
            .stream(
                SqlAccess::Write,
                Settle::Ordered,
                "mws_log_open",
                &statements,
                &mut answer,
            )
            .await;
        let Some(claimed) = claimed else {
            streamed?;
            return Err(StoreError::NotCommitted(format!(
                "session {} shares its key with another session",
                session.id()
            )));
        };
        let stored = streamed.and_then(|()| live.finish());
        Ok(Opened { claimed, stored })
    }

    pub(crate) async fn chunks_log(
        &self,
        session: &Session,
        keys: &[ChunkKey],
        sink: &mut dyn ChunkSink,
    ) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let seqs = keys
            .iter()
            .map(|chunk| chunk.seq.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let ords = keys
            .iter()
            .map(|chunk| chunk.ord.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let rows = self.log_rows()?;
        let mut stored: BTreeMap<u64, Vec<(u32, Hash, Vec<u8>)>> = BTreeMap::new();
        let mut chunks = |_: usize, columns: &[Option<&[u8]>]| {
            let seq = unsigned(rows.int(columns, 0)?);
            let ord = u32::try_from(rows.int(columns, 1)?)
                .map_err(|_| invalid("a chunk ordinal is past u32"))?;
            let hash: Hash = rows
                .bytes(columns, 2)?
                .as_ref()
                .try_into()
                .map_err(|_| invalid(format!("a chunk hash is not {HASH_BYTES} bytes")))?;
            stored
                .entry(seq)
                .or_default()
                .push((ord, hash, rows.bytes(columns, 3)?.into_owned()));
            Ok(())
        };
        let sql = if crate::sim::mutated(crate::sim::Mutation::SqlChunksOrdInt4) {
            CHUNKS_INT4
        } else {
            CHUNKS
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_chunks",
            sql,
            vec![
                SqlParam::Int(signed(session.key())),
                SqlParam::Text(&seqs),
                SqlParam::Text(&ords),
                SqlParam::Bytes(&FRAME_HASH),
            ],
            &mut chunks,
        )
        .await?;
        let mut framed: BTreeMap<u64, GateChunks<'_>> = BTreeMap::new();
        for (seq, rows) in &stored {
            if let Some((_, _, body)) = rows
                .iter()
                .find(|(ord, hash, _)| *ord == 0 && *hash == FRAME_HASH)
            {
                framed.insert(
                    *seq,
                    GateChunks::framed(body).map_err(|error| invalid(error.to_string()))?,
                );
            }
        }
        let mut missing = 0;
        for chunk in keys {
            let found = match framed.get(&chunk.seq) {
                Some(gate) => usize::try_from(chunk.ord)
                    .ok()
                    .and_then(|ord| gate.get(ord)),
                None => stored.get(&chunk.seq).and_then(|rows| {
                    rows.iter()
                        .find(|(ord, _, _)| *ord == chunk.ord)
                        .map(|(_, hash, body)| (*hash, body.as_slice()))
                }),
            };
            let Some((hash, body)) = found else {
                missing += 1;
                continue;
            };
            if hash != chunk.hash {
                return Err(invalid("a chunk row holds another hash"));
            }
            sink.chunk(*chunk, body)?;
        }
        if missing > 0 {
            return Err(StoreError::NotCommitted(format!(
                "{missing} of {} chunk rows are missing",
                keys.len()
            )));
        }
        Ok(())
    }

    pub(crate) async fn template_log(&self, digest: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.log_rows()?;
        let mut body = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid("mws_log_template answered more than one row"));
            }
            body = Some(rows.bytes(columns, 0).map(Cow::into_owned)?);
            Ok(())
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_template",
            TEMPLATE,
            vec![SqlParam::Bytes(digest)],
            &mut sink,
        )
        .await?;
        Ok(body)
    }

    pub(crate) async fn put_template_log(
        &self,
        digest: &Hash,
        body: &[u8],
    ) -> Result<(), StoreError> {
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.log_query(
            SqlAccess::Write,
            Settle::Durable,
            "mws_log_put_template",
            PUT_TEMPLATE,
            vec![SqlParam::Bytes(digest), SqlParam::Bytes(body)],
            &mut sink,
        )
        .await
    }

    pub(crate) async fn put_snapshot_rows_log(
        &self,
        session: &Session,
        write: SnapshotRows<'_>,
    ) -> Result<bool, StoreError> {
        const BATCH_BYTES: usize = 4 * 1024 * 1024;
        let key = snapshot_key(session);
        if !write.fits(&key, 1, self.host.row_bytes_max()) {
            return Ok(false);
        }
        self.retire_store_rows(&key, &write);
        let total_row_bytes: usize = write.rows.iter().map(|(_, body)| body.len()).sum();
        if total_row_bytes <= BATCH_BYTES || write.rows.len() <= 1 {
            let (start, end) = snapshot_chunks_range(session);
            let dropped: Vec<Vec<u8>> = write
                .dropped
                .iter()
                .map(|suffix| [key.as_slice(), suffix].concat())
                .collect();
            let dropped_refs: Vec<&[u8]> = dropped.iter().map(Vec::as_slice).collect();
            let row_keys: Vec<Vec<u8>> = write
                .rows
                .iter()
                .map(|(suffix, _)| [key.as_slice(), suffix].concat())
                .collect();
            let keys: Vec<&[u8]> = std::iter::once(key.as_slice())
                .chain(row_keys.iter().map(Vec::as_slice))
                .collect();
            let owned_bodies: Vec<_> = write.rows.iter().map(|(_, body)| body.read()).collect();
            let bodies: Vec<&[u8]> = std::iter::once(write.head)
                .chain(owned_bodies.iter().map(|body| body.as_ref()))
                .collect();
            let mut queries = Vec::with_capacity(3);
            if write.cleared {
                queries.push(SqlQuery {
                    sql: "DELETE FROM mws_log_template WHERE digest >= $1::bytea AND digest < $2::bytea",
                    params: vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
                });
            }
            if !dropped_refs.is_empty() {
                queries.push(SqlQuery {
                    sql: "DELETE FROM mws_log_template WHERE digest = ANY($1::bytea[])",
                    params: vec![SqlParam::BytesArray(&dropped_refs)],
                });
            }
            queries.push(SqlQuery {
                sql: "INSERT INTO mws_log_template (digest, body) SELECT * FROM UNNEST($1::bytea[], $2::bytea[]) ON CONFLICT (digest) DO UPDATE SET body = EXCLUDED.body",
                params: vec![SqlParam::BytesArray(&keys), SqlParam::BytesArray(&bodies)],
            });
            let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
            self.host
                .stream(
                    SqlAccess::Write,
                    Settle::Ordered,
                    "mws_put_snapshot",
                    &queries,
                    &mut sink,
                )
                .await?;
            self.vacuum_retired_log().await;
            return Ok(true);
        }
        let mut start_idx = 0;
        let mut generation: Option<[u8; 4]> = None;
        while start_idx < write.rows.len() {
            let mut batch_bytes = 0usize;
            let mut end_idx = start_idx;
            while end_idx < write.rows.len()
                && (end_idx == start_idx
                    || batch_bytes + write.rows[end_idx].1.len() <= BATCH_BYTES)
            {
                if generation.is_none()
                    && write.rows[end_idx].0.len() >= 6
                    && write.rows[end_idx].0[0] == 0
                {
                    generation = write.rows[end_idx].0[2..6].try_into().ok();
                }
                batch_bytes += write.rows[end_idx].1.len();
                end_idx += 1;
            }
            let row_keys: Vec<Vec<u8>> = write.rows[start_idx..end_idx]
                .iter()
                .map(|(suffix, _)| [key.as_slice(), suffix].concat())
                .collect();
            let keys: Vec<&[u8]> = row_keys.iter().map(Vec::as_slice).collect();
            let owned_bodies: Vec<_> = write.rows[start_idx..end_idx]
                .iter()
                .map(|(_, body)| body.read())
                .collect();
            let bodies: Vec<&[u8]> = owned_bodies.iter().map(|body| body.as_ref()).collect();
            let queries = [SqlQuery {
                sql: "INSERT INTO mws_log_template (digest, body) SELECT * FROM UNNEST($1::bytea[], $2::bytea[]) ON CONFLICT (digest) DO UPDATE SET body = EXCLUDED.body",
                params: vec![SqlParam::BytesArray(&keys), SqlParam::BytesArray(&bodies)],
            }];
            let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
            self.host
                .stream(
                    SqlAccess::Write,
                    Settle::Ordered,
                    "mws_put_snapshot",
                    &queries,
                    &mut sink,
                )
                .await?;
            start_idx = end_idx;
        }
        let (range_start, range_end) = snapshot_chunks_range(session);
        let dropped: Vec<Vec<u8>> = write
            .dropped
            .iter()
            .map(|suffix| [key.as_slice(), suffix].concat())
            .collect();
        let dropped_refs: Vec<&[u8]> = dropped.iter().map(Vec::as_slice).collect();
        let mut final_queries = Vec::with_capacity(3);
        if write.cleared {
            if let Some(gen_bytes) = generation.as_ref() {
                final_queries.push(SqlQuery {
                    sql: "DELETE FROM mws_log_template WHERE digest >= $1::bytea AND digest < $2::bytea AND substring(digest from $3::int for 4) <> $4::bytea",
                    params: vec![
                        SqlParam::Bytes(&range_start),
                        SqlParam::Bytes(&range_end),
                        SqlParam::Int((key.len() + 3) as i64),
                        SqlParam::Bytes(gen_bytes),
                    ],
                });
            } else {
                final_queries.push(SqlQuery {
                    sql: "DELETE FROM mws_log_template WHERE digest >= $1::bytea AND digest < $2::bytea",
                    params: vec![SqlParam::Bytes(&range_start), SqlParam::Bytes(&range_end)],
                });
            }
        }
        if !dropped_refs.is_empty() {
            final_queries.push(SqlQuery {
                sql: "DELETE FROM mws_log_template WHERE digest = ANY($1::bytea[])",
                params: vec![SqlParam::BytesArray(&dropped_refs)],
            });
        }
        let head_keys = [key.as_slice()];
        let head_bodies = [write.head];
        final_queries.push(SqlQuery {
            sql: "INSERT INTO mws_log_template (digest, body) SELECT * FROM UNNEST($1::bytea[], $2::bytea[]) ON CONFLICT (digest) DO UPDATE SET body = EXCLUDED.body",
            params: vec![
                SqlParam::BytesArray(&head_keys),
                SqlParam::BytesArray(&head_bodies),
            ],
        });
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.host
            .stream(
                SqlAccess::Write,
                Settle::Ordered,
                "mws_put_snapshot",
                &final_queries,
                &mut sink,
            )
        .await?;
        self.vacuum_retired_log().await;
        Ok(true)
    }

    async fn vacuum_retired_log(&self) {
        if !self
            .retired_log
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let queries = [SqlQuery {
            sql: VACUUM_LOG,
            params: Vec::new(),
        }];
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        let _ = self
            .host
            .stream(
                SqlAccess::Autocommit,
                Settle::Ordered,
                "mws_log_vacuum",
                &queries,
                &mut sink,
            )
            .await;
    }

    pub(crate) async fn snapshot_rows_log(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
    ) -> Result<(), StoreError> {
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let rows = self.log_rows()?;
        let mut from = start.clone();
        if let Some(source) = self.row_source() {
            sink.rows(&source, &start);
            let mut found_head = false;
            {
                let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                    found_head = true;
                    sink.row(&[], &rows.bytes(columns, 0)?)
                };
                self.log_query(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_snapshot_head",
                    TEMPLATE,
                    vec![SqlParam::Bytes(&start)],
                    &mut each,
                )
                .await?;
            }
            if !found_head {
                return Ok(());
            }
            if let Some(missing) = sink.lazy_rows(&source, &start) {
                if !missing.is_empty() {
                    let slices: Vec<&[u8]> = missing.iter().map(Vec::as_slice).collect();
                    let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                        let digest = rows.bytes(columns, 0)?;
                        let suffix = digest.get(prefix..).ok_or_else(|| {
                            invalid("a snapshot row's key is shorter than its session's")
                        })?;
                        sink.row(suffix, &rows.bytes(columns, 1)?)
                    };
                    self.log_query(
                        SqlAccess::Read,
                        Settle::Durable,
                        "mws_log_snapshot_missing",
                        SNAPSHOT_ROWS_BY_KEYS,
                        vec![SqlParam::BytesArray(&slices)],
                        &mut each,
                    )
                    .await?;
                }
                return Ok(());
            }
            from.push(0);
        }
        let mut each = |_: usize, columns: &[Option<&[u8]>]| {
            let digest = rows.bytes(columns, 0)?;
            let suffix = digest
                .get(prefix..)
                .ok_or_else(|| invalid("a snapshot row's key is shorter than its session's"))?;
            sink.row(suffix, &rows.bytes(columns, 1)?)
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_snapshot_rows",
            SNAPSHOT_ROWS,
            vec![SqlParam::Bytes(&from), SqlParam::Bytes(&end)],
            &mut each,
        )
        .await
    }

    pub(crate) async fn snapshot_rows_and_tip_log(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
    ) -> Result<Option<Tip>, StoreError> {
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let key = signed(session.key());
        let rows = self.log_rows()?;
        let known = u64::from(LOG_VERSION);
        let source = self.row_source();
        if let Some(ref source) = source {
            sink.rows(source, &start);
        }
        let mut from = start.clone();
        if let Some(ref source) = source {
            let mut found_head = false;
            let mut read: Option<Tip> = None;
            let mut done_head = false;
            if !self.checked.load(Ordering::Acquire) {
                let statements = [
                    SqlQuery {
                        sql: READ_FORMAT_LOG,
                        params: vec![SqlParam::Text(LOG_FAMILY)],
                    },
                    SqlQuery {
                        sql: TEMPLATE,
                        params: vec![SqlParam::Bytes(&start)],
                    },
                    SqlQuery {
                        sql: TIP,
                        params: vec![SqlParam::Int(key)],
                    },
                ];
                let mut format_ok = false;
                let mut each = |statement: usize, columns: &[Option<&[u8]>]| match statement {
                    0 => {
                        let stored = unsigned(rows.int(columns, 0)?);
                        if stored > known {
                            return Err(StoreError::UnsupportedFormat {
                                component: LOG_FAMILY,
                                stored,
                                known: u32::from(LOG_VERSION),
                            });
                        }
                        if stored == known {
                            format_ok = true;
                        }
                        Ok(())
                    }
                    1 => {
                        if !format_ok {
                            return Ok(());
                        }
                        found_head = true;
                        sink.row(&[], &rows.bytes(columns, 0)?)
                    }
                    2 => {
                        if !format_ok {
                            return Ok(());
                        }
                        if read.is_some() {
                            return Err(invalid("mws_log_tip answered more than one row"));
                        }
                        read = Some(Self::parse_tip_log(rows, columns)?);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                match self
                    .host
                    .stream(
                        SqlAccess::Read,
                        Settle::Durable,
                        "mws_log_snapshot_head_tip",
                        &statements,
                        &mut each,
                    )
                    .await
                {
                    Ok(()) if format_ok => {
                        self.checked.store(true, Ordering::Release);
                        done_head = true;
                    }
                    Err(error @ StoreError::UnsupportedFormat { .. }) => return Err(error),
                    Ok(()) | Err(_) => {
                        self.ensure_log().await?;
                    }
                }
            }
            if !done_head {
                let statements = [
                    SqlQuery {
                        sql: TEMPLATE,
                        params: vec![SqlParam::Bytes(&start)],
                    },
                    SqlQuery {
                        sql: TIP,
                        params: vec![SqlParam::Int(key)],
                    },
                ];
                let mut each = |statement: usize, columns: &[Option<&[u8]>]| match statement {
                    0 => {
                        found_head = true;
                        sink.row(&[], &rows.bytes(columns, 0)?)
                    }
                    1 => {
                        if read.is_some() {
                            return Err(invalid("mws_log_tip answered more than one row"));
                        }
                        read = Some(Self::parse_tip_log(rows, columns)?);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                self.host
                    .stream(
                        SqlAccess::Read,
                        Settle::Durable,
                        "mws_log_snapshot_head_tip",
                        &statements,
                        &mut each,
                    )
                    .await?;
            }
            if !found_head {
                return Ok(read);
            }
            if let Some(missing) = sink.lazy_rows(source, &start) {
                if !missing.is_empty() {
                    let slices: Vec<&[u8]> = missing.iter().map(Vec::as_slice).collect();
                    let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                        let digest = rows.bytes(columns, 0)?;
                        let suffix = digest.get(prefix..).ok_or_else(|| {
                            invalid("a snapshot row's key is shorter than its session's")
                        })?;
                        sink.row(suffix, &rows.bytes(columns, 1)?)
                    };
                    self.log_query(
                        SqlAccess::Read,
                        Settle::Durable,
                        "mws_log_snapshot_missing",
                        SNAPSHOT_ROWS_BY_KEYS,
                        vec![SqlParam::BytesArray(&slices)],
                        &mut each,
                    )
                    .await?;
                }
                return Ok(read);
            }
            from.push(0);
            let mut each = |_: usize, columns: &[Option<&[u8]>]| {
                let digest = rows.bytes(columns, 0)?;
                let suffix = digest
                    .get(prefix..)
                    .ok_or_else(|| invalid("a snapshot row's key is shorter than its session's"))?;
                sink.row(suffix, &rows.bytes(columns, 1)?)
            };
            self.log_query(
                SqlAccess::Read,
                Settle::Durable,
                "mws_log_snapshot_rows",
                SNAPSHOT_ROWS,
                vec![SqlParam::Bytes(&from), SqlParam::Bytes(&end)],
                &mut each,
            )
            .await?;
            return Ok(read);
        }
        if !self.checked.load(Ordering::Acquire) {
            let statements = [
                SqlQuery {
                    sql: READ_FORMAT_LOG,
                    params: vec![SqlParam::Text(LOG_FAMILY)],
                },
                SqlQuery {
                    sql: SNAPSHOT_ROWS,
                    params: vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
                },
                SqlQuery {
                    sql: TIP,
                    params: vec![SqlParam::Int(key)],
                },
            ];
            let mut format_ok = false;
            let mut read: Option<Tip> = None;
            let mut each = |statement: usize, columns: &[Option<&[u8]>]| match statement {
                0 => {
                    let stored = unsigned(rows.int(columns, 0)?);
                    if stored > known {
                        return Err(StoreError::UnsupportedFormat {
                            component: LOG_FAMILY,
                            stored,
                            known: u32::from(LOG_VERSION),
                        });
                    }
                    if stored == known {
                        format_ok = true;
                    }
                    Ok(())
                }
                1 => {
                    if !format_ok {
                        return Ok(());
                    }
                    let digest = rows.bytes(columns, 0)?;
                    let suffix = digest.get(prefix..).ok_or_else(|| {
                        invalid("a snapshot row's key is shorter than its session's")
                    })?;
                    sink.row(suffix, &rows.bytes(columns, 1)?)
                }
                2 => {
                    if !format_ok {
                        return Ok(());
                    }
                    if read.is_some() {
                        return Err(invalid("mws_log_tip answered more than one row"));
                    }
                    read = Some(Self::parse_tip_log(rows, columns)?);
                    Ok(())
                }
                _ => Ok(()),
            };
            match self
                .host
                .stream(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_log_snapshot_tip",
                    &statements,
                    &mut each,
                )
                .await
            {
                Ok(()) if format_ok => {
                    self.checked.store(true, Ordering::Release);
                    return Ok(read);
                }
                Err(error @ StoreError::UnsupportedFormat { .. }) => return Err(error),
                Ok(()) | Err(_) => {
                    self.ensure_log().await?;
                }
            }
        }
        let statements = [
            SqlQuery {
                sql: SNAPSHOT_ROWS,
                params: vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
            },
            SqlQuery {
                sql: TIP,
                params: vec![SqlParam::Int(key)],
            },
        ];
        let mut read: Option<Tip> = None;
        let mut each = |statement: usize, columns: &[Option<&[u8]>]| match statement {
            0 => {
                let digest = rows.bytes(columns, 0)?;
                let suffix = digest
                    .get(prefix..)
                    .ok_or_else(|| invalid("a snapshot row's key is shorter than its session's"))?;
                sink.row(suffix, &rows.bytes(columns, 1)?)
            }
            1 => {
                if read.is_some() {
                    return Err(invalid("mws_log_tip answered more than one row"));
                }
                read = Some(Self::parse_tip_log(rows, columns)?);
                Ok(())
            }
            _ => Ok(()),
        };
        self.host
            .stream(
                SqlAccess::Read,
                Settle::Durable,
                "mws_log_snapshot_tip",
                &statements,
                &mut each,
            )
            .await?;
        Ok(read)
    }

    pub(crate) async fn put_snapshot_log(
        &self,
        session: &Session,
        body: &[u8],
    ) -> Result<(), StoreError> {
        let key = snapshot_key(session);
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.log_query(
            SqlAccess::Write,
            Settle::Ordered,
            "mws_log_put_snapshot",
            PUT_SNAPSHOT,
            vec![SqlParam::Bytes(&key), SqlParam::Bytes(body)],
            &mut sink,
        )
        .await
    }

    pub(crate) async fn snapshot_log(
        &self,
        session: &Session,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let key = snapshot_key(session);
        let rows = self.log_rows()?;
        let mut body = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid("mws_log_template answered more than one row"));
            }
            body = Some(rows.bytes(columns, 0).map(Cow::into_owned)?);
            Ok(())
        };
        self.log_query(
            SqlAccess::Read,
            Settle::Durable,
            "mws_log_template",
            TEMPLATE,
            vec![SqlParam::Bytes(&key)],
            &mut sink,
        )
        .await?;
        Ok(body)
    }

    pub async fn has_partitioned(&self) -> Result<bool, StoreError> {
        self.log_rows()?;
        match self.has_partitioned.load(Ordering::Acquire) {
            1 => return Ok(false),
            2 => return Ok(true),
            _ => {}
        }
        let mut found = false;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            if let Some(col) = columns.first().copied().flatten() {
                found = col == b"t" || col == b"\x01" || col == [1];
            }
            Ok(())
        };
        self.host
            .stream(
                SqlAccess::Read,
                Settle::Durable,
                "mws_has_partitioned",
                &[SqlQuery {
                    sql: HAS_PARTITIONED,
                    params: Vec::new(),
                }],
                &mut sink,
            )
            .await?;
        self.has_partitioned
            .store(if found { 2 } else { 1 }, Ordering::Release);
        Ok(found)
    }

    pub async fn migrate_session(
        &self,
        session: &Session,
    ) -> Result<Option<MigratedSession>, StoreError> {
        self.ensure_log().await?;
        if !self.has_partitioned().await? {
                return Ok(None);
        }
        let rows = self.log_rows()?;
        let mut head: Option<(u64, u64, u64, String)> = None;
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            let epoch = unsigned(rows.int(columns, 0)?);
            let last = unsigned(rows.int(columns, 1)?);
            let root = unsigned(rows.int(columns, 2)?);
            let id = std::str::from_utf8(crate::sql::present(columns, 3)?)
                .map_err(|_| invalid("a session id is not UTF-8"))?
                .to_owned();
            head = Some((epoch, last, root, id));
            Ok(())
        };
        self.host
            .stream(
                SqlAccess::Read,
                Settle::Durable,
                "mws_partitioned_head",
                &[SqlQuery {
                    sql: PARTITIONED_HEAD,
                    params: vec![SqlParam::Int(signed(session.key()))],
                }],
                &mut sink,
            )
            .await?;
        let Some((_epoch, _last, root, _id)) = head else {
            return Ok(None);
        };
        let key = SqlParam::Int(signed(session.key()));
        let root_param = SqlParam::Int(signed(root));
        let mut gates = 0_u64;
        let mut chunks = 0_u64;
        let mut owner_inserted = false;
        let mut step = 0;
        let mut answer = |statement: usize, columns: &[Option<&[u8]>]| {
            match statement {
                0 => {
                    owner_inserted = true;
                }
                1 => {
                    gates = unsigned(rows.int(columns, 0)?);
                }
                2 => {}
                3 => {
                    chunks = unsigned(rows.int(columns, 0)?);
                }
                4 => {}
                _ => {}
            }
            step = statement;
            Ok(())
        };
        let statements = [
            SqlQuery {
                sql: MIGRATE_OWNER,
                params: vec![key],
            },
            SqlQuery {
                sql: MIGRATE_GATES,
                params: vec![key],
            },
            SqlQuery {
                sql: MIGRATE_BASE,
                params: vec![key, root_param],
            },
            SqlQuery {
                sql: MIGRATE_CHUNKS,
                params: vec![key],
            },
            SqlQuery {
                sql: MIGRATE_TEMPLATES,
                params: Vec::new(),
            },
        ];
        self.host
            .stream(
                SqlAccess::Write,
                Settle::Durable,
                "mws_migrate_session",
                &statements,
                &mut answer,
            )
            .await?;
        if !owner_inserted && gates == 0 {
            return Ok(None);
        }
        let mut part_gates = 0_u64;
        let mut part_chunks = 0_u64;
        let mut part_tail: Option<Vec<u8>> = None;
        let mut log_gates = 0_u64;
        let mut log_chunks = 0_u64;
        let mut log_tail: Option<Vec<u8>> = None;
        let verify_root = SqlParam::Int(signed(if root > 0 { root } else { 1 }));
        let mut verify = |statement: usize, columns: &[Option<&[u8]>]| {
            let g = unsigned(rows.int(columns, 0)?);
            let c = unsigned(rows.int(columns, 1)?);
            let tail = if columns.get(2).copied().flatten().is_some() {
                rows.bytes(columns, 2).map(|b| b.into_owned()).ok()
            } else {
                None
            };
            match statement {
                0 => {
                    part_gates = g;
                    part_chunks = c;
                    part_tail = tail;
                }
                1 => {
                    log_gates = g;
                    log_chunks = c;
                    log_tail = tail;
                }
                _ => {}
            }
            Ok(())
        };
        self.host
            .stream(
                SqlAccess::Read,
                Settle::Durable,
                "mws_migrate_verify",
                &[
                    SqlQuery {
                        sql: VERIFY_PARTITION,
                        params: vec![key, verify_root],
                    },
                    SqlQuery {
                        sql: VERIFY_LOG,
                        params: vec![key, verify_root],
                    },
                ],
                &mut verify,
            )
            .await?;
        let verified =
            part_gates == log_gates && part_chunks == log_chunks && part_tail == log_tail;
        if part_gates != log_gates {
            return Err(invalid(format!(
                "migration verification failed: partition has {part_gates} gates but log has {log_gates}"
            )));
        }
        if part_chunks != log_chunks {
            return Err(invalid(format!(
                "migration verification failed: partition has {part_chunks} chunks but log has {log_chunks}"
            )));
        }
        if part_tail != log_tail {
            return Err(invalid(
                "migration verification failed: the last gate's tail differs between partition and log",
            ));
        }
        Ok(Some(MigratedSession {
            gates,
            chunks,
            verified,
        }))
    }

    pub async fn migrate_all(&self) -> Result<Vec<(u64, MigratedSession)>, StoreError> {
        self.ensure_log().await?;
        if !self.has_partitioned().await? {
            return Ok(Vec::new());
        }
        let rows = self.log_rows()?;
        let mut sessions: Vec<(u64, String)> = Vec::new();
        let mut sink = |_: usize, columns: &[Option<&[u8]>]| {
            let key = unsigned(rows.int(columns, 0)?);
            let id = std::str::from_utf8(crate::sql::present(columns, 2)?)
                .map_err(|_| invalid("a session id is not UTF-8"))?
                .to_owned();
            sessions.push((key, id));
            Ok(())
        };
        self.host
            .stream(
                SqlAccess::Read,
                Settle::Durable,
                "mws_partitioned_sessions",
                &[SqlQuery {
                    sql: PARTITIONED_SESSIONS,
                    params: Vec::new(),
                }],
                &mut sink,
            )
            .await?;
        let mut results = Vec::new();
        for (key, id) in &sessions {
            let session = Session::new(id.clone());
            if let Some(migrated) = self.migrate_session(&session).await? {
                results.push((*key, migrated));
            }
        }
        Ok(results)
    }
}

struct LiveRows<'s> {
    rows: Rows,
    sink: &'s mut dyn LiveSink,
    undelta: Undelta,
    skip: u64,
    replay: bool,
    after: u64,
    until: u64,
    start: u64,
    include_history: bool,
    read: Option<(Head, u64)>,
    last_compaction: u64,
}

impl<'s> LiveRows<'s> {
    fn new(key: u64, rows: Rows, sink: &'s mut dyn LiveSink) -> Self {
        Self::new_after(key, rows, 0, sink)
    }

    fn new_after(key: u64, rows: Rows, after: u64, sink: &'s mut dyn LiveSink) -> Self {
        Self::new_range(key, rows, after, u64::MAX, sink)
    }

    const fn from(&self) -> u64 {
        self.after
    }

    const fn floored(mut self) -> Self {
        self.after = keyframe_floor(self.skip.saturating_add(1)).saturating_sub(1);
        self.replay = true;
        self
    }

    const fn orphaned(&self) -> bool {
        self.undelta.orphaned() && self.after == self.skip
    }

    fn new_range(key: u64, rows: Rows, after: u64, until: u64, sink: &'s mut dyn LiveSink) -> Self {
        Self {
            rows,
            sink,
            undelta: Undelta::new(key),
            skip: after,
            replay: false,
            after,
            until,
            start: 0,
            include_history: false,
            read: None,
            last_compaction: 0,
        }
    }

    fn new_history(
        key: u64,
        rows: Rows,
        after: u64,
        until: u64,
        sink: &'s mut dyn LiveSink,
    ) -> Self {
        Self {
            rows,
            sink,
            undelta: Undelta::new(key),
            skip: after,
            replay: false,
            after,
            until,
            start: 0,
            include_history: true,
            read: None,
            last_compaction: 0,
        }
    }

    fn row(&mut self, columns: &[Option<&[u8]>]) -> Result<(), StoreError> {
        let part = match columns.get(6).copied().flatten() {
            Some(_) => self.rows.int(columns, 6)?,
            None if columns.first().copied().flatten().is_some() => PART_HEAD,
            None => PART_GATE,
        };
        if part == PART_HEAD {
            if self.read.is_some() {
                return Err(invalid("the live read answered two heads"));
            }
            let head = self.rows.head(columns)?;
            if !self.replay {
                self.sink.head(head)?;
            }
            let start = if self.include_history {
                self.after.saturating_add(1)
            } else {
                head.first().max(self.after.saturating_add(1))
            };
            self.start = start;
            self.read = Some((head, start));
            return Ok(());
        }
        if self.read.is_none() {
            return Err(invalid("the live read answered a row before its head"));
        }
        match part {
            PART_GATE => {}
            PART_TEMPLATE => {
                if self.replay {
                    return Ok(());
                }
                let digest = self.hash(columns)?;
                return self.sink.template(digest, &self.rows.bytes(columns, 4)?);
            }
            PART_CHUNK => {
                let key = ChunkKey {
                    seq: unsigned(self.rows.int(columns, 3)?),
                    ord: u32::try_from(self.rows.int(columns, 7)?)
                        .map_err(|_| invalid("a chunk ordinal is past u32"))?,
                    hash: self.hash(columns)?,
                };
                if key.seq <= self.skip || self.replay {
                    return Ok(());
                }
                let body = self.rows.bytes(columns, 4)?;
                if key.hash != FRAME_HASH {
                    return self.sink.chunk(key, &body);
                }
                let gate = GateChunks::framed(&body).map_err(|error| invalid(error.to_string()))?;
                for ord in 0..gate.len() {
                    if let Some((hash, plain)) = gate.get(ord) {
                        let ord = u32::try_from(ord)
                            .map_err(|_| invalid("a chunk ordinal is past u32"))?;
                        self.sink.chunk(
                            ChunkKey {
                                seq: key.seq,
                                ord,
                                hash,
                            },
                            plain,
                        )?;
                    }
                }
                return Ok(());
            }
            other => return Err(invalid(format!("the live read answered part {other}"))),
        }
        let seq = unsigned(self.rows.int(columns, 3)?);
        let Some((head, expected)) = self.read.as_mut() else {
            return Err(invalid("the live read answered a gate before its head"));
        };
        if self.include_history && seq != *expected && *expected < head.root && seq == head.root {
            *expected = seq;
        }
        if seq != *expected {
            return Err(invalid(format!(
                "the live gates skip from {expected} to {seq}"
            )));
        }
        let body = self.rows.bytes(columns, 4)?;
        if !is_delta(&body)
            && body
                .get(1)
                .is_some_and(|&b| Kind::from_byte(b & 0b11) == Some(Kind::Compaction))
        {
            self.last_compaction = seq;
        }
        let undone = self.undelta.gate(seq, &body)?;
        if seq > self.skip {
            match undone {
                Undone::Record(record) => self.sink.gate(seq, record)?,
                Undone::Plain(gate) => self.sink.gate_plain(seq, gate)?,
            }
        }
        *expected += 1;
        Ok(())
    }

    fn hash(&self, columns: &[Option<&[u8]>]) -> Result<Hash, StoreError> {
        self.rows
            .bytes(columns, 5)?
            .as_ref()
            .try_into()
            .map_err(|_| invalid(format!("a live hash is not {HASH_BYTES} bytes")))
    }

    fn retired_root(&self) -> Option<u64> {
        let (head, expected) = self.read?;
        let end = head.last.min(self.until);
        if self.include_history
            && head.last > 0
            && expected <= end
            && end < head.root
            && self.after < head.root
        {
            Some(head.root)
        } else {
            None
        }
    }

    fn finish(self) -> Result<Head, StoreError> {
        let Some((head, expected)) = self.read else {
            return Err(StoreError::NotCommitted(
                "the session was never claimed".to_owned(),
            ));
        };
        let end = head.last.min(self.until);
        if end >= self.start && expected != end + 1 && head.last > 0 {
            return Err(invalid(format!(
                "the live gates end at {} below {end}",
                expected - 1
            )));
        }
        Ok(head.deferring(self.last_compaction))
    }
}
