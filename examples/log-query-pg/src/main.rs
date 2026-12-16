use nanocode_durability_core::{Sql, SqlDialect};
use nanocode_gatelog::{
    AtRisk, Block, Codec, GateStore, InputClass, LiveContext, NotifyingGates, Outcome, Session,
    SqlGates, Status, ValueKind, Writer,
};
use nanocode_log_query::{
    EventRow, LogIndexWriter, PrefixClassifier, ProjectedBatch, QueryBounds, QueryContext,
    ReadOnlySql, ReadPolicy, ScopeMeta, ScopeRow, SessionDelta, TenantContext, TenantPolicy,
    TurnDelta,
};
use nanocode_log_query_runtime::{GateLogProjector, LogQueryTools};
use nanocode_store_sql::{PgOptions, PgPool, PgReadOnlySql, PgSql};
use nanocode_sync::join_in_order;
use nanocode_tool_host::{ToolContext, ToolInput, contract::ToolOutputBody};
use serde_json::{Value, json, value::RawValue};
use std::{io::Write as _, sync::Arc, time::Instant};

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type PgGateStore = NotifyingGates<SqlGates<dyn Sql>>;
const READER_ROLE: &str = "nanocode_log_reader";

fn main() {
    let runtime = nanocode_executor::Builder::new_multi_thread()
        .enable_all()
        .build();
    let outcome = match runtime {
        Ok(rt) => rt.block_on(run()),
        Err(error) => Err(error.into()),
    };
    if let Err(error) = outcome {
        let _ = writeln!(std::io::stderr(), "error: {error}");
        std::process::exit(1);
    }
}

async fn run() -> AppResult<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(url) = args.first() else {
        let mut out = std::io::stdout();
        writeln!(
            out,
            "usage: log-query-pg <postgres-url> [demo | bench --turns N --readers R]"
        )?;
        return Ok(());
    };
    let mode = args.get(1).map(String::as_str).unwrap_or("demo");
    let options = PgOptions::parse(url)?;
    let write_pool = PgPool::new(options.clone(), 16);
    let read_pool = PgPool::new(options, 32);
    let sql: Arc<dyn Sql> = Arc::new(PgSql::reading(write_pool.clone(), read_pool.clone()));
    let readonly = Arc::new(PgReadOnlySql::new(read_pool));
    let raw_gates = SqlGates::log(Arc::clone(&sql)).await?;
    let gates = Arc::new(NotifyingGates::new(raw_gates));

    LogIndexWriter::migrate(sql.as_ref()).await?;
    PgReadOnlySql::apply_rls(&write_pool, READER_ROLE).await?;

    match mode {
        "demo" => run_demo(&write_pool, sql, readonly, gates).await,
        "bench" => {
            let cfg = BenchConfig {
                total_turns: parse_flag(&args, "--turns").unwrap_or(1_000_000),
                readers: parse_flag(&args, "--readers").unwrap_or(8),
                partitions: parse_flag(&args, "--partitions").unwrap_or(32),
                ingest_workers: parse_flag(&args, "--ingest-workers").unwrap_or(4),
            };
            run_bench(&write_pool, sql, readonly, gates, cfg).await
        }
        other => Err(format!("unknown mode {other}; use demo or bench").into()),
    }
}

fn parse_flag(args: &[String], flag: &str) -> Option<usize> {
    args.windows(2)
        .find(|pair| pair.first().map(String::as_str) == Some(flag))
        .and_then(|pair| pair.get(1))
        .and_then(|value| value.parse::<usize>().ok())
}

