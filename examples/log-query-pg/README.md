# log-query-pg

This example runs read-only SQL and full-text search over partitioned Nanocode turn logs on Postgres 18.
It exercises multitenant Row Level Security, assistant scope exclusion, bounded execution, and concurrent ingestion.

## Quick start

```sh
examples/log-query-pg/run.sh demo
examples/log-query-pg/run.sh bench --turns 1000000 --readers 8
```

The script starts a disposable `postgres:18` container on port 5547 with `log_lock_waits=on`.
It builds `log-query-pg` in release mode, migrates the schema, applies RLS, and runs the requested subcommand.

## Demo mode

Demo mode appends turns across two tenants and an excluded assistant scope through `PartedLog`.
`LogProjector` folds each partition into `nanocode_log_scopes`, `nanocode_log_sessions`, `nanocode_log_turns`, and `nanocode_log_events`.
`LogQueryTools` runs queries through `PgReadOnlySql` under a `NOLOGIN NOBYPASSRLS` role (`nanocode_log_reader`).

The demo checks four properties:

1. Tenant isolation hides rows from other tenants under arbitrary `SELECT` queries.
2. Scope classification hides `assistant` threads and supports O(1) dynamic exclusion updates.
3. Write attempts fail in both the SQL precheck and Postgres `BEGIN TRANSACTION READ ONLY`.
4. Unbounded `SELECT *` queries stop at `max_rows` through Postgres extended-query `Execute(max_rows + 1)`.

## Scale benchmark

Benchmark mode loads 1,000,000 turns (2,000,000 events across 10,000 scopes) using batched `jsonb_to_recordset` writes.
It then runs live `PartedLog` appends, `LogProjector` catch-up, and concurrent multitenant RLS readers together.
It reports ingestion throughput, p50/p95/p99 query latencies, and `pg_locks` wait counts.
