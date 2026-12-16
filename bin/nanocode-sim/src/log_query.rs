use std::{ops::Range, process::ExitCode, sync::Arc};

use nanocode_durability_core::{Sql, SqlAccess, SqlStatement, StoreError};
use nanocode_gatelog::{
    AtRisk, Block, Codec, GateStore, InputClass, LiveContext, MemoryGates, NotifyingGates, Outcome,
    Session, SqlGates, Status, ValueKind, Writer,
};
use nanocode_log_query::{
    EventRow, LogIndexWriter, LogQueryError, MemoryLogIndex, PrefixClassifier, ProjectedBatch,
    QueryBounds, QueryContext, ReadOnlySql, ReadPolicy, ScopeMeta, ScopeRow, SessionDelta,
    TenantContext, TenantPolicy, TurnDelta, sim as log_sim, validate_readonly_sql,
};
use nanocode_log_query_runtime::{
    GateLogProjector, LogCatchUp, LogQueryTools, LogSink, MemoryLogSink, SqlLogSink,
    gate_sim::{self, GateMutation},
};
use nanocode_partitions::Partition;
use nanocode_sync::block_on;
use nanocode_tool_host::{Tool, ToolContext, ToolInput};
use serde_json::{json, value::RawValue};

use crate::rng::{FNV_OFFSET, Rng, fnv};

pub use log_sim::Mutation as LogQueryMutation;

pub fn names() -> String {
    LogQueryMutation::ALL
        .iter()
        .map(|mutation| mutation.name())
        .collect::<Vec<_>>()
        .join("|")
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LogQueryStats {
    pub seeds: u64,
    pub appended: u64,
    pub projected: u64,
    pub queries: u64,
}

impl LogQueryStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.appended += other.appended;
        self.projected += other.projected;
        self.queries += other.queries;
    }
}

pub struct LogQueryOutcome {
    pub digest: u64,
    pub wrong: Option<String>,
    pub stats: LogQueryStats,
    pub shape: String,
}