async fn run_demo(
    write_pool: &PgPool,
    sql: Arc<dyn Sql>,
    readonly: Arc<PgReadOnlySql>,
    gates: Arc<PgGateStore>,
) -> AppResult<()> {
    let mut out = std::io::stdout();
    LogIndexWriter::ensure_event_partitions(
        sql.as_ref(),
        1_764_700_000_000,
        1_765_000_000_000,
        100_000_000,
    )
    .await?;
    let classifier = Arc::new(
        PrefixClassifier::new(ScopeMeta::included("acme", "thread"))
            .rule("tenant/globex/", ScopeMeta::included("globex", "thread"))
            .rule("assistant/acme/", ScopeMeta::excluded("acme", "assistant")),
    );

    let samples = [
        (
            "tenant/acme/deploy-101",
            "t1",
            1_764_700_000_000_u64,
            "Investigate latency spike on payments router",
            "Found lock contention on settlement batch table; switched to bulk unnest.",
            "sql_explain",
        ),
        (
            "tenant/acme/deploy-102",
            "t2",
            1_764_700_010_000_u64,
            "Verify zero-downtime migration for shard 4",
            "Migration completed in 180ms with zero blocked transactions.",
            "pg_locks",
        ),
        (
            "tenant/globex/secret-deal",
            "t3",
            1_764_700_020_000_u64,
            "Globex confidential pricing terms",
            "Should never be visible to acme.",
            "crm_read",
        ),
        (
            "assistant/acme/chief-of-staff",
            "t4",
            1_764_700_030_000_u64,
            "Private chief of staff inbox triage",
            "Assistant thread excluded from agent SQL memory.",
            "gmail_read",
        ),
    ];

    for (idx, (scope, turn, at, prompt, answer, tool)) in samples.iter().enumerate() {
        let seq = u64::try_from(idx + 1).unwrap_or(1);
        append_gate_turn(gates.as_ref(), scope, seq, *at, turn, prompt, answer, tool).await?;
    }

    let projector = GateLogProjector::sql(Arc::clone(&gates), Arc::clone(&sql))
        .with_classifier(classifier)
        .with_dirty(gates.clone())
        .with_batch_size(256);
    let stats = projector.drain_dirty().await?;
    writeln!(
        out,
        "projected {} entries across {} scopes ({} events)",
        stats.entries, stats.scopes, stats.events
    )?;

    let acme_policy: Arc<dyn ReadPolicy> = Arc::new(TenantPolicy::new(|_ctx| {
        Ok(TenantContext {
            role: Some(READER_ROLE.to_owned()),
            tenant: Some("acme".to_owned()),
            exclude_kinds: vec!["assistant".to_owned()],
            ..TenantContext::default()
        })
    }));
    let bounds = QueryBounds {
        max_rows: 1,
        ..QueryBounds::default()
    };
    let tools = LogQueryTools::new(readonly.clone(), Arc::clone(&acme_policy))
        .with_bounds(QueryBounds::default())
        .into_tools();
    let ctx = ToolContext::new("demo", "tenant/acme/current", "c1", &[], 8192);

    let call = |name: &str, args: Value| {
        let tool = tools
            .iter()
            .find(|tool| tool.definition().name() == name)
            .cloned();
        let missing = format!("missing tool {name}");
        async move {
            let Some(tool) = tool else {
                return Err::<Value, Box<dyn std::error::Error + Send + Sync>>(missing.into());
            };
            let raw_args = RawValue::from_string(args.to_string())?;
            let output = tool.execute(ToolInput::Function(raw_args), ctx).await?;
            let text = match output.output {
                ToolOutputBody::Text(text) => text,
                ToolOutputBody::Content(_) => String::new(),
            };
            Ok(json!({ "success": output.success, "text": text }))
        }
    };

    let sessions = call(
        "log_query",
        json!({ "sql": "SELECT scope, turn_count, event_count FROM nanocode_log_sessions ORDER BY updated_at_ms DESC LIMIT 5" }),
    )
    .await?;
    writeln!(out, "visible sessions: {sessions}")?;

    let all_visible = call(
        "log_query",
        json!({ "sql": "SELECT scope, turn_id, status FROM nanocode_log_turns ORDER BY scope" }),
    )
    .await?;
    writeln!(out, "visible turns for acme: {all_visible}")?;
    let visible_text = all_visible.to_string();
    assert!(visible_text.contains("tenant/acme/deploy-101"));
    assert!(visible_text.contains("tenant/acme/deploy-102"));
    assert!(!visible_text.contains("globex"), "other tenant leaked");
    assert!(
        !visible_text.contains("assistant/acme"),
        "assistant thread leaked"
    );

    let search = call(
        "log_query",
        json!({
            "sql": "SELECT scope, turn_id, seq, kind, tool, snippet, rank FROM nanocode_log_search_events($1, '', '', 20)",
            "params": ["\"lock contention\" -gmail"]
        }),
    )
    .await?;
    writeln!(out, "fts search: {search}")?;
    assert!(search.to_string().contains("deploy-101"));

    let turn_search = call(
        "log_query",
        json!({
            "sql": "SELECT scope, turn_id, prompt, snippet, rank FROM nanocode_log_search_turns($1, '', 20)",
            "params": ["settlement"]
        }),
    )
    .await?;
    writeln!(out, "turn fts search: {turn_search}")?;
    assert!(turn_search.to_string().contains("deploy-101"));

    verify_tenant_starvation(&sql, &readonly, acme_policy.as_ref(), &mut out).await?;
    verify_trigram_grep(write_pool, &readonly, acme_policy.as_ref(), &mut out).await?;

    let refused = call(
        "log_query",
        json!({ "sql": "DELETE FROM nanocode_log_turns" }),
    )
    .await?;
    writeln!(out, "write refusal: {refused}")?;
    assert!(refused.to_string().contains("rejected"));

    LogIndexWriter::set_scope_meta(
        sql.as_ref(),
        "tenant/acme/deploy-102",
        &ScopeMeta::excluded("acme", "thread"),
        1_764_700_099_000,
    )
    .await?;
    let after_exclude = call(
        "log_query",
        json!({ "sql": "SELECT scope FROM nanocode_log_sessions ORDER BY scope" }),
    )
    .await?;
    writeln!(out, "after dynamic exclude: {after_exclude}")?;
    assert!(!after_exclude.to_string().contains("deploy-102"));
    let excluded_fts = call(
        "log_query",
        json!({
            "sql": "SELECT scope FROM nanocode_log_search_events('migration', '', '', 20)"
        }),
    )
    .await?;
    assert!(
        !excluded_fts.to_string().contains("deploy-102"),
        "dynamically excluded scope leaked into FTS"
    );

    let setup = acme_policy.session(&QueryContext::default())?;
    let capped = readonly
        .query(&setup, bounds, "SELECT scope FROM nanocode_log_events", &[])
        .await?;
    writeln!(
        out,
        "bounded Execute(max_rows+1): rows={} truncated={}",
        capped.rows.len(),
        capped.truncated
    )?;
    assert_eq!(capped.rows.len(), 1);
    assert!(capped.truncated);

    verify_statement_timeout(&readonly, &setup, &mut out).await?;
    assert_eq!(readonly.dialect(), SqlDialect::Postgres);

    writeln!(out, "DEMO OK")?;
    Ok(())
}

