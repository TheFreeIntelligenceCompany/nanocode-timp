use std::{sync::Arc, time::Duration};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Tools,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_gatelog::{GateStore, INLINE_MAX, MemoryGates, SqlGates, WHOLE_MAX};
use nanocode_log_query::{PrefixClassifier, QueryBounds, ReadOnlySql, ScopeMeta, SessionSetup};
use nanocode_log_query_runtime::{GateLogIndex, GateSessions};
use nanocode_sync::{Atom, block_on};
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended},
    rng::{FNV_OFFSET, Rng, fnv},
    steercarry::{epoch, event_stream},
};

const BASE_URL: &str = "http://model.sim/v1";
const MODEL: &str = "claude-haiku-5-5";
const TOOLS: [&str; 5] = [
    "ledger_scan",
    "ledger_write",
    "ledger_read",
    "ledger_blob",
    "ledger_page",
];
const PROMPT: &str = "LQPROMPT";
const REPLY: &str = "LQREPLY";
const ROW: &str = "LQROW";
const SESSIONS: [(&str, &str, bool); 3] = [
    ("0190f5a2-7c1e-7000-8000-00000010a001", "acme", false),
    ("0190f5a2-7c1e-7000-8000-00000010a002", "globex", false),
    ("0190f5a2-7c1e-7000-8000-00000010a003", "acme", true),
];

type Store = Arc<dyn GateStore + Send + Sync>;

#[derive(Clone, Copy, Debug)]
enum Backend {
    Memory,
    Shard,
    Log,
    Sqlite,
}

impl Backend {
    const ALL: [Self; 4] = [Self::Memory, Self::Shard, Self::Log, Self::Sqlite];

    const fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Shard => "do_shard",
            Self::Log => "pg_log",
            Self::Sqlite => "sqlite_sole",
        }
    }
}

struct TempSqliteDir(std::path::PathBuf);

impl Drop for TempSqliteDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn open(backend: Backend) -> Result<Store, String> {
    Ok(match backend {
        Backend::Memory => Arc::new(MemoryGates::new()),
        Backend::Shard => crate::formats::shard_gates().await?,
        Backend::Log => crate::formats::log_gates().await?,
        Backend::Sqlite => Arc::new(
            SqlGates::sole(crate::writeset::Lite::open()?)
                .await
                .map_err(|error| format!("sole sqlite gates: {error}"))?,
        ),
    })
}