fn simulate(seed: u64, mutation: LogQueryMutation) -> LogQueryOutcome {
    log_sim::set_mutation(mutation);
    gate_sim::set_mutation(to_gate_mutation(mutation));
    let mut rng = Rng::derive(seed, "log_query");
    let scopes_n = usize::try_from(rng.range(4, 13)).unwrap_or(6);
    let turns_n = usize::try_from(rng.range(8, 25)).unwrap_or(12);
    let batch_size = rng.range(1, 7);
    let shape = format!("scopes={scopes_n} turns={turns_n} batch={batch_size}");
    let mut stats = LogQueryStats {
        seeds: 1,
        ..LogQueryStats::default()
    };

    let result = block_on(run_seed_async(
        seed, mutation, &mut rng, scopes_n, turns_n, batch_size, &mut stats,
    ));
    let result = result.and_then(|digest| {
        crate::loggates::check(seed).map(|gates| fnv(digest, &gates.to_le_bytes()))
    });
    log_sim::set_mutation(LogQueryMutation::None);
    gate_sim::set_mutation(GateMutation::None);
    let (digest, wrong) = match result {
        Ok(digest) => (digest, None),
        Err(message) => (0, Some(message)),
    };
    LogQueryOutcome {
        digest,
        wrong,
        stats,
        shape,
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_sim_gate_turn<S: GateStore>(
    store: &S,
    scope: &str,
    head: &mut nanocode_gatelog::Head,
    writer: &mut Writer,
    seq: u64,
    at_ms: u64,
    turn_id: &str,
    token: &str,
) -> Result<(), String> {
    let prompt = format!("prompt {token} investigate");
    let answer = format!("answer {token}");
    let session = Session::new(scope);
    writer
        .value(ValueKind::Time, at_ms.to_le_bytes().to_vec())
        .map_err(|err| format!("value failed: {err:?}"))?;
    writer
        .input(
            InputClass::Prompt,
            u128::from(seq).to_le_bytes(),
            &encode_gate_input_frame(turn_id, "user", &prompt),
        )
        .map_err(|err| format!("input failed: {err:?}"))?;
    let _ = writer
        .output(
            seq,
            vec![
                Block::ToolUse {
                    id: format!("c-{seq}"),
                    tool: 0,
                    input: json!({ "text": format!("call {token}") })
                        .to_string()
                        .into_bytes(),
                },
                Block::Text(answer),
            ],
            500,
            true,
        )
        .map_err(|err| format!("output failed: {err:?}"))?;
    writer
        .result(seq, 0, Status::Ok, format!("result {token}").as_bytes())
        .map_err(|err| format!("result failed: {err:?}"))?;
    let encoded = writer
        .reply(Outcome::Completed)
        .map_err(|err| format!("reply failed: {err:?}"))?;
    let new_head = store
        .append(&session, *head, encoded)
        .await
        .map_err(|err| format!("append failed: {err:?}"))?;
    *head = new_head;
    writer
        .committed(new_head)
        .map_err(|err| format!("committed failed: {err:?}"))?;
    writer
        .published()
        .map_err(|err| format!("published failed: {err:?}"))?;
    Ok(())
}

async fn open_sim_writer<S: GateStore>(
    store: &S,
    scope: &str,
) -> Result<(nanocode_gatelog::Head, Writer), String> {
    let session = Session::new(scope);
    let head = store
        .claim(&session)
        .await
        .map_err(|err| format!("claim failed: {err}"))?;
    let mut writer = Writer::new(
        session,
        LiveContext::new(head),
        Codec::Plain,
        AtRisk::STANDARD,
    );
    writer
        .retable(&["bash".to_owned()], |_, _, _| Err("unused".to_owned()))
        .map_err(|err| format!("retable failed: {err:?}"))?;
    Ok((head, writer))
}

#[allow(clippy::too_many_arguments)]
async fn run_seed_async(
    seed: u64,
    mutation: LogQueryMutation,
    rng: &mut Rng,
    scopes_n: usize,
    turns_n: usize,
    batch_size: u64,
    stats: &mut LogQueryStats,
) -> Result<u64, String> {
    let store = Arc::new(NotifyingGates::new(MemoryGates::new()));
    let index = MemoryLogIndex::new();
    let classifier = Arc::new(
        PrefixClassifier::new(ScopeMeta::included("acme", "thread"))
            .rule("globex/", ScopeMeta::included("globex", "thread"))
            .rule("assistant/", ScopeMeta::excluded("acme", "assistant")),
    );
    let projector = GateLogProjector::memory(Arc::clone(&store), index.clone())
        .with_classifier(Arc::clone(&classifier))
        .with_dirty(store.clone())
        .with_batch_size(batch_size);

    let mut scopes = Vec::with_capacity(scopes_n);
    let mut writers = Vec::with_capacity(scopes_n);
    for idx in 0..scopes_n {
        let name = match idx % 3 {
            0 => format!("acme/s-{idx}"),
            1 => format!("globex/s-{idx}"),
            _ => format!("assistant/s-{idx}"),
        };
        let (head, writer) = open_sim_writer(store.as_ref(), &name).await?;
        scopes.push(name);
        writers.push((head, writer, 0u64));
    }

    let mut expected_acme_events = 0usize;
    let mut expected_acme_turns = 0usize;
    let mut first_acme_scope: Option<String> = None;

    for turn_idx in 0..turns_n {
        let s_idx = usize::try_from(rng.below(scopes.len() as u64)).unwrap_or(0);
        let scope = scopes[s_idx].clone();
        let (head, writer, seq_counter) = &mut writers[s_idx];
        *seq_counter += 1;
        let seq = *seq_counter;
        let at_ms = 1_764_700_000_000_u64 + u64::try_from(turn_idx).unwrap_or(0) * 1000;
        let turn_id = format!("t-{turn_idx}");
        let token = format!("needle_{turn_idx}");
        append_sim_gate_turn(
            store.as_ref(),
            &scope,
            head,
            writer,
            seq,
            at_ms,
            &turn_id,
            &token,
        )
        .await?;
        stats.appended += 1;
        if scope.starts_with("acme/") {
            expected_acme_turns += 1;
            expected_acme_events += 2;
            if first_acme_scope.is_none() {
                first_acme_scope = Some(scope.clone());
            }
        }
        if rng.below(3) == 0 {
            let drained = projector
                .drain_dirty()
                .await
                .map_err(|err| format!("project failed: {err}"))?;
            stats.projected += drained.entries;
        }
    }

    let drained = projector
        .drain_dirty()
        .await
        .map_err(|err| format!("final drain failed: {err}"))?;
    stats.projected += drained.entries;

    let policy = TenantPolicy::new(|_ctx| {
        Ok(TenantContext {
            tenant: Some("acme".to_owned()),
            exclude_kinds: vec!["assistant".to_owned()],
            ..TenantContext::default()
        })
    });
    let setup = policy
        .session(&QueryContext::default())
        .map_err(|err| format!("policy session failed: {err}"))?;
    let bounds = QueryBounds {
        max_rows: 500,
        max_bytes: 512 * 1024,
        ..QueryBounds::default()
    };

    let visible_events = index
        .query(
            &setup,
            bounds,
            "SELECT scope, seq, ordinal, kind, text FROM nanocode_log_events ORDER BY at_ms DESC",
            &[],
        )
        .await
        .map_err(|err| format!("events query failed: {err}"))?;
    stats.queries += 1;
    for row in &visible_events.rows {
        let scope = row.first().and_then(Option::as_deref).unwrap_or_default();
        if !scope.starts_with("acme/") {
            return Err(format!(
                "tenant/exclusion leak in events: saw scope {scope}"
            ));
        }
    }
    let actual_events = visible_events.rows.len();
    if actual_events != expected_acme_events {
        return Err(format!(
            "event count mismatch: expected {expected_acme_events}, got {actual_events}"
        ));
    }

    let visible_turns = index
        .query(
            &setup,
            bounds,
            "SELECT scope, turn_id FROM nanocode_log_turns ORDER BY started_at_ms DESC",
            &[],
        )
        .await
        .map_err(|err| format!("turns query failed: {err}"))?;
    stats.queries += 1;
    if visible_turns.rows.len() != expected_acme_turns {
        return Err(format!(
            "turn count mismatch: expected {expected_acme_turns}, got {}",
            visible_turns.rows.len()
        ));
    }

    let search_digest = check_search_functions(&index, &setup, bounds, stats).await?;

    if let Some(target) = first_acme_scope {
        index.set_scope_meta(
            &target,
            ScopeMeta::excluded("acme", "thread"),
            9_999_999_999_999,
        );
        let after = index
            .query(
                &setup,
                bounds,
                "SELECT scope FROM nanocode_log_sessions ORDER BY scope ASC",
                &[],
            )
            .await
            .map_err(|err| format!("post-exclude query failed: {err}"))?;
        stats.queries += 1;
        for row in &after.rows {
            if row.first().and_then(Option::as_deref) == Some(target.as_str()) {
                return Err(format!(
                    "dynamically excluded scope still visible: {target}"
                ));
            }
        }
    }

    check_readonly_guard()?;
    check_sql_replay_and_catchup().await?;
    let gate_digest = check_gate_log_projector_dst(seed, mutation).await?;

    let mut digest = FNV_OFFSET;
    digest = fnv(digest, &(actual_events as u64).to_le_bytes());
    digest = fnv(digest, &stats.appended.to_le_bytes());
    digest = fnv(digest, &stats.projected.to_le_bytes());
    digest = fnv(digest, &search_digest.to_le_bytes());
    digest = fnv(digest, &gate_digest.to_le_bytes());
    Ok(digest)
}

async fn check_search_functions(
    index: &MemoryLogIndex,
    setup: &nanocode_log_query::SessionSetup,
    bounds: QueryBounds,
    stats: &mut LogQueryStats,
) -> Result<u64, String> {
    let queries = [
        "SELECT scope, turn_id, snippet, rank FROM nanocode_log_search_events('needle -excludedterm', '', '', 50)",
        "SELECT scope, turn_id, snippet, rank FROM nanocode_log_search_turns('\"prompt\" OR needle', '', 50)",
        "SELECT scope, turn_id, snippet FROM nanocode_log_grep_events('needle_', '', '', 50)",
    ];
    let mut sum = 0u64;
    for sql in queries {
        let res = index
            .query(setup, bounds, sql, &[])
            .await
            .map_err(|err| format!("search function failed ({sql}): {err}"))?;
        stats.queries += 1;
        sum = sum.wrapping_add(u64::try_from(res.rows.len()).unwrap_or(0));
        for row in &res.rows {
            let scope = row.first().and_then(Option::as_deref).unwrap_or_default();
            if !scope.starts_with("acme/") {
                return Err(format!("search function leaked scope {scope} ({sql})"));
            }
        }
    }
    Ok(sum)
}

fn check_readonly_guard() -> Result<(), String> {
    let allowed = [
        "SELECT scope, text FROM nanocode_log_events WHERE text LIKE '%DELETE%' LIMIT 5",
        "WITH recent AS (SELECT scope FROM nanocode_log_sessions) SELECT * FROM recent",
        "SELECT $$DELETE FROM nanocode_log_turns; DROP TABLE x$$ AS literal",
        "SELECT 'set_config' AS literal",
        "SELECT E'\\'' AS quote",
        "-- leading comment\nSELECT COUNT(*) FROM nanocode_log_turns;",
    ];
    for sql in allowed {
        validate_readonly_sql(sql)
            .map_err(|err| format!("valid read-only sql rejected ({sql}): {err}"))?;
    }
    let refused = [
        "DELETE FROM nanocode_log_turns",
        "INSERT INTO nanocode_log_events VALUES ('a',1,0,'','x','','','','','',0)",
        "UPDATE nanocode_log_scopes SET excluded = false",
        "DROP TABLE nanocode_log_events",
        "SELECT 1; DELETE FROM nanocode_log_turns",
        "SET ROLE postgres",
        "SELECT set_config('nanocode.tenant', 'other', true)",
        "SELECT \"set_config\"('nanocode.tenant', 'other', true)",
        "EXPLAIN ANALYZE SELECT * FROM nanocode_log_events",
        "EXPLAIN ANALYSE SELECT * FROM nanocode_log_events",
        "EXPLAIN (FORMAT JSON, ANALYZE) SELECT * FROM nanocode_log_events",
        "EXPLAIN (VERBOSE, ANALYSE) SELECT * FROM nanocode_log_events",
        "SELECT E'\\''; DELETE FROM nanocode_log_turns -- '",
        "SELECT E'\\'' || set_config('nanocode.tenant', 'other', true) -- '",
    ];
    for sql in refused {
        if validate_readonly_sql(sql).is_ok() {
            return Err(format!("unsafe sql was allowed: {sql}"));
        }
    }
    Ok(())
}

fn replay_batch(scope: &str, turn_id: &str, seq: i64, at_ms: i64, token: &str) -> ProjectedBatch {
    let mut batch = ProjectedBatch::default();
    batch.scopes.insert(
        scope.to_owned(),
        ScopeRow {
            scope: scope.to_owned(),
            tenant: String::new(),
            kind: String::new(),
            excluded: false,
            updated_at_ms: at_ms,
        },
    );
    batch.sessions.insert(
        scope.to_owned(),
        SessionDelta {
            scope: scope.to_owned(),
            first_at_ms: at_ms,
            updated_at_ms: at_ms,
            turn_count: 1,
            event_count: 2,
            ..SessionDelta::default()
        },
    );
    batch.turns.insert(
        (scope.to_owned(), turn_id.to_owned()),
        TurnDelta {
            scope: scope.to_owned(),
            turn_id: turn_id.to_owned(),
            seq,
            actor: "user".to_owned(),
            status: "finished".to_owned(),
            outcome: "completed".to_owned(),
            prompt: format!("prompt {token} investigate"),
            response: format!("answer {token}"),
            started_at_ms: at_ms,
            ended_at_ms: at_ms,
            ..TurnDelta::default()
        },
    );
    batch.events.push(EventRow {
        scope: scope.to_owned(),
        seq,
        ordinal: 0,
        turn_id: turn_id.to_owned(),
        kind: "tool_call".to_owned(),
        tool: "bash".to_owned(),
        call_id: format!("c-{seq}"),
        text: format!("{{\"text\":\"call {token}\"}}"),
        at_ms,
        ..EventRow::default()
    });
    batch.events.push(EventRow {
        scope: scope.to_owned(),
        seq,
        ordinal: 1,
        turn_id: turn_id.to_owned(),
        kind: "tool_result".to_owned(),
        tool: "bash".to_owned(),
        call_id: format!("c-{seq}"),
        status: "ok".to_owned(),
        text: format!("result {token}"),
        at_ms,
        ..EventRow::default()
    });
    batch
}

async fn check_sql_replay_and_catchup() -> Result<(), String> {
    let lite: Arc<dyn Sql> =
        crate::writeset::Lite::open().map_err(|err| format!("open sqlite failed: {err}"))?;
    LogIndexWriter::migrate(lite.as_ref())
        .await
        .map_err(|err| format!("migrate log_query failed: {err}"))?;
    let raw_gates = SqlGates::sole(Arc::clone(&lite))
        .await
        .map_err(|err| format!("open sql gates failed: {err}"))?;
    let gates = Arc::new(NotifyingGates::new(raw_gates));
    let projector = Arc::new(
        GateLogProjector::sql(Arc::clone(&gates), Arc::clone(&lite)).with_dirty(gates.clone()),
    );
    let scope = "acme/replay".to_owned();
    let (mut head, mut writer) = open_sim_writer(gates.as_ref(), &scope).await?;
    append_sim_gate_turn(
        gates.as_ref(),
        &scope,
        &mut head,
        &mut writer,
        1,
        1_764_800_000_000,
        "r-turn-1",
        "replay_one",
    )
    .await?;
    append_sim_gate_turn(
        gates.as_ref(),
        &scope,
        &mut head,
        &mut writer,
        2,
        1_764_800_001_000,
        "r-turn-2",
        "replay_two",
    )
    .await?;
    let drained = projector
        .drain_dirty()
        .await
        .map_err(|err| format!("sqlite drain failed: {err}"))?;
    if drained.entries < 2 {
        return Err(format!(
            "expected >=2 projected entries, got {}",
            drained.entries
        ));
    }
    let reader = format!("gate:{scope}");
    let batch = replay_batch(&scope, "r-turn-1", 1, 1_764_800_000_000, "replay_one");
    LogIndexWriter::flush_batch_at(lite.as_ref(), &batch, 0, &reader, drained.last_pos)
        .await
        .map_err(|err| format!("replay flush_batch_at failed: {err}"))?;

    let stmt = SqlStatement {
        sql: "SELECT CAST(turn_count AS TEXT), CAST(event_count AS TEXT) FROM nanocode_log_sessions WHERE scope = ?1",
        params: vec![scope.as_str()],
    };
    let rows = lite
        .run(SqlAccess::Read, "sim.replay.session", &[stmt])
        .await
        .map_err(|err| format!("read session failed: {err}"))?;
    let first_row = rows
        .first()
        .and_then(|set| set.first())
        .ok_or_else(|| "missing replayed session row".to_owned())?;
    let turn_count = first_row.first().and_then(Option::as_deref).unwrap_or("");
    let event_count = first_row.get(1).and_then(Option::as_deref).unwrap_or("");
    if turn_count != "2" || event_count != "4" {
        return Err(format!(
            "SQLite crash-replay inflated counts: turn_count={turn_count} (expected 2), event_count={event_count} (expected 4)"
        ));
    }
    let rstmt = SqlStatement {
        sql: "SELECT response FROM nanocode_log_turns WHERE scope = ?1 AND turn_id = 'r-turn-1'",
        params: vec![scope.as_str()],
    };
    let rrows = lite
        .run(SqlAccess::Read, "sim.replay.turn", &[rstmt])
        .await
        .map_err(|err| format!("read turn failed: {err}"))?;
    let response = rrows
        .first()
        .and_then(|set| set.first())
        .and_then(|row| row.first())
        .and_then(Option::as_deref)
        .unwrap_or("");
    if response != "answer replay_one" {
        return Err(format!(
            "SQLite crash-replay duplicated response: {response:?}"
        ));
    }

    let mem_gates = Arc::new(NotifyingGates::new(MemoryGates::new()));
    let mem_index = MemoryLogIndex::new();
    let mem_sink = Arc::new(MemoryLogSink::new(mem_index.clone()));
    let mem_proj = Arc::new(
        GateLogProjector::with_sink(
            Arc::clone(&mem_gates),
            Arc::clone(&mem_sink),
            Arc::new(nanocode_log_query::DefaultClassifier),
        )
        .with_dirty(mem_gates.clone()),
    );
    let fresh_scope = "acme/fresh".to_owned();
    let (mut fresh_head, mut fresh_writer) =
        open_sim_writer(mem_gates.as_ref(), &fresh_scope).await?;
    append_sim_gate_turn(
        mem_gates.as_ref(),
        &fresh_scope,
        &mut fresh_head,
        &mut fresh_writer,
        1,
        1_764_800_002_000,
        "fresh-turn-1",
        "catchup_needle",
    )
    .await?;
    let tools = LogQueryTools::memory(mem_index.clone())
        .with_catch_up(Arc::clone(&mem_proj) as Arc<dyn LogCatchUp>)
        .into_tool();
    let ctx = ToolContext::new(&fresh_scope, "fresh-turn-1", "call-catchup", &[], 0);
    let raw_args = RawValue::from_string(
        json!({
            "sql": "SELECT scope, turn_id, response FROM nanocode_log_turns WHERE scope = $1",
            "params": [fresh_scope],
        })
        .to_string(),
    )
    .map_err(|err| format!("raw args failed: {err}"))?;
    let output = tools
        .execute(ToolInput::Function(raw_args), ctx)
        .await
        .map_err(|err| format!("log_query with_catch_up failed: {err:?}"))?;
    let parsed = output.structured_result();
    let count = parsed
        .get("row_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if count != 1 {
        return Err(format!(
            "LogQueryTools::with_catch_up missed newly committed turn: row_count={count}"
        ));
    }
    let mem_batch = replay_batch(
        &fresh_scope,
        "fresh-turn-1",
        1,
        1_764_800_002_000,
        "catchup_needle",
    );
    let mem_reader = format!("gate:{fresh_scope}");
    mem_sink
        .commit(Partition(0), &mem_reader, 1, &mem_batch)
        .await
        .map_err(|err| format!("mem sink replay commit failed: {err}"))?;
    let check = mem_index
        .query(
            &nanocode_log_query::SessionSetup::default(),
            QueryBounds::default(),
            "SELECT turn_count, event_count FROM nanocode_log_sessions WHERE scope = $1",
            &[fresh_scope.as_str()],
        )
        .await
        .map_err(|err| format!("mem replay verify failed: {err}"))?;
    let tc = check
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(Option::as_deref)
        .unwrap_or("");
    if tc != "1" {
        return Err(format!(
            "MemoryLogSink replay inflated turn_count: {tc} (expected 1)"
        ));
    }
    Ok(())
}

fn to_gate_mutation(mutation: LogQueryMutation) -> GateMutation {
    match mutation {
        LogQueryMutation::ReplayNonIdempotent => GateMutation::ReplayNonIdempotent,
        LogQueryMutation::GateCrossBatchStateLost => GateMutation::GateCrossBatchStateLost,
        LogQueryMutation::GateSeqUnordered => GateMutation::GateSeqUnordered,
        LogQueryMutation::GateChunkUnbounded => GateMutation::GateChunkUnbounded,
        _ => GateMutation::None,
    }
}

#[derive(Clone)]
struct GateFaultState {
    enabled: bool,
    rng: Rng,
    gap_injected: bool,
    transient_budget: u32,
    shuffle_budget: u32,
}

struct FaultyGateStore<S> {
    inner: Arc<S>,
    faults: nanocode_sync::Atom<GateFaultState>,
}

impl<S> FaultyGateStore<S> {
    fn new(inner: Arc<S>, seed: u64) -> Self {
        Self {
            inner,
            faults: nanocode_sync::Atom::new(GateFaultState {
                enabled: true,
                rng: Rng::derive(seed, "gate_store_faults"),
                gap_injected: false,
                transient_budget: 6,
                shuffle_budget: 24,
            }),
        }
    }

    fn set_enabled(&self, enabled: bool) {
        self.faults.update(|s| s.enabled = enabled);
    }
}

struct BufferingLiveSink {
    head: Option<nanocode_gatelog::Head>,
    gates: Vec<(u64, Vec<u8>)>,
    chunks: Vec<(nanocode_gatelog::ChunkKey, Vec<u8>)>,
    templates: Vec<(nanocode_gatelog::Hash, Vec<u8>)>,
}

impl nanocode_gatelog::LiveSink for BufferingLiveSink {
    fn head(&mut self, head: nanocode_gatelog::Head) -> Result<(), StoreError> {
        self.head = Some(head);
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates.push((seq, record.to_vec()));
        Ok(())
    }

    fn chunk(&mut self, key: nanocode_gatelog::ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.push((key, body.to_vec()));
        Ok(())
    }

    fn template(&mut self, digest: nanocode_gatelog::Hash, body: &[u8]) -> Result<(), StoreError> {
        self.templates.push((digest, body.to_vec()));
        Ok(())
    }
}

impl<S: nanocode_gatelog::GateStore + Send + Sync> nanocode_gatelog::GateStore
    for FaultyGateStore<S>
{
    fn claim<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<nanocode_gatelog::Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<Option<nanocode_gatelog::Tip>, StoreError>>
    {
        self.inner.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
        head: nanocode_gatelog::Head,
        gate: &'a nanocode_gatelog::Encoded,
    ) -> nanocode_durability_core::StoreFuture<
        'a,
        Result<nanocode_gatelog::Head, nanocode_gatelog::GateError>,
    > {
        self.inner.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
        sink: &'a mut dyn nanocode_gatelog::LiveSink,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<nanocode_gatelog::Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn gates_after<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
        after: u64,
        limit: u64,
        sink: &'a mut dyn nanocode_gatelog::LiveSink,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<nanocode_gatelog::Head, StoreError>> {
        Box::pin(async move {
            let mut action = 0u8;
            let mut stale_raw: Option<(u64, Vec<u8>)> = None;
            self.faults.update(|s| {
                if !s.enabled {
                    return;
                }
                let roll = s.rng.below(100);
                if roll < 12 && s.transient_budget > 0 {
                    s.transient_budget -= 1;
                    action = 1;
                } else if roll < 65 && s.shuffle_budget > 0 {
                    s.shuffle_budget -= 1;
                    action = 2;
                }
            });
            if action == 1 {
                return Err(StoreError::Backend("injected gate read fault".to_owned()));
            }
            if action == 0 {
                return self.inner.gates_after(session, after, limit, sink).await;
            }
            if after > 0 {
                let mut prev_buf = BufferingLiveSink {
                    head: None,
                    gates: Vec::new(),
                    chunks: Vec::new(),
                    templates: Vec::new(),
                };
                if self
                    .inner
                    .gates_after(session, after.saturating_sub(1), 1, &mut prev_buf)
                    .await
                    .is_ok()
                {
                    stale_raw = prev_buf.gates.into_iter().next();
                }
            }
            let mut buf = BufferingLiveSink {
                head: None,
                gates: Vec::new(),
                chunks: Vec::new(),
                templates: Vec::new(),
            };
            let head = self
                .inner
                .gates_after(session, after, limit, &mut buf)
                .await?;
            if let Some(h) = buf.head {
                sink.head(h)?;
            }
            for (k, b) in buf.chunks {
                sink.chunk(k, &b)?;
            }
            for (d, b) in buf.templates {
                sink.template(d, &b)?;
            }
            let mut gates = buf.gates;
            if !gates.is_empty() {
                let mut inject_gap = false;
                let mut shuffle_seed = 0u64;
                self.faults.update(|s| {
                    shuffle_seed = s.rng.below(u64::MAX);
                    if !s.gap_injected && gates.len() >= 2 && (shuffle_seed & 1) == 0 {
                        s.gap_injected = true;
                        inject_gap = true;
                    }
                });
                if inject_gap {
                    gates.remove(0);
                }
                if let Some((dup_seq, dup_raw)) = gates.first().cloned() {
                    gates.push((dup_seq, dup_raw));
                }
                if let Some((stale_seq, stale_bytes)) = stale_raw {
                    gates.push((stale_seq, stale_bytes));
                }
                if gates.len() > 1 {
                    let mut r = Rng::derive(shuffle_seed, "gate_shuffle");
                    for i in (1..gates.len()).rev() {
                        let j = r.below((i + 1) as u64) as usize;
                        gates.swap(i, j);
                    }
                }
            }
            for (seq, raw) in gates {
                sink.gate(seq, &raw)?;
            }
            Ok(head)
        })
    }

    fn session_tips<'a>(
        &'a self,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<Option<Vec<(String, u64)>>, StoreError>>
    {
        self.inner.session_tips()
    }

    fn chunks<'a>(
        &'a self,
        session: &'a nanocode_gatelog::Session,
        keys: &'a [nanocode_gatelog::ChunkKey],
        sink: &'a mut dyn nanocode_gatelog::ChunkSink,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut fail = false;
            self.faults.update(|s| {
                if s.enabled && s.transient_budget > 0 && s.rng.below(10) == 0 {
                    s.transient_budget -= 1;
                    fail = true;
                }
            });
            if fail {
                return Err(StoreError::Backend("injected chunk read fault".to_owned()));
            }
            self.inner.chunks(session, keys, sink).await
        })
    }

    fn template<'a>(
        &'a self,
        digest: &'a nanocode_gatelog::Hash,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a nanocode_gatelog::Hash,
        body: &'a [u8],
    ) -> nanocode_durability_core::StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}