async fn verify_tenant_starvation(
    sql: &Arc<dyn Sql>,
    readonly: &Arc<PgReadOnlySql>,
    acme_policy: &dyn ReadPolicy,
    out: &mut std::io::Stdout,
) -> AppResult<()> {
    let mut batch = ProjectedBatch::default();
    batch.events.push(EventRow {
        scope: "tenant/acme/deploy-101".to_owned(),
        seq: 90,
        ordinal: 0,
        turn_id: "t-old-acme".to_owned(),
        kind: "model".to_owned(),
        tool: "sql_explain".to_owned(),
        text: "Old acme deadlock trace on partition 7".to_owned(),
        at_ms: 1_764_700_000_500,
        ..EventRow::default()
    });
    for i in 0..300i64 {
        let scope = format!("tenant/globex/noise-{}", i % 10);
        let at_ms = 1_764_900_000_000 + i * 1000;
        batch
            .scopes
            .entry(scope.clone())
            .or_insert_with(|| ScopeRow {
                scope: scope.clone(),
                tenant: "globex".to_owned(),
                kind: "thread".to_owned(),
                excluded: false,
                updated_at_ms: at_ms,
            });
        batch.events.push(EventRow {
            scope,
            seq: i + 10,
            ordinal: 0,
            turn_id: format!("t-noise-{i}"),
            kind: "model".to_owned(),
            tool: "sql_explain".to_owned(),
            text: format!("Newer globex deadlock flood item {i}"),
            at_ms,
            ..EventRow::default()
        });
    }
    LogIndexWriter::flush_batch(sql.as_ref(), &batch).await?;
    let setup = acme_policy.session(&QueryContext::default())?;
    let res = readonly
        .query(
            &setup,
            QueryBounds::default(),
            "SELECT scope, turn_id, rank FROM nanocode_log_search_events('deadlock', '', '', 5)",
            &[],
        )
        .await?;
    writeln!(out, "tenant-starvation check: hits={}", res.rows.len())?;
    assert!(
        !res.rows.is_empty(),
        "acme hit starved by newer globex rows"
    );
    for row in &res.rows {
        let scope = row.first().and_then(Option::as_deref).unwrap_or_default();
        assert!(scope.starts_with("tenant/acme/"), "globex leaked: {scope}");
    }
    Ok(())
}