async fn check_native_sqlite_worker(seed: u64) -> Result<u64, String> {
    let dir = std::env::temp_dir().join(format!(
        "nanocode-sim-loggates-native-{}-{seed}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|error| format!("sqlite dir: {error}"))?;
    let _guard = TempSqliteDir(dir.clone());
    let path = dir.join("gates.sqlite");
    let sqlite = nanocode_store_sqlite::Sqlite::open(
        &path,
        nanocode_store_sqlite::Synchronous::Full,
    )
    .map_err(|error| format!("open native sqlite: {error}"))?;
    let store: Store = Arc::new(
        SqlGates::sole(Arc::new(sqlite))
            .await
            .map_err(|error| format!("native sole sqlite gates: {error}"))?,
    );
    let sid = "0190f5a2-7c1e-7000-8000-00000010b001";
    let policy = nanocode_gates::Policy {
        codec: nanocode_gatelog::Codec::Plain,
        at_risk: nanocode_gatelog::AtRisk { max: None },
        seen: nanocode_gates::Window::Turns(1),
        thinking: nanocode_gatelog::ThinkingRetention::Session,
    };
    let mut gate_session = nanocode_gates::GateSession::open(
        Arc::clone(&store) as Arc<dyn GateStore>,
        nanocode_gatelog::Session::new(sid),
        policy,
    )
    .await
    .map_err(|error| format!("open gate session: {error:?}"))?;
    let template = json!({
        "rendering": {
            "request": {
                "model": MODEL,
                "max_tokens": 1024,
                "messages": [],
                "tools": [
                    {"name": "ledger_scan", "input_schema": {"type": "object", "properties": {"ledger_scan_arg": {"type": "string"}}, "required": ["ledger_scan_arg"]}},
                    {"name": "ledger_write", "input_schema": {"type": "object", "properties": {"ledger_write_arg": {"type": "string"}}, "required": ["ledger_write_arg"]}}
                ]
            }
        }
    });
    let template_bytes = template.to_string().into_bytes();
    let digest = nanocode_gatelog::hash(&template_bytes);
    gate_session
        .template(digest, &template_bytes)
        .await
        .map_err(|error| format!("template: {error:?}"))?;

    async fn write_turn(
        gs: &mut nanocode_gates::GateSession,
        seed: u64,
        idx: u64,
        tool: u64,
        input: &[u8],
    ) -> Result<(), String> {
        let turn_id = format!("native-turn-{seed}-{idx}");
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&seed.to_le_bytes());
        id[8..].copy_from_slice(&idx.to_le_bytes());
        let framed = serde_json::to_vec(&json!({
            "turn": turn_id,
            "kind": "prompt",
            "value": {"instruction": format!("native prompt {seed} {idx}")},
            "metadata": {"actor": "native-worker"},
            "hand": null,
            "first": null
        }))
        .map_err(|error| format!("frame input: {error}"))?;
        let _ = gs
            .input(nanocode_gatelog::InputClass::Prompt, id, &framed)
            .map_err(|error| format!("input: {error:?}"))?;
        gs.value(
            nanocode_gatelog::ValueKind::Time,
            (1_764_700_000_000_u64 + idx * 1000).to_le_bytes().to_vec(),
        )
        .map_err(|error| format!("time: {error:?}"))?;
        gs.value(nanocode_gatelog::ValueKind::Route, MODEL.as_bytes().to_vec())
            .map_err(|error| format!("route: {error:?}"))?;
        let _ = gs
            .output(
                idx * 2 + 1,
                vec![nanocode_gatelog::Block::ToolUse {
                    id: format!("toolu_nat_{idx}"),
                    tool,
                    input: input.to_vec(),
                }],
                10,
                true,
            )
            .await
            .map_err(|error| format!("output1: {error:?}"))?;
        gs.result(
            idx * 2 + 1,
            0,
            nanocode_gatelog::Status::Ok,
            format!("{ROW} native_res_{seed}_{idx}").as_bytes(),
        )
        .map_err(|error| format!("result: {error:?}"))?;
        let _ = gs
            .output(
                idx * 2 + 2,
                vec![nanocode_gatelog::Block::Text(format!("native reply {seed} {idx}"))],
                10,
                true,
            )
            .await
            .map_err(|error| format!("output2: {error:?}"))?;
        let _ = gs
            .reply(nanocode_gatelog::Outcome::Completed)
            .await
            .map_err(|error| format!("reply: {error:?}"))?;
        gs.published()
            .map_err(|error| format!("published: {error:?}"))?;
        Ok(())
    }

    let scan = br#"{"ledger_scan_arg":"k"}"#;
    write_turn(&mut gate_session, seed, 0, 0, scan).await?;
    let sessions: Arc<dyn GateSessions> = Arc::new(vec![sid.to_owned()]);
    let cold = GateLogIndex::new(Arc::clone(&store), sessions);
    let r1 = cold.refresh().await.map_err(|error| format!("refresh 1: {error}"))?;
    if r1.folded != 1 {
        return Err(format!("native sqlite refresh 1 folded {}, not 1", r1.folded));
    }
    let all = SessionSetup::default();
    let calls = query(
        &cold,
        &all,
        "SELECT tool, call_id FROM nanocode_log_events WHERE kind = 'tool_call'",
    )
    .await?;
    if calls != vec![vec!["ledger_scan".to_owned(), "toolu_nat_0".to_owned()]] {
        return Err(format!("native sqlite cold tool calls: {calls:?}"));
    }
    write_turn(&mut gate_session, seed, 1, 0, scan).await?;
    let r2 = cold.refresh().await.map_err(|error| format!("refresh 2: {error}"))?;
    if r2.folded != 1 {
        return Err(format!("native sqlite refresh 2 folded {}, not 1", r2.folded));
    }
    let r3 = cold.refresh().await.map_err(|error| format!("refresh 3: {error}"))?;
    if r3.folded != 0 {
        return Err(format!("native sqlite unchanged refresh folded {}", r3.folded));
    }
    let cnt = query(&cold, &all, "SELECT COUNT(*) FROM nanocode_log_turns").await?;
    if cnt != vec![vec!["2".to_owned()]] {
        return Err(format!("native sqlite turn count: {cnt:?}"));
    }
    let grep = query(
        &cold,
        &all,
        &format!("SELECT turn_id FROM nanocode_log_grep_events('native_res_{seed}_1', '', '', 10)"),
    )
    .await?;
    if grep.len() != 1 {
        return Err(format!("native sqlite grep: {grep:?}"));
    }
    let shared = "0190f5a2-7c1e-7000-8000-00000010b002";
    let mut overlapping = nanocode_gates::GateSession::open(
        Arc::clone(&store) as Arc<dyn GateStore>,
        nanocode_gatelog::Session::new(shared),
        policy,
    )
    .await
    .map_err(|error| format!("open overlapping session: {error:?}"))?;
    let keyed = |name: &str, key: &str| {
        json!({"name": name, "input_schema": {"type": "object", "properties": {key: {"type": "string"}}, "required": [key]}})
    };
    let template = json!({
        "rendering": {
            "request": {
                "model": MODEL,
                "max_tokens": 1024,
                "messages": [],
                "tools": [keyed("alpha", "path"), keyed("beta", "query"), keyed("gamma", "path"), keyed("delta", "query")]
            }
        }
    });
    let template_bytes = template.to_string().into_bytes();
    overlapping
        .template(nanocode_gatelog::hash(&template_bytes), &template_bytes)
        .await
        .map_err(|error| format!("overlapping template: {error:?}"))?;
    write_turn(&mut overlapping, seed, 0, 2, br#"{"path":"x"}"#).await?;
    let pair: Arc<dyn GateSessions> = Arc::new(vec![shared.to_owned()]);
    let tools_of = |index: GateLogIndex| async move {
        query(
            &index,
            &SessionSetup::default(),
            "SELECT tool FROM nanocode_log_events WHERE kind = 'tool_call'",
        )
        .await
    };
    let named = tools_of(GateLogIndex::new(Arc::clone(&store), Arc::clone(&pair))).await?;
    if named != vec![vec!["#2".to_owned()]] {
        return Err(format!(
            "a tool use that alpha and gamma both admit folded as {named:?}, not #2"
        ));
    }
    write_turn(&mut overlapping, seed, 1, 3, br#"{"query":"y"}"#).await?;
    write_turn(&mut overlapping, seed, 2, 0, br#"{"path":"z"}"#).await?;
    let named = tools_of(GateLogIndex::new(Arc::clone(&store), pair)).await?;
    let expected: Vec<Vec<String>> = ["gamma", "delta", "alpha"]
        .iter()
        .map(|name| vec![(*name).to_owned()])
        .collect();
    let mut sorted = named.clone();
    sorted.sort();
    let mut wanted = expected;
    wanted.sort();
    if sorted != wanted {
        return Err(format!(
            "tool uses at writer indexes 2, 3 and 0 under a four-tool template folded as {named:?}"
        ));
    }
    Ok(fnv(FNV_OFFSET, &2_u64.to_le_bytes()))
}

struct Wire {
    calls: Atom<u64>,
    tool: usize,
    reply: String,
}

impl HttpTransport for Wire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            drop(request);
            let call = self.calls.update(|calls| {
                *calls += 1;
                *calls
            });
            let (block, delta, stop) = if call % 2 == 1 {
                let key = format!("{}_arg", TOOLS[self.tool]);
                let input = json!({ key.clone(): "v" });
                let partial = input.to_string();
                (
                    json!({"type": "tool_use", "id": format!("toolu_lq{call}"), "name": TOOLS[self.tool], "input": input}),
                    json!({"type": "input_json_delta", "partial_json": partial}),
                    "tool_use",
                )
            } else {
                (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": format!("{} {}", self.reply, call / 2)}),
                    "end_turn",
                )
            };
            let sse = crate::server::events(MODEL, "lq", &block, Some(delta), stop);
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct Ledger;

impl nanocode::FunctionHandler for Ledger {
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let row = match name {
            "ledger_blob" => format!("{ROW} {name} {}", "b".repeat(2 * INLINE_MAX)),
            "ledger_page" => format!("{ROW} {name} {}", "p".repeat(WHOLE_MAX + INLINE_MAX)),
            _ => format!("{ROW} {name} {}", context.call_id()),
        };
        Box::pin(async move { Ok(Value::String(row)) })
    }
}

struct Effects(EffectClass);

impl nanocode_gates::Tools for Effects {
    fn effect(&self, _tool: &str) -> EffectClass {
        self.0
    }
}

fn runtime(
    store: &Store,
    wire: Arc<Wire>,
    effect: EffectClass,
) -> Result<(Nanocode, Arc<nanocode_gates::GateFacts>), String> {
    let facts = Arc::new(nanocode_gates::GateFacts::new(nanocode_gates::GateConfig {
        store: Arc::clone(store),
        policy: nanocode_gates::Policy {
            codec: nanocode_gatelog::Codec::Plain,
            at_risk: nanocode_gatelog::AtRisk { max: None },
            seen: nanocode_gates::Window::Turns(1),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(Effects(effect)),
        workspace: None,
    }));
    let claude = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(SharedWire(wire));
    let mut tools = Tools::builder().without_defaults();
    for name in TOOLS {
        let key = format!("{name}_arg");
        tools = tools.tool(nanocode::FunctionTool::new(
            name,
            "Read one ledger row",
            json!({"type": "object", "properties": { key.clone(): {"type": "string"} }, "required": [key]}),
            Arc::new(Ledger),
        ));
    }
    Nanocode::builder()
        .runner_management(false)
        .tools(tools.build().map_err(|error| format!("tools: {error}"))?)
        .gates(Arc::clone(&facts))
        .claude(nanocode::ClaudeHarness::new(claude).direct_tools_for(|_| true))
        .build()
        .map(|runtime| (runtime, facts))
        .map_err(|error| format!("runtime build: {error}"))
}

#[derive(Default)]
struct Bound(Atom<std::collections::BTreeMap<String, Arc<nanocode_gates::GateFacts>>>);

impl nanocode_log_query_runtime::GateExtracts for Bound {
    fn extract(&self, session: &str) -> Option<Arc<dyn nanocode_gates::Extract>> {
        self.0
            .read(|bound| bound.get(session).and_then(|facts| facts.bound(session)))
    }
}

struct SharedWire(Arc<Wire>);

impl HttpTransport for SharedWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        self.0.post(request)
    }
}

fn prompt(seed: u64, session: usize, turn: u64) -> String {
    format!("{PROMPT}{seed}x{session}x{turn} look at the ledger")
}

fn reply(seed: u64, session: usize) -> String {
    format!("{REPLY}{seed}x{session}")
}

async fn turns(
    store: &Store,
    seed: u64,
    effect: EffectClass,
    plan: &[(usize, u64)],
    wires: &[Arc<Wire>],
    bound: &Bound,
) -> Result<(), String> {
    for &(session, count) in plan {
        let (runtime, facts) = runtime(store, Arc::clone(&wires[session]), effect)?;
        bound
            .0
            .update(|bound| bound.insert(SESSIONS[session].0.to_owned(), Arc::clone(&facts)));
        let (agent, events) = runtime
            .spawn()
            .session_id(SESSIONS[session].0)
            .backend::<nanocode::Claude>()
            .model(nanocode::ClaudeModel::Haiku55)
            .build()
            .await
            .map_err(|error| format!("spawn: {error}"))?;
        drop(events);
        let done = *wires[session].calls.get() / 2;
        for turn in done..done + count {
            agent
                .prompt(
                    PromptRequest::new(prompt(seed, session, turn))
                        .request_id(format!("lq-{session}-{turn}")),
                )
                .await
                .map_err(|error| format!("prompt {session}/{turn}: {error}"))?
                .result()
                .await
                .map_err(|error| format!("turn {session}/{turn}: {error}"))?;
        }
    }
    Ok(())
}

struct Expected {
    turns: Vec<u64>,
}

fn classifier() -> PrefixClassifier {
    let mut classifier = PrefixClassifier::new(ScopeMeta::included("acme", "thread"));
    for (id, tenant, excluded) in SESSIONS {
        let meta = if excluded {
            ScopeMeta::excluded(tenant, "assistant")
        } else {
            ScopeMeta::included(tenant, "thread")
        };
        classifier = classifier.rule(id, meta);
    }
    classifier
}

async fn query(
    index: &dyn ReadOnlySql,
    setup: &SessionSetup,
    sql: &str,
) -> Result<Vec<Vec<String>>, String> {
    let result = index
        .query(setup, QueryBounds::default(), sql, &[])
        .await
        .map_err(|error| format!("{sql}: {error}"))?;
    Ok(result
        .rows
        .into_iter()
        .map(|row| row.into_iter().map(Option::unwrap_or_default).collect())
        .collect())
}

async fn judged(
    index: &dyn ReadOnlySql,
    tools: &[usize],
    seed: u64,
    expected: &Expected,
    digest: &mut u64,
) -> Result<(), String> {
    let all = SessionSetup::default();
    let rows = query(
        index,
        &all,
        "SELECT scope, turn_id, prompt, response, status, outcome FROM nanocode_log_turns",
    )
    .await?;
    for (session, (id, _, excluded)) in SESSIONS.iter().enumerate() {
        let mine: Vec<&Vec<String>> = rows.iter().filter(|row| row[0] == *id).collect();
        if *excluded {
            if !mine.is_empty() {
                return Err(format!("excluded session {id} shows {} turns", mine.len()));
            }
            continue;
        }
        let want = expected.turns[session];
        if mine.len() as u64 != want {
            return Err(format!(
                "session {id} shows {} turns, not {want}",
                mine.len()
            ));
        }
        for turn in 0..want {
            let text = prompt(seed, session, turn);
            let Some(row) = mine.iter().find(|row| row[2] == text) else {
                let events = query(
                    index,
                    &all,
                    "SELECT kind, status, text, payload FROM nanocode_log_events",
                )
                .await?;
                return Err(format!(
                    "session {id} has no turn prompted {text:?} in {mine:?} events {events:?}"
                ));
            };
            if !row[3].contains(&reply(seed, session))
                || row[4] != "finished"
                || row[5] != "completed"
            {
                return Err(format!("session {id} turn {turn} folded as {row:?}"));
            }
        }
        for row in &mine {
            *digest = fnv(*digest, row.join("|").as_bytes());
        }
    }
    let visible: u64 = SESSIONS
        .iter()
        .zip(&expected.turns)
        .filter(|((_, _, excluded), _)| !excluded)
        .map(|(_, turns)| *turns)
        .sum();
    let calls = query(
        index,
        &all,
        "SELECT scope, tool, call_id FROM nanocode_log_events WHERE kind = 'tool_call'",
    )
    .await?;
    let results = query(
        index,
        &all,
        "SELECT scope, call_id, text FROM nanocode_log_events WHERE kind = 'tool_result'",
    )
    .await?;
    if calls.len() as u64 != visible || results.len() as u64 != visible {
        return Err(format!(
            "{} tool calls and {} results for {visible} visible turns",
            calls.len(),
            results.len()
        ));
    }
    for call in &calls {
        let session = SESSIONS
            .iter()
            .position(|(id, _, _)| *id == call[0])
            .unwrap_or(0);
        if call[1] != TOOLS[tools[session]] {
            return Err(format!("a tool call folded with tool {:?}", call[1]));
        }
        let Some(result) = results
            .iter()
            .find(|result| result[0] == call[0] && result[1] == call[2])
        else {
            return Err(format!("tool call {} has no result", call[2]));
        };
        let row = match call[1].as_str() {
            "ledger_blob" | "ledger_page" => format!("{ROW} {} ", call[1]),
            _ => format!("{ROW} {} {}", call[1], call[2]),
        };
        if !result[2].contains(&row) {
            return Err(format!("tool result {:?} misses its row", result));
        }
    }
    let found = query(
        index,
        &all,
        &format!(
            "SELECT scope, kind, snippet FROM nanocode_log_search_events('{ROW}', '', '', 200)"
        ),
    )
    .await?;
    if found.iter().filter(|row| row[1] == "tool_result").count() as u64 != visible {
        return Err(format!("search for {ROW} found {} results", found.len()));
    }
    let grep = query(
        index,
        &all,
        &format!(
            "SELECT scope, kind, snippet FROM nanocode_log_grep_events('{}', '', '', 200)",
            reply(seed, 1)
        ),
    )
    .await?;
    if grep.is_empty() && expected.turns[1] > 0 {
        return Err("grep found no globex reply".to_owned());
    }
    let globex = SessionSetup::default().with_setting("nanocode.tenant", "globex");
    let scoped = query(index, &globex, "SELECT scope FROM nanocode_log_turns").await?;
    if scoped.iter().any(|row| row[0] != SESSIONS[1].0) || scoped.len() as u64 != expected.turns[1]
    {
        return Err(format!("the globex tenant sees {scoped:?}"));
    }
    let counted = query(
        index,
        &all,
        "SELECT COUNT(*) FROM nanocode_log_events WHERE kind = 'tool_result'",
    )
    .await?;
    if counted != [vec![visible.to_string()]] {
        return Err(format!("COUNT(*) of tool results is {counted:?}, not {visible}"));
    }
    let sessions = query(index, &all, "SELECT scope, turn_count FROM nanocode_log_sessions").await?;
    let scopes = query(index, &all, "SELECT scope FROM nanocode_log_scopes").await?;
    let shown = SESSIONS.iter().filter(|(_, _, excluded)| !excluded).count();
    if sessions.len() != shown || scopes.len() != shown {
        return Err(format!("{} session rows and {} scope rows for {shown} visible sessions", sessions.len(), scopes.len()));
    }
    for row in &sessions {
        let session = SESSIONS.iter().position(|(id, _, _)| *id == row[0]).unwrap_or(0);
        if row[1] != expected.turns[session].to_string() {
            return Err(format!("session row {row:?} counts other than {} turns", expected.turns[session]));
        }
    }
    let latest = query(
        index,
        &all,
        "SELECT turn_id, started_at_ms FROM nanocode_log_turns ORDER BY started_at_ms DESC LIMIT 1",
    )
    .await?;
    if latest.len() != 1 {
        return Err(format!("ORDER BY with LIMIT 1 answered {latest:?}"));
    }
    let newest = query(
        index,
        &all,
        &format!(
            "SELECT turn_id FROM nanocode_log_turns WHERE scope = '{}' ORDER BY started_at_ms DESC LIMIT 1",
            SESSIONS[0].0
        ),
    )
    .await?;
    let last = format!("lq-0-{}", expected.turns[0] - 1);
    if newest != vec![vec![last.clone()]] {
        return Err(format!(
            "the newest turn by started_at_ms answered {newest:?}, not {last}"
        ));
    }
    *digest = fnv(*digest, &(calls.len() as u64).to_le_bytes());
    Ok(())
}

fn phase(
    seed: u64,
    clock: &Arc<Clock>,
    label: &str,
    work: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    match epoch(seed, clock, label, work) {
        (Ended::Finished, Some(result)) => result.map_err(|error| format!("{label}: {error}")),
        (ended, _) => Err(format!("{label}: the runtime ended {ended:?}")),
    }
}

pub fn check(seed: u64) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "log_query_gates");
    let backend = Backend::ALL[usize::try_from(rng.below(Backend::ALL.len() as u64)).unwrap_or(0)];
    let effect = if rng.below(2) == 0 {
        EffectClass::External
    } else {
        EffectClass::None
    };
    let label = format!("log_query over {} gates ({effect:?})", backend.name());
    let failed = |error: String| format!("{label}: {error}");
    if nanocode_log_query::sim::mutated(nanocode_log_query::sim::Mutation::ExistingRefused) {
        nanocode_durability::sim::mutate(nanocode_durability::sim::Mutation::ExistingRefused);
    }
    let checked = checked(seed, backend, effect, &label, &failed, &mut rng);
    nanocode_durability::sim::mutate(nanocode_durability::sim::Mutation::None);
    checked
}