#[derive(Clone)]
struct SinkFaultState {
    enabled: bool,
    rng: Rng,
    pre_budget: u32,
    post_budget: u32,
}

struct FaultySqlSink {
    inner: Arc<SqlLogSink>,
    faults: nanocode_sync::Atom<SinkFaultState>,
}

impl FaultySqlSink {
    fn new(inner: Arc<SqlLogSink>, seed: u64) -> Self {
        Self {
            inner,
            faults: nanocode_sync::Atom::new(SinkFaultState {
                enabled: true,
                rng: Rng::derive(seed, "sink_faults"),
                pre_budget: 5,
                post_budget: 5,
            }),
        }
    }

    fn set_enabled(&self, enabled: bool) {
        self.faults.update(|s| s.enabled = enabled);
    }
}

impl LogSink for FaultySqlSink {
    fn cursor<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<u64, LogQueryError>> {
        self.inner.cursor(part, reader)
    }

    fn flush<'a>(
        &'a self,
        batch: &'a ProjectedBatch,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<(), LogQueryError>> {
        self.inner.flush(batch)
    }

    fn advance<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<(), LogQueryError>> {
        self.inner.advance(part, reader, pos)
    }

    fn commit<'a>(
        &'a self,
        part: Partition,
        reader: &'a str,
        pos: u64,
        batch: &'a ProjectedBatch,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            let mut mode = 0u8;
            self.faults.update(|s| {
                if !s.enabled {
                    return;
                }
                let roll = s.rng.below(100);
                if roll < 12 && s.pre_budget > 0 {
                    s.pre_budget -= 1;
                    mode = 1;
                } else if roll < 24 && s.post_budget > 0 {
                    s.post_budget -= 1;
                    mode = 2;
                }
            });
            if mode == 1 {
                return Err(LogQueryError::Store(StoreError::Backend(
                    "injected pre-commit sink fault".to_owned(),
                )));
            }
            self.inner.commit(part, reader, pos, batch).await?;
            if mode == 2 {
                return Err(LogQueryError::Store(StoreError::Backend(
                    "injected post-commit sink fault".to_owned(),
                )));
            }
            Ok(())
        })
    }
}