async fn verify_trigram_grep(
    write_pool: &PgPool,
    readonly: &Arc<PgReadOnlySql>,
    acme_policy: &dyn ReadPolicy,
    out: &mut std::io::Stdout,
) -> AppResult<()> {
    PgReadOnlySql::apply_trigram(write_pool, Some(READER_ROLE)).await?;
    let setup = acme_policy.session(&QueryContext::default())?;
    let hits = readonly
        .query(
            &setup,
            QueryBounds::default(),
            "SELECT scope, turn_id, snippet FROM nanocode_log_grep_events($1, '', '', 10)",
            &["bulk unnest"],
        )
        .await?;
    writeln!(out, "trigram grep hits={}", hits.rows.len())?;
    assert!(!hits.rows.is_empty(), "expected trigram grep hit for acme");
    let secret = readonly
        .query(
            &setup,
            QueryBounds::default(),
            "SELECT scope FROM nanocode_log_grep_events($1, '', '', 10)",
            &["confidential"],
        )
        .await?;
    assert!(secret.rows.is_empty(), "trigram grep leaked globex secret");
    Ok(())
}

async fn verify_statement_timeout(
    readonly: &Arc<PgReadOnlySql>,
    setup: &nanocode_log_query::SessionSetup,
    out: &mut std::io::Stdout,
) -> AppResult<()> {
    let tight = QueryBounds {
        statement_timeout: std::time::Duration::from_millis(100),
        ..QueryBounds::default()
    };
    let t0 = Instant::now();
    let res = readonly
        .query(setup, tight, "SELECT pg_sleep(2)", &[])
        .await;
    let elapsed_ms = t0.elapsed().as_millis();
    writeln!(
        out,
        "statement_timeout check: err={} elapsed_ms={elapsed_ms}",
        res.is_err()
    )?;
    assert!(
        res.is_err(),
        "statement_timeout did not fire in 1-RTT pipeline"
    );
    assert!(
        elapsed_ms < 1500,
        "statement_timeout took too long: {elapsed_ms}ms"
    );
    let healthy = readonly
        .query(setup, QueryBounds::default(), "SELECT 1 AS ok", &[])
        .await?;
    assert_eq!(healthy.rows.len(), 1);
    Ok(())
}

#[derive(Clone, Copy)]
struct BenchConfig {
    total_turns: usize,
    readers: usize,
    partitions: usize,
    ingest_workers: usize,
}