fn checked(
    seed: u64,
    backend: Backend,
    effect: EffectClass,
    label: &str,
    failed: &dyn Fn(String) -> String,
    rng: &mut Rng,
) -> Result<u64, String> {
    let store = block_on(open(backend)).map_err(failed)?;
    let wires: Vec<Arc<Wire>> = (0..SESSIONS.len())
        .map(|session| {
            Arc::new(Wire {
                calls: Atom::new(0),
                tool: usize::try_from(rng.below(TOOLS.len() as u64)).unwrap_or(0),
                reply: reply(seed, session),
            })
        })
        .collect();
    let tools: Vec<usize> = wires.iter().map(|wire| wire.tool).collect();
    let mut expected = Expected {
        turns: vec![0; SESSIONS.len()],
    };
    let mut plan = Vec::new();
    for (session, turns) in expected.turns.iter_mut().enumerate() {
        let count = rng.range(1, 3);
        *turns = count;
        plan.push((session, count));
    }
    let bound = Arc::new(Bound::default());
    let ids: Vec<String> = SESSIONS.iter().map(|(id, _, _)| (*id).to_owned()).collect();
    let sessions: Arc<dyn GateSessions> = Arc::new(ids);
    let index = GateLogIndex::new(Arc::clone(&store), Arc::clone(&sessions))
        .with_classifier(Arc::new(classifier()))
        .with_extracts(Arc::clone(&bound) as Arc<dyn nanocode_log_query_runtime::GateExtracts>);
    let cold = GateLogIndex::new(Arc::clone(&store), sessions)
        .with_classifier(Arc::new(classifier()));
    let clock = &Clock::new();
    crate::host::enter(seed, clock);
    let mut digest = FNV_OFFSET;
    phase(
        seed,
        clock,
        &label,
        turns(&store, seed, effect, &plan, &wires, &bound),
    )?;
    block_on(judged(&index, &tools, seed, &expected, &mut digest))
        .map_err(|error| failed(format!("first: {error}")))?;
    phase(
        seed,
        clock,
        &label,
        turns(&store, seed, effect, &[(0, 1)], &wires, &bound),
    )?;
    expected.turns[0] += 1;
    block_on(judged(&index, &tools, seed, &expected, &mut digest))
        .map_err(|error| failed(format!("after another turn: {error}")))?;
    let _ = block_on(index.refresh()).map_err(|error| failed(error.to_string()))?;
    let again = block_on(index.refresh()).map_err(|error| failed(error.to_string()))?;
    if again.folded != 0 {
        return Err(failed(format!(
            "an unchanged store refolded {} sessions",
            again.folded
        )));
    }
    if matches!(backend, Backend::Sqlite) {
        let native = block_on(check_native_sqlite_worker(seed)).map_err(failed)?;
        digest = fnv(digest, &native.to_le_bytes());
    }
    let windows = block_on(open(backend)).map_err(failed)?;
    let windowed = block_on(crate::logwindows::check(seed, windows))
        .map_err(|error| failed(format!("windows: {error}")))?;
    digest = fnv(digest, &windowed.to_le_bytes());
    let cold_calls = block_on(query(
        &cold,
        &SessionSetup::default(),
        "SELECT scope, tool FROM nanocode_log_events WHERE kind = 'tool_call'",
    ))
    .map_err(|error| failed(format!("cold tool_call query: {error}")))?;
    if cold_calls.is_empty() {
        return Err(failed("cold reader saw no tool calls".to_owned()));
    }
    for row in &cold_calls {
        let session = SESSIONS
            .iter()
            .position(|(id, _, _)| *id == row[0])
            .unwrap_or(0);
        let unnamed = format!("#{}", tools[session] + 2);
        if row[1] != TOOLS[tools[session]] && row[1] != unnamed {
            return Err(failed(format!(
                "cold reader folded tool {:?}, expected {:?} or {unnamed}",
                row[1], TOOLS[tools[session]]
            )));
        }
    }
    Ok(digest)
}