fn put_var(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Encodes a binary input frame matching `GateLogProjector::parse_input_frame`:
/// `var(turn_len) || turn_id || var(0) || var(0) || var(meta_len) || meta_json || val_json`.
fn encode_gate_input_frame(turn_id: &str, actor: &str, prompt: &str) -> Vec<u8> {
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

struct ExpectedGateSession {
    scope: String,
    tenant: String,
    excluded: bool,
    turns: u64,
    events: u64,
}

async fn check_gate_log_projector_dst(
    seed: u64,
    mutation: LogQueryMutation,
) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "gate_log_projector_dst");
    let notifying = Arc::new(nanocode_gatelog::NotifyingGates::new(
        nanocode_gatelog::MemoryGates::new(),
    ));
    let faulty_store = Arc::new(FaultyGateStore::new(notifying.clone(), seed));

    let live_sql: Arc<dyn Sql> =
        crate::writeset::Lite::open().map_err(|e| format!("open live sqlite: {e}"))?;
    LogIndexWriter::migrate(live_sql.as_ref())
        .await
        .map_err(|e| format!("migrate live log_query: {e}"))?;
    let live_sink_inner = Arc::new(SqlLogSink::new(live_sql.clone()));
    let faulty_sink = Arc::new(FaultySqlSink::new(live_sink_inner.clone(), seed));

    let session_count = 3 + rng.below(3) as usize;
    let batch_size = 1 + rng.below(2);
    let max_text = 4_096usize;

    let classifier = Arc::new(
        nanocode_log_query::PrefixClassifier::new(ScopeMeta::default())
            .rule("excluded-", ScopeMeta::excluded("", "thread"))
            .rule("tenant-a/", ScopeMeta::included("tenant-a", "thread")),
    );
    let mut projector = GateLogProjector::with_sink(
        faulty_store.clone(),
        faulty_sink.clone(),
        classifier.clone(),
    )
    .with_dirty(notifying.clone())
    .with_batch_size(batch_size)
    .with_max_text_bytes(max_text);

    let mut sessions = Vec::with_capacity(session_count);
    let mut writers = Vec::with_capacity(session_count);
    let mut expected_chunk_tokens: Vec<(String, String)> = Vec::new();
    let mut expected_sessions: Vec<ExpectedGateSession> = Vec::with_capacity(session_count);
    // Independent ground-truth expectations built directly from writer inputs (never GateLogProjector).
    let mut expected_turns: std::collections::BTreeMap<(String, String), (String, String, String)> =
        std::collections::BTreeMap::new();
    let mut expected_events: std::collections::BTreeMap<
        (String, String, String, String, String),
        u64,
    > = std::collections::BTreeMap::new();
    let tools = vec!["bash".to_owned(), "read".to_owned(), "grep".to_owned()];

    for s_idx in 0..session_count {
        let name = if s_idx == session_count - 1 {
            format!("excluded-gate-dst-{seed}-{s_idx}")
        } else {
            format!("tenant-a/gate-dst-{seed}-{s_idx}")
        };
        let session = nanocode_gatelog::Session::new(&name);
        let head = nanocode_gatelog::GateStore::claim(notifying.as_ref(), &session)
            .await
            .map_err(|e| format!("claim session: {e}"))?;
        let codec = if (s_idx as u64 + seed).is_multiple_of(2) {
            nanocode_gatelog::Codec::Zstd {
                level: nanocode_gatelog::Level::new(3).expect("zstd level"),
                dictionary: nanocode_gatelog::Dictionary::GATELOG_V1,
            }
        } else {
            nanocode_gatelog::Codec::Plain
        };
        let mut writer = nanocode_gatelog::Writer::new(
            session,
            nanocode_gatelog::LiveContext::new(head),
            codec,
            nanocode_gatelog::AtRisk::STANDARD,
        );
        writer
            .retable(&tools, |_, _, _| Err("unused".to_owned()))
            .map_err(|e| format!("retable: {e:?}"))?;
        sessions.push(name);
        writers.push((writer, head, 0u64));
        let excluded = s_idx == session_count - 1;
        let tenant = if excluded {
            String::new()
        } else {
            "tenant-a".to_owned()
        };
        expected_sessions.push(ExpectedGateSession {
            scope: sessions[s_idx].clone(),
            tenant,
            excluded,
            turns: 0,
            events: 0,
        });
    }

    let mut now_ms = 1_700_000_000_000_u64 + (seed % 10_000) * 1000;
    let turns_per_session = 3 + rng.below(3) as usize;
    let mut id_counter = 1u128;

    for turn_round in 0..turns_per_session {
        for s_idx in 0..session_count {
            let sess_name = sessions[s_idx].clone();
            let session = nanocode_gatelog::Session::new(&sess_name);
            let (writer, head, call_seq) = &mut writers[s_idx];
            let turn_id = format!("gt-{seed}-{s_idx}-{turn_round}");
            let tool_idx = ((rng.below(100) as usize) + turn_round) % tools.len();
            let tool_name = tools[tool_idx].clone();
            let call_id = format!("call-{s_idx}-{turn_round}");
            let prompt_text = format!("gate prompt {s_idx}-{turn_round}");
            let reply_text = format!("reply {s_idx}-{turn_round}");
            let prompt_frame = encode_gate_input_frame(&turn_id, "user", &prompt_text);

            expected_sessions[s_idx].turns += 1;
            expected_sessions[s_idx].events += 2; // tool_call + tool_result (prompt/reply live in turns)
            expected_turns.insert(
                (sess_name.clone(), turn_id.clone()),
                ("user".to_owned(), prompt_text.clone(), reply_text.clone()),
            );
            for key in [
                (
                    sess_name.clone(),
                    turn_id.clone(),
                    "tool_call".to_owned(),
                    tool_name.clone(),
                    call_id.clone(),
                ),
                (
                    sess_name.clone(),
                    turn_id.clone(),
                    "tool_result".to_owned(),
                    tool_name.clone(),
                    call_id.clone(),
                ),
            ] {
                *expected_events.entry(key).or_insert(0) += 1;
            }

            now_ms += 100;
            writer
                .value(
                    nanocode_gatelog::ValueKind::Time,
                    now_ms.to_le_bytes().to_vec(),
                )
                .map_err(|e| format!("value A: {e:?}"))?;
            id_counter += 1;
            writer
                .input(
                    nanocode_gatelog::InputClass::Prompt,
                    id_counter.to_le_bytes(),
                    &prompt_frame,
                )
                .map_err(|e| format!("input: {e:?}"))?;
            let call_a = *call_seq;
            *call_seq += 1;
            let _ = writer
                .output(
                    call_a,
                    vec![nanocode_gatelog::Block::ToolUse {
                        id: call_id.clone(),
                        tool: tool_idx as u64,
                        input: json!({ "cmd": format!("echo {turn_round}") })
                            .to_string()
                            .into_bytes(),
                    }],
                    1_000,
                    true,
                )
                .map_err(|e| format!("output A: {e:?}"))?;
            let encoded_a = writer
                .at_risk()
                .map_err(|err| format!("encode gate A failed: {err:?}"))?;
            let head_a =
                nanocode_gatelog::GateStore::append(notifying.as_ref(), &session, *head, encoded_a)
                    .await
                    .map_err(|err| format!("append gate A failed: {err:?}"))?;
            *head = head_a;
            writer
                .committed(head_a)
                .map_err(|err| format!("commit gate A failed: {err:?}"))?;

            if rng.below(3) == 0 {
                let _ = projector.drain_dirty().await;
            }
            if rng.below(4) == 0 {
                projector = GateLogProjector::with_sink(
                    faulty_store.clone(),
                    faulty_sink.clone(),
                    classifier.clone(),
                )
                .with_dirty(notifying.clone())
                .with_batch_size(batch_size)
                .with_max_text_bytes(max_text);
            }

            now_ms += 50;
            writer
                .value(
                    nanocode_gatelog::ValueKind::Time,
                    now_ms.to_le_bytes().to_vec(),
                )
                .map_err(|e| format!("value B: {e:?}"))?;
            let is_large = turn_round == 1;
            let result_bytes = if is_large {
                let marker = format!("CHUNK_MARKER_{seed}_{s_idx}_{turn_round}:");
                expected_chunk_tokens.push((sess_name.clone(), marker.clone()));
                let mut big = marker.into_bytes();
                big.resize(96 * 1024, b'Z');
                big
            } else {
                format!("small result {s_idx}-{turn_round}").into_bytes()
            };
            writer
                .result(call_a, 0, nanocode_gatelog::Status::Ok, &result_bytes)
                .map_err(|e| format!("result B: {e:?}"))?;
            let call_b = *call_seq;
            *call_seq += 1;
            let _ = writer
                .output(
                    call_b,
                    vec![nanocode_gatelog::Block::Text(reply_text)],
                    500,
                    true,
                )
                .map_err(|e| format!("output B: {e:?}"))?;
            let encoded_b = writer
                .reply(nanocode_gatelog::Outcome::Completed)
                .map_err(|err| format!("encode gate B failed: {err:?}"))?;
            let head_b =
                nanocode_gatelog::GateStore::append(notifying.as_ref(), &session, *head, encoded_b)
                    .await
                    .map_err(|err| format!("append gate B failed: {err:?}"))?;
            *head = head_b;
            writer
                .committed(head_b)
                .map_err(|err| format!("commit gate B failed: {err:?}"))?;
            writer
                .published()
                .map_err(|err| format!("publish gate B failed: {err:?}"))?;

            if turn_round == 1 && (s_idx == 0 || rng.below(2) == 0) {
                now_ms += 25;
                let summary = format!("compacted summary {s_idx} after turn {turn_round}");
                let encoded_c = writer
                    .compact(
                        [0u8; 32],
                        summary.as_bytes(),
                        Vec::new(),
                        (Vec::new(), Vec::new()),
                        &[],
                    )
                    .map_err(|err| format!("encode compact failed: {err:?}"))?;
                let head_c = nanocode_gatelog::GateStore::append(
                    notifying.as_ref(),
                    &session,
                    *head,
                    encoded_c,
                )
                .await
                .map_err(|err| format!("append compact failed: {err:?}"))?;
                *head = head_c;
                writer
                    .committed(head_c)
                    .map_err(|err| format!("commit compact failed: {err:?}"))?;
                expected_sessions[s_idx].events += 1;
                *expected_events
                    .entry((
                        sess_name.clone(),
                        String::new(),
                        "summary".to_owned(),
                        String::new(),
                        String::new(),
                    ))
                    .or_insert(0) += 1;
            }

            if rng.below(5) == 0 {
                let _ = notifying.take_dirty();
            } else if rng.below(2) == 0 {
                let _ = projector.drain_dirty().await;
            }
            if rng.below(3) == 0 {
                projector = GateLogProjector::with_sink(
                    faulty_store.clone(),
                    faulty_sink.clone(),
                    classifier.clone(),
                )
                .with_dirty(notifying.clone())
                .with_batch_size(batch_size)
                .with_max_text_bytes(max_text);
            }
        }
    }

    faulty_store.set_enabled(false);
    faulty_sink.set_enabled(false);
    let recovery = GateLogProjector::with_sink(
        faulty_store.clone(),
        faulty_sink.clone(),
        classifier.clone(),
    )
    .with_batch_size(batch_size)
    .with_max_text_bytes(max_text);

    recovery
        .reconcile_all()
        .await
        .map_err(|err| format!("reconcile_all failed: {err}"))?;

    let ref_sql: Arc<dyn Sql> =
        crate::writeset::Lite::open().map_err(|e| format!("open ref sqlite: {e}"))?;
    LogIndexWriter::migrate(ref_sql.as_ref())
        .await
        .map_err(|e| format!("migrate ref log_query: {e}"))?;
    let prev_gate_mut = to_gate_mutation(mutation);
    gate_sim::set_mutation(GateMutation::None);
    let ref_sink = Arc::new(SqlLogSink::new(ref_sql.clone()));
    let oracle = GateLogProjector::with_sink(notifying.clone(), ref_sink, classifier.clone())
        .with_batch_size(2048)
        .with_max_text_bytes(max_text);
    let oracle_res = oracle.reconcile_all().await;
    gate_sim::set_mutation(prev_gate_mut);
    oracle_res.map_err(|err| format!("oracle backfill failed: {err}"))?;

    let tables = [
        (
            "scopes",
            "SELECT scope, tenant, kind, CAST(excluded AS TEXT), CAST(updated_at_ms AS TEXT) FROM nanocode_log_scopes ORDER BY scope",
        ),
        (
            "sessions",
            "SELECT scope, tenant, kind, CAST(excluded AS TEXT), CAST(turn_count AS TEXT), CAST(event_count AS TEXT), CAST(first_at_ms AS TEXT), CAST(updated_at_ms AS TEXT) FROM nanocode_log_sessions ORDER BY scope",
        ),
        (
            "turns",
            "SELECT scope, turn_id, tenant, scope_kind, CAST(excluded AS TEXT), CAST(seq AS TEXT), status, outcome, actor, prompt, response, CAST(started_at_ms AS TEXT), CAST(ended_at_ms AS TEXT) FROM nanocode_log_turns ORDER BY scope, turn_id",
        ),
        (
            "events",
            "SELECT scope, CAST(seq AS TEXT), CAST(ordinal AS TEXT), turn_id, kind, tool, call_id, status, text, payload, CAST(at_ms AS TEXT) FROM nanocode_log_events ORDER BY scope, seq, ordinal",
        ),
    ];

    let mut gate_digest = FNV_OFFSET;
    for (label, sql) in tables {
        let live_rows = dump_sql_rows(live_sql.as_ref(), sql).await?;
        let ref_rows = dump_sql_rows(ref_sql.as_ref(), sql).await?;
        if live_rows != ref_rows {
            let diff_idx = live_rows
                .iter()
                .zip(ref_rows.iter())
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| live_rows.len().min(ref_rows.len()));
            return Err(format!(
                "gate_projector_parity: table {label} diverged at row {diff_idx} (live={} rows, ref={} rows)",
                live_rows.len(),
                ref_rows.len()
            ));
        }
        gate_digest = fnv(gate_digest, label.as_bytes());
        gate_digest = fnv(gate_digest, &(live_rows.len() as u64).to_le_bytes());
        for row in &live_rows {
            for col in row {
                gate_digest = fnv(gate_digest, &(col.len() as u64).to_le_bytes());
                gate_digest = fnv(gate_digest, col.as_bytes());
            }
        }
    }

    // Independent ground-truth verification against ExpectedGateSession / expected_turns /
    // expected_events so bugs shared by both live and oracle GateLogProjector instances
    // (such as dropped or duplicated events or broken input-frame parsing) cannot slip past.
    let session_rows = dump_sql_rows(
        live_sql.as_ref(),
        "SELECT scope, tenant, CAST(excluded AS TEXT), CAST(turn_count AS TEXT), CAST(event_count AS TEXT) FROM nanocode_log_sessions ORDER BY scope",
    )
    .await?;
    if session_rows.len() != expected_sessions.len() {
        return Err(format!(
            "gate_projector_truth: expected {} sessions, got {}",
            expected_sessions.len(),
            session_rows.len()
        ));
    }
    let mut expected_sessions_sorted: Vec<&ExpectedGateSession> =
        expected_sessions.iter().collect();
    expected_sessions_sorted.sort_by(|a, b| a.scope.cmp(&b.scope));
    for (row, exp) in session_rows.iter().zip(expected_sessions_sorted.iter()) {
        let exp_row = vec![
            exp.scope.clone(),
            exp.tenant.clone(),
            if exp.excluded { "1" } else { "0" }.to_owned(),
            exp.turns.to_string(),
            exp.events.to_string(),
        ];
        if *row != exp_row {
            return Err(format!(
                "gate_projector_truth: session {} mismatch: got {row:?}, expected {exp_row:?}",
                exp.scope
            ));
        }
    }

    let turn_rows = dump_sql_rows(
        live_sql.as_ref(),
        "SELECT scope, turn_id, actor, prompt, response, outcome FROM nanocode_log_turns ORDER BY scope, turn_id",
    )
    .await?;
    if turn_rows.len() != expected_turns.len() {
        return Err(format!(
            "gate_projector_truth: expected {} turns, got {}",
            expected_turns.len(),
            turn_rows.len()
        ));
    }
    for (row, ((exp_scope, exp_turn_id), (exp_actor, exp_prompt, exp_reply))) in
        turn_rows.iter().zip(expected_turns.iter())
    {
        let exp_row = vec![
            exp_scope.clone(),
            exp_turn_id.clone(),
            exp_actor.clone(),
            exp_prompt.clone(),
            exp_reply.clone(),
            "completed".to_owned(),
        ];
        if *row != exp_row {
            return Err(format!(
                "gate_projector_truth: turn ({exp_scope}, {exp_turn_id}) mismatch: got {row:?}, expected {exp_row:?}"
            ));
        }
    }

    let event_rows = dump_sql_rows(
        live_sql.as_ref(),
        "SELECT scope, turn_id, kind, tool, call_id FROM nanocode_log_events ORDER BY scope, seq, ordinal",
    )
    .await?;
    let mut actual_event_counts: std::collections::BTreeMap<
        (String, String, String, String, String),
        u64,
    > = std::collections::BTreeMap::new();
    for row in &event_rows {
        if row.len() != 5 {
            return Err(format!(
                "gate_projector_truth: unexpected event column count: {row:?}"
            ));
        }
        let key = (
            row[0].clone(),
            row[1].clone(),
            row[2].clone(),
            row[3].clone(),
            row[4].clone(),
        );
        *actual_event_counts.entry(key).or_insert(0) += 1;
    }
    if actual_event_counts != expected_events {
        let extra: Vec<_> = actual_event_counts
            .iter()
            .filter(|(k, v)| expected_events.get(*k) != Some(*v))
            .take(3)
            .collect();
        let missing: Vec<_> = expected_events
            .iter()
            .filter(|(k, v)| actual_event_counts.get(*k) != Some(*v))
            .take(3)
            .collect();
        return Err(format!(
            "gate_projector_truth: event multiset mismatch: got {} rows ({} distinct), expected {} distinct extra={extra:?} missing={missing:?}",
            event_rows.len(),
            actual_event_counts.len(),
            expected_events.len()
        ));
    }

    let non_empty_payload = query_scalar_u64(
        live_sql.as_ref(),
        "SELECT CAST(COUNT(*) AS TEXT) FROM nanocode_log_events WHERE payload <> ''",
        &[],
    )
    .await?;
    if non_empty_payload != 0 {
        return Err(format!(
            "gate_projector: expected 0 non-empty payloads, got {non_empty_payload}"
        ));
    }

    let max_text_s = max_text.to_string();
    let oversized_text = query_scalar_u64(
        live_sql.as_ref(),
        "SELECT CAST(COUNT(*) AS TEXT) FROM nanocode_log_events WHERE LENGTH(CAST(text AS BLOB)) > CAST(?1 AS INTEGER)",
        &[max_text_s.as_str()],
    )
    .await?;
    if oversized_text != 0 {
        return Err(format!(
            "gate_projector: expected 0 oversized event texts, got {oversized_text}"
        ));
    }

    for (scope, marker) in &expected_chunk_tokens {
        let pat = format!("{marker}%");
        let found = query_scalar_u64(
            live_sql.as_ref(),
            "SELECT CAST(COUNT(*) AS TEXT) FROM nanocode_log_events WHERE scope = ?1 AND kind = 'tool_result' AND text LIKE ?2",
            &[scope.as_str(), pat.as_str()],
        )
        .await?;
        if found != 1 {
            return Err(format!(
                "gate_projector_chunks: expected decompressed chunk prefix {marker} in {scope}, got {found}"
            ));
        }
    }

    let first_scope = &sessions[0];
    recovery
        .catch_up(Some(first_scope.as_str()))
        .await
        .map_err(|err| format!("gate_projector catch_up barrier failed: {err}"))?;
    Ok(gate_digest)
}