async fn run_bench(
    write_pool: &PgPool,
    sql: Arc<dyn Sql>,
    readonly: Arc<PgReadOnlySql>,
    gates: Arc<PgGateStore>,
    cfg: BenchConfig,
) -> AppResult<()> {
    let BenchConfig {
        total_turns,
        readers,
        partitions,
        ingest_workers,
    } = cfg;
    let mut out = std::io::stdout();
    let base_at_ms = 1_764_000_000_000_i64;
    let span_ms = (i64::try_from(total_turns).unwrap_or(0) * 10 + 100_000).max(32_000);
    if partitions > 0 {
        let parts_i64 = i64::try_from(partitions).unwrap_or(1).max(1);
        let step_ms = (span_ms + parts_i64 - 1) / parts_i64;
        LogIndexWriter::ensure_event_partitions(
            sql.as_ref(),
            base_at_ms,
            base_at_ms + span_ms,
            step_ms,
        )
        .await?;
    }

    let scopes_count = 100_000usize.min(total_turns.max(10));
    let workers = ingest_workers.clamp(1, 16);
    ingest_parallel(
        Arc::clone(&sql),
        total_turns,
        scopes_count,
        base_at_ms,
        workers,
        &mut out,
    )
    .await?;

    let vac_t0 = Instant::now();
    let mut conn = write_pool.acquire().await?;
    conn.simple(
        "VACUUM ANALYZE nanocode_log_scopes, nanocode_log_sessions, nanocode_log_turns, nanocode_log_events",
    )
    .await?;
    let db_size = query_scalar(
        &mut conn,
        "SELECT pg_size_pretty(pg_database_size(current_database()))",
    )
    .await?;
    let event_parts = query_scalar(
        &mut conn,
        "SELECT count(*)::text FROM pg_inherits WHERE inhparent = 'public.nanocode_log_events'::regclass",
    )
    .await?;
    let turn_parts = query_scalar(
        &mut conn,
        "SELECT count(*)::text FROM pg_inherits WHERE inhparent = 'public.nanocode_log_turns'::regclass",
    )
    .await?;
    writeln!(
        out,
        "vacuum_analyze={:.2}s db_size={db_size} scopes={scopes_count} event_partitions={event_parts} turn_partitions={turn_parts}",
        vac_t0.elapsed().as_secs_f64()
    )?;
    drop(conn);

    let policy = Arc::new(TenantPolicy::new(|_ctx| {
        Ok(TenantContext {
            role: Some(READER_ROLE.to_owned()),
            tenant: Some("acme".to_owned()),
            exclude_kinds: vec!["assistant".to_owned()],
            ..TenantContext::default()
        })
    }));
    let setup = policy.session(&QueryContext::default())?;
    let bounds = QueryBounds::default();

    let live_base = u64::try_from(base_at_ms + span_ms - 50_000).unwrap_or(1_764_800_000_000);
    let writer_handle = spawn_live_writer(Arc::clone(&sql), Arc::clone(&gates), live_base);
    let latencies = run_concurrent_readers(Arc::clone(&readonly), &setup, bounds, readers).await?;
    let _ = writer_handle.await;

    let mut conn = write_pool.acquire().await?;
    let waiting_locks = query_scalar(
        &mut conn,
        "SELECT count(*)::text FROM pg_locks WHERE NOT granted",
    )
    .await?;
    let deadlocks = query_scalar(
        &mut conn,
        "SELECT deadlocks::text FROM pg_stat_database WHERE datname = current_database()",
    )
    .await?;

    for (label, mut values) in latencies {
        values.sort_by(|a, b| a.total_cmp(b));
        let p50 = percentile(&values, 0.50);
        let p95 = percentile(&values, 0.95);
        let p99 = percentile(&values, 0.99);
        writeln!(
            out,
            "query={label:<22} n={:<3} p50={p50:6.2}ms p95={p95:6.2}ms p99={p99:6.2}ms",
            values.len()
        )?;
    }
    writeln!(out, "waiting_locks={waiting_locks} deadlocks={deadlocks}")?;
    print_explain_plans(write_pool, &mut out).await?;
    assert_eq!(deadlocks, "0", "detected Postgres deadlocks");
    writeln!(out, "BENCH OK")?;
    Ok(())
}

async fn ingest_parallel(
    sql: Arc<dyn Sql>,
    total_turns: usize,
    scopes_count: usize,
    base_at_ms: i64,
    workers: usize,
    out: &mut std::io::Stdout,
) -> AppResult<()> {
    let started = Instant::now();
    let done_turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let next_report = Arc::new(std::sync::atomic::AtomicUsize::new(
        (total_turns / 10).max(200_000).min(total_turns),
    ));
    let mut futs = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let sql = Arc::clone(&sql);
        let done_turns = Arc::clone(&done_turns);
        let done_events = Arc::clone(&done_events);
        let next_report = Arc::clone(&next_report);
        futs.push(async move {
            let batch_turns = 1_000usize;
            let mut cursor = 0usize;
            while cursor < total_turns {
                let mut batch = ProjectedBatch::default();
                let mut picked = 0usize;
                while cursor < total_turns && picked < batch_turns {
                    let bucket = cursor % scopes_count;
                    if bucket % workers == worker_id {
                        append_synth_turn(&mut batch, cursor, scopes_count, base_at_ms);
                        picked += 1;
                    }
                    cursor += 1;
                }
                if picked == 0 {
                    continue;
                }
                let ev_count = batch.events.len();
                LogIndexWriter::flush_batch(sql.as_ref(), &batch).await?;
                let t_now =
                    done_turns.fetch_add(picked, std::sync::atomic::Ordering::Relaxed) + picked;
                let e_now = done_events.fetch_add(ev_count, std::sync::atomic::Ordering::Relaxed)
                    + ev_count;
                let target = next_report.load(std::sync::atomic::Ordering::Relaxed);
                if t_now >= target
                    && next_report
                        .compare_exchange(
                            target,
                            target.saturating_add((total_turns / 10).max(200_000)),
                            std::sync::atomic::Ordering::AcqRel,
                            std::sync::atomic::Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    let secs = started.elapsed().as_secs_f64().max(0.001);
                    let _ = writeln!(
                        std::io::stdout(),
                        "ingested {t_now}/{total_turns} turns ({e_now} events) in {secs:.2}s ({:.0} turns/s, {:.0} events/s)",
                        t_now as f64 / secs,
                        e_now as f64 / secs
                    );
                }
            }
            Ok::<_, nanocode_log_query::LogQueryError>(())
        });
    }
    for res in join_in_order(futs).await {
        res?;
    }
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let total_events = done_events.load(std::sync::atomic::Ordering::Relaxed);
    writeln!(
        out,
        "ingest_complete turns={total_turns} events={total_events} workers={workers} elapsed={secs:.2}s ({:.0} turns/s, {:.0} events/s)",
        total_turns as f64 / secs,
        total_events as f64 / secs
    )?;
    Ok(())
}

fn spawn_live_writer(
    sql: Arc<dyn Sql>,
    gates: Arc<PgGateStore>,
    live_base: u64,
) -> nanocode_executor::JoinHandle<()> {
    nanocode_executor::spawn(async move {
        let classifier = Arc::new(PrefixClassifier::new(ScopeMeta::included("acme", "thread")));
        let projector = GateLogProjector::sql(Arc::clone(&gates), sql)
            .with_classifier(classifier)
            .with_dirty(gates.clone())
            .with_batch_size(256);
        for round in 0..40u64 {
            let scope = format!("live/acme/{}", round % 8);
            let seq = round + 1;
            if append_gate_turn(
                gates.as_ref(),
                &scope,
                seq,
                live_base + round * 100,
                &format!("live-t-{round}"),
                "live concurrent write during agent SQL benchmark",
                "completed without blocking read queries",
                "exec_command",
            )
            .await
            .is_ok()
            {
                let _ = projector.drain_dirty().await;
            }
        }
    })
}

async fn run_concurrent_readers(
    readonly: Arc<PgReadOnlySql>,
    setup: &nanocode_log_query::SessionSetup,
    bounds: QueryBounds,
    readers: usize,
) -> AppResult<std::collections::BTreeMap<&'static str, Vec<f64>>> {
    let queries = [
        (
            "fts_events",
            "SELECT scope, turn_id, seq, tool, snippet, rank FROM nanocode_log_search_events('settlement deadlock', '', '', 20)",
        ),
        (
            "fts_common_term",
            "SELECT scope, turn_id, seq, tool, snippet, rank FROM nanocode_log_search_events('service check', '', '', 20)",
        ),
        (
            "fts_turns",
            "SELECT scope, turn_id, seq, prompt, snippet, rank FROM nanocode_log_search_turns('settlement deadlock', '', 20)",
        ),
        (
            "recent_sessions",
            "SELECT scope, turn_count, event_count, updated_at_ms              FROM nanocode_log_sessions ORDER BY updated_at_ms DESC LIMIT 20",
        ),
        (
            "scope_range_read",
            "SELECT seq, ordinal, kind, tool, text FROM nanocode_log_events              WHERE scope = 'tenant/acme/s-42' AND seq >= 1 ORDER BY seq, ordinal LIMIT 50",
        ),
        (
            "tool_index_only",
            "SELECT scope, seq, ordinal, turn_id, kind, at_ms FROM nanocode_log_events              WHERE tool = 'sql_explain' ORDER BY at_ms DESC LIMIT 20",
        ),
        (
            "unbounded_scan_capped",
            "SELECT scope, seq, kind FROM nanocode_log_events",
        ),
    ];

    let mut futs = Vec::with_capacity(readers);
    for worker in 0..readers {
        let readonly = Arc::clone(&readonly);
        let setup = setup.clone();
        futs.push(async move {
            let mut timings: Vec<(&'static str, f64, usize, bool)> = Vec::new();
            for iter in 0..35usize {
                let (label, q) = queries[(worker + iter) % queries.len()];
                let t0 = Instant::now();
                let res = readonly.query(&setup, bounds, q, &[]).await?;
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                timings.push((label, ms, res.rows.len(), res.truncated));
            }
            Ok::<_, nanocode_log_query::LogQueryError>(timings)
        });
    }
    let all_results = join_in_order(futs).await;
    let mut by_label: std::collections::BTreeMap<&'static str, Vec<f64>> =
        std::collections::BTreeMap::new();
    for worker_res in all_results {
        for (label, ms, _rows, _truncated) in worker_res? {
            by_label.entry(label).or_default().push(ms);
        }
    }
    Ok(by_label)
}