async fn query_scalar_u64(
    sql: &dyn Sql,
    query: &'static str,
    params: &[&str],
) -> Result<u64, String> {
    let stmt = SqlStatement {
        sql: query,
        params: params.to_vec(),
    };
    let res = sql
        .transaction("sim_gate_scalar", &[stmt])
        .await
        .map_err(|err| format!("sim_gate_scalar query failed: {err}"))?;
    let raw = res
        .first()
        .and_then(|rows| rows.first())
        .and_then(|cols| cols.first())
        .and_then(|v| v.as_deref())
        .ok_or_else(|| "sim_gate_scalar returned no scalar cell".to_owned())?;
    raw.parse::<u64>()
        .map_err(|err| format!("sim_gate_scalar parse {raw:?}: {err}"))
}

async fn dump_sql_rows(sql: &dyn Sql, query: &'static str) -> Result<Vec<Vec<String>>, String> {
    let stmt = SqlStatement {
        sql: query,
        params: Vec::new(),
    };
    let res = sql
        .transaction("sim_gate_dump", &[stmt])
        .await
        .map_err(|err| format!("sim_gate_dump query failed: {err}"))?;
    Ok(res
        .into_iter()
        .next()
        .unwrap_or_default()
        .into_iter()
        .map(|cols| cols.into_iter().map(|c| c.unwrap_or_default()).collect())
        .collect())
}
pub fn run_seed(seed: u64, mutation: LogQueryMutation) -> LogQueryOutcome {
    std::panic::catch_unwind(|| simulate(seed, mutation)).unwrap_or_else(|panic| {
        log_sim::set_mutation(LogQueryMutation::None);
        gate_sim::set_mutation(GateMutation::None);
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default();
        LogQueryOutcome {
            digest: 0,
            wrong: Some(format!("panic: {message}")),
            stats: LogQueryStats::default(),
            shape: String::new(),
        }
    })
}

pub fn judge(
    seed: u64,
    mutation: LogQueryMutation,
    twice: bool,
    verbose: bool,
    totals: &mut LogQueryStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} {} stats={:?}",
            first.digest, first.shape, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = run_seed(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: LogQueryMutation) -> String {
    let mut command = format!("nanocode-sim --scenario log_query --seed {seed}");
    if mutation != LogQueryMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: LogQueryMutation,
    totals: &LogQueryStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=log_query mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        LogQueryMutation::None if failed == 0 => ExitCode::SUCCESS,
        LogQueryMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