async fn query_scalar(conn: &mut nanocode_store_sql::Pooled, sql: &str) -> AppResult<String> {
    let sets = conn.simple(sql).await?;
    Ok(sets
        .first()
        .and_then(|set| set.first())
        .and_then(|row| row.first())
        .and_then(Option::as_deref)
        .unwrap_or("0")
        .to_owned())
}

async fn print_explain_plans(write_pool: &PgPool, out: &mut std::io::Stdout) -> AppResult<()> {
    let mut conn = write_pool.acquire().await?;
    let plans = [
        (
            "recent_sessions",
            "EXPLAIN (ANALYZE, BUFFERS) SELECT scope, turn_count, event_count, updated_at_ms              FROM nanocode_log_sessions ORDER BY updated_at_ms DESC LIMIT 20",
        ),
        (
            "tool_index_only",
            "EXPLAIN (ANALYZE, BUFFERS) SELECT scope, seq, ordinal, turn_id, kind, at_ms              FROM nanocode_log_events WHERE tool = 'sql_explain' ORDER BY at_ms DESC LIMIT 20",
        ),
        (
            "scope_range_read",
            "EXPLAIN (ANALYZE, BUFFERS) SELECT seq, ordinal, kind, tool, text              FROM nanocode_log_events WHERE scope = 'tenant/acme/s-42' AND seq >= 1              ORDER BY seq, ordinal LIMIT 50",
        ),
    ];
    for (label, sql) in plans {
        conn.simple("BEGIN TRANSACTION READ ONLY").await?;
        conn.simple("SELECT set_config('jit', 'off', true)").await?;
        conn.simple(&format!("SET LOCAL ROLE \"{READER_ROLE}\""))
            .await?;
        conn.simple("SELECT set_config('nanocode.tenant', 'acme', true)")
            .await?;
        conn.simple("SELECT set_config('nanocode.exclude_kinds', 'assistant', true)")
            .await?;
        let sets = conn.simple(sql).await?;
        let _ = conn.simple("ROLLBACK").await;
        writeln!(out, "--- EXPLAIN {label} ---")?;
        if let Some(rows) = sets.first() {
            for row in rows.iter().take(12) {
                if let Some(line) = row.first().and_then(Option::as_deref) {
                    writeln!(out, "  {line}")?;
                }
            }
        }
    }
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted.get(idx).copied().unwrap_or(0.0)
}

fn append_synth_turn(batch: &mut ProjectedBatch, id: usize, scopes_count: usize, base_at_ms: i64) {
    let bucket = id % scopes_count;
    let (tenant, kind, excluded, scope) = if bucket.is_multiple_of(10) {
        (
            "acme",
            "assistant",
            true,
            format!("assistant/acme/s-{bucket}"),
        )
    } else if bucket.is_multiple_of(5) {
        (
            "globex",
            "thread",
            false,
            format!("tenant/globex/s-{bucket}"),
        )
    } else {
        ("acme", "thread", false, format!("tenant/acme/s-{bucket}"))
    };
    let at_ms = base_at_ms + i64::try_from(id).unwrap_or(0) * 10;
    let seq = i64::try_from(id / scopes_count + 1).unwrap_or(1);
    let turn_id = format!("t-{id}");
    let rare = id % 10_000 == 42;
    let prompt = if rare {
        format!(
            "Investigate settlement deadlock on shard {} batch {}",
            id % 64,
            id
        )
    } else {
        format!("Routine check for service {} request {}", id % 128, id)
    };
    let response = if rare {
        "Resolved settlement deadlock with bulk unnest upsert".to_owned()
    } else {
        "All checks green".to_owned()
    };

    batch
        .scopes
        .entry(scope.clone())
        .or_insert_with(|| ScopeRow {
            scope: scope.clone(),
            tenant: tenant.to_owned(),
            kind: kind.to_owned(),
            excluded,
            updated_at_ms: at_ms,
        });
    let session = batch
        .sessions
        .entry(scope.clone())
        .or_insert_with(|| SessionDelta {
            scope: scope.clone(),
            tenant: tenant.to_owned(),
            kind: kind.to_owned(),
            excluded,
            first_at_ms: at_ms,
            updated_at_ms: at_ms,
            ..SessionDelta::default()
        });
    session.turn_count += 1;
    session.event_count += 2;
    session.updated_at_ms = at_ms;

    batch.turns.insert(
        (scope.clone(), turn_id.clone()),
        TurnDelta {
            scope: scope.clone(),
            turn_id: turn_id.clone(),
            tenant: tenant.to_owned(),
            scope_kind: kind.to_owned(),
            excluded,
            seq,
            status: "finished".to_owned(),
            outcome: "completed".to_owned(),
            actor: "bench".to_owned(),
            prompt: prompt.clone(),
            response: response.clone(),
            started_at_ms: at_ms,
            ended_at_ms: at_ms + 5,
        },
    );
    batch.events.push(EventRow {
        scope: scope.clone(),
        seq,
        ordinal: 0,
        tenant: tenant.to_owned(),
        scope_kind: kind.to_owned(),
        excluded,
        turn_id: turn_id.clone(),
        kind: "admitted".to_owned(),
        text: prompt,
        at_ms,
        ..EventRow::default()
    });
    batch.events.push(EventRow {
        scope,
        seq,
        ordinal: 1,
        tenant: tenant.to_owned(),
        scope_kind: kind.to_owned(),
        excluded,
        turn_id,
        kind: "model".to_owned(),
        tool: if rare {
            "sql_explain".to_owned()
        } else {
            String::new()
        },
        text: response,
        at_ms: at_ms + 5,
        ..EventRow::default()
    });
}

#[allow(clippy::too_many_arguments)]
async fn append_gate_turn(
    gates: &PgGateStore,
    scope: &str,
    seq: u64,
    at_ms: u64,
    turn: &str,
    prompt: &str,
    answer: &str,
    tool: &str,
) -> AppResult<()> {
    let session = Session::new(scope);
    let head = gates.claim(&session).await?;
    let mut writer = Writer::new(
        session.clone(),
        LiveContext::new(head),
        Codec::Plain,
        AtRisk::STANDARD,
    );
    writer
        .retable(&[tool.to_owned()], |_, _, _| Err("unused".to_owned()))
        .map_err(|err| format!("retable: {err:?}"))?;
    writer
        .value(ValueKind::Time, at_ms.to_le_bytes().to_vec())
        .map_err(|err| format!("value: {err:?}"))?;
    writer
        .input(
            InputClass::Prompt,
            u128::from(seq).to_le_bytes(),
            &encode_input_frame(turn, "alice", prompt),
        )
        .map_err(|err| format!("input: {err:?}"))?;
    let _ = writer
        .output(
            seq,
            vec![
                Block::ToolUse {
                    id: format!("c-{seq}"),
                    tool: 0,
                    input: json!({ "text": prompt }).to_string().into_bytes(),
                },
                Block::Text(answer.to_owned()),
            ],
            500,
            true,
        )
        .map_err(|err| format!("output: {err:?}"))?;
    writer
        .result(seq, 0, Status::Ok, answer.as_bytes())
        .map_err(|err| format!("result: {err:?}"))?;
    let encoded = writer
        .reply(Outcome::Completed)
        .map_err(|err| format!("reply: {err:?}"))?;
    let head = gates
        .append(&session, head, encoded)
        .await
        .map_err(|err| format!("append: {err:?}"))?;
    writer
        .committed(head)
        .map_err(|err| format!("committed: {err:?}"))?;
    writer
        .published()
        .map_err(|err| format!("published: {err:?}"))?;
    Ok(())
}

fn put_var(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn encode_input_frame(turn_id: &str, actor: &str, prompt: &str) -> Vec<u8> {
    let meta = json!({ "actor": actor }).to_string();
    let val = json!({ "prompt": prompt }).to_string();
    let mut out = Vec::with_capacity(turn_id.len() + meta.len() + val.len() + 16);
    put_var(&mut out, turn_id.len() as u64);
    out.extend_from_slice(turn_id.as_bytes());
    put_var(&mut out, 0);
    put_var(&mut out, 0);
    put_var(&mut out, meta.len() as u64);
    out.extend_from_slice(meta.as_bytes());
    out.extend_from_slice(val.as_bytes());
    out
}
