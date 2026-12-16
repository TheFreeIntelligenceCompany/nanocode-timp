use std::{sync::Arc, time::Duration};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Tools,
    antigravity::GoogleBuilder,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_gatelog::{Entry, GateStore, MemoryGates, Resume, Session};
use nanocode_sync::{Atom, block_on};
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json, value::RawValue};

use crate::{
    executor::{Clock, Ended},
    rng::Rng,
    steercarry::{epoch, event_stream},
    writeset::Media,
};

const TABLES: [[&str; 3]; 2] = [
    ["ledger_read", "ledger_write", "ledger_scan"],
    ["ledger_scan", "ledger_audit", "ledger_read_v2"],
];
const CALLS: [&str; 4] = ["ledger_write", "ledger_scan", "ledger_scan", "ledger_scan"];
const FIRST_RUN_CALLS: usize = 2;
const MARKER: &str = "TABLEMARK";
const BASE_URL: &str = "http://model.sim/v1";
const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const GEMINI_MODEL: &str = "gemini-4-neon";
const FIRST_TURN: &str = "table-turn";
const NEXT_TURNS: [&str; 2] = ["table-next", "table-again"];
const TOOL_LIST: &str = r#"{"type":"additional_tools""#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Claude,
    Codex,
    Gemini,
}

const LANES: [(Backend, &str); 3] = [
    (Backend::Claude, "0190f5a2-7c1e-7000-8000-0000007ab101"),
    (Backend::Codex, "0190f5a2-7c1e-7000-8000-0000007ab102"),
    (Backend::Gemini, "0190f5a2-7c1e-7000-8000-0000007ab103"),
];

type Store = Arc<dyn GateStore + Send + Sync>;

struct Lane {
    backend: Backend,
    session: &'static str,
    bodies: Atom<Vec<String>>,
    calls: Atom<usize>,
    planned: Atom<usize>,
}

impl Lane {
    fn reply(&self, body: &[u8]) -> Option<(usize, &'static str)> {
        let body = String::from_utf8_lossy(body).into_owned();
        self.bodies.update(|bodies| bodies.push(body.clone()));
        let planned = *self.planned.get();
        self.calls.update(|calls| {
            let number = *calls;
            if number >= planned {
                return None;
            }
            *calls += 1;
            CALLS.get(number).map(|tool| (number, *tool))
        })
    }
}

struct Lanes {
    lanes: Vec<Arc<Lane>>,
    effect: EffectClass,
}

impl Lanes {
    fn of(&self, backend: Backend) -> &Arc<Lane> {
        self.lanes
            .iter()
            .find(|lane| lane.backend == backend)
            .expect("every backend has a lane")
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
        let row = format!("{MARKER} {name} {}", context.call_id());
        Box::pin(async move { Ok(Value::String(row)) })
    }
}

struct LedgerEffects(EffectClass);

impl nanocode_gates::Tools for LedgerEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        self.0
    }
}

struct ClaudeWire(Arc<Lane>);

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let call = self.0.reply(request.body.as_bytes());
            drop(request);
            let (block, delta, stop) = match call {
                Some((number, tool)) => (
                    json!({"type": "tool_use", "id": format!("toolu_table{number}"), "name": tool, "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": "{}"}),
                    "tool_use",
                ),
                None => (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": "done"}),
                    "end_turn",
                ),
            };
            let sse = crate::server::events(CLAUDE_MODEL, "table", &block, Some(delta), stop);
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

struct CodexWire(Arc<Lane>);

impl nanocode::http::Layer for CodexWire {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let call = self.0.reply(&body);
            let number = self.0.bodies.read(Vec::len);
            let id = format!("resp_table{number}");
            let item = match call {
                Some((call, tool)) => json!({
                    "type": "function_call",
                    "id": format!("fc_table{call}"),
                    "call_id": format!("call_table{call}"),
                    "name": tool,
                    "arguments": "{}",
                }),
                None => json!({
                    "type": "message",
                    "id": format!("msg_table{number}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                }),
            };
            let events = [
                json!({"type": "response.created", "response": {"id": id}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let sse: String = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )
                })
                .collect();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct GeminiWire(Arc<Lane>);

impl nanocode::http::Sender for GeminiWire {
    fn send(
        &self,
        request: nanocode::http::Request,
    ) -> nanocode::http::BoxFuture<'_, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let part = match self.0.reply(&body) {
                Some((_, tool)) => json!({"functionCall": {"name": tool, "args": {}}}),
                None => json!({"text": "done"}),
            };
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
                "modelVersion": GEMINI_MODEL,
            });
            let sse = format!("data: {chunk}\n\n");
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn facts(store: &Store, effect: EffectClass) -> Arc<nanocode_gates::GateFacts> {
    Arc::new(nanocode_gates::GateFacts::new(nanocode_gates::GateConfig {
        store: Arc::clone(store),
        policy: nanocode_gates::Policy {
            codec: nanocode_gatelog::Codec::Plain,
            at_risk: nanocode_gatelog::AtRisk { max: None },
            seen: nanocode_gates::Window::Turns(1),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(LedgerEffects(effect)),
        workspace: None,
    }))
}

fn ledger_tools(table: &[&str]) -> Result<Tools, String> {
    let mut builder = Tools::builder().without_defaults();
    for name in table {
        builder = builder.tool(nanocode::FunctionTool::new(
            *name,
            "Read one ledger row",
            json!({"type": "object", "properties": {}}),
            Arc::new(Ledger),
        ));
    }
    builder.build().map_err(|error| format!("tools: {error}"))
}

fn runtime(
    lanes: &Lanes,
    facts: Arc<nanocode_gates::GateFacts>,
    table: &[&str],
) -> Result<Nanocode, String> {
    let claude = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(ClaudeWire(Arc::clone(lanes.of(Backend::Claude))));
    let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(BASE_URL)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexWire(Arc::clone(lanes.of(Backend::Codex))))
        .model(nanocode::codex::Model::Luna)
        .store(false)
        .build()
        .map_err(|error| format!("openai client: {error}"))?;
    Nanocode::builder()
        .runner_management(false)
        .tools(ledger_tools(table)?)
        .gates(facts)
        .claude(nanocode::ClaudeHarness::new(claude).direct_tools_for(|_| true))
        .openai(nanocode::CodexHarness::new(openai).direct_tools_for(|_| true))
        .google(
            nanocode::antigravity::AntigravityHarness::new()
                .direct_tools_for(|_| true)
                .endpoint(nanocode::antigravity::Endpoint {
                    base_url: "http://model.sim".to_owned(),
                    auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
                    user_agent: "sim".to_owned(),
                    route: nanocode::antigravity::Route::GeminiApi,
                    notice: None,
                })
                .sender(Arc::new(GeminiWire(Arc::clone(lanes.of(Backend::Gemini)))))
                .app_data(std::env::temp_dir().join("nanocode-sim-gate-table")),
        )
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

async fn spawned(runtime: &Nanocode, lane: &Lane) -> Result<nanocode::Agent, String> {
    let spawn = runtime.spawn().session_id(lane.session);
    let opened = match lane.backend {
        Backend::Claude => {
            spawn
                .backend::<nanocode::Claude>()
                .model(nanocode::ClaudeModel::Haiku55)
                .build()
                .await
        }
        Backend::Codex => {
            spawn
                .backend::<nanocode::Codex>()
                .model(nanocode::codex::Model::Luna)
                .build()
                .await
        }
        Backend::Gemini => {
            spawn
                .backend::<crate::antigravitydurable::Gemini>()
                .model(GEMINI_MODEL)
                .build()
                .await
        }
    };
    let (agent, events) = opened.map_err(|error| format!("{:?} spawn: {error}", lane.backend))?;
    drop(events);
    Ok(agent)
}

async fn turn(agent: &nanocode::Agent, lane: &Lane, text: &str, id: &str) -> Result<(), String> {
    agent
        .prompt(PromptRequest::new(format!("{text} {:?}", lane.backend)).request_id(id))
        .await
        .map_err(|error| format!("{:?} prompt {id}: {error}", lane.backend))?
        .result()
        .await
        .map(drop)
        .map_err(|error| format!("{:?} turn {id}: {error}", lane.backend))
}

async fn first_run(lanes: &Lanes, store: Store) -> Result<(), String> {
    let runtime = runtime(lanes, facts(&store, lanes.effect), &TABLES[0])?;
    for lane in &lanes.lanes {
        let agent = spawned(&runtime, lane).await?;
        turn(&agent, lane, "TABLETURN read the ledger", FIRST_TURN).await?;
        drop(agent);
    }
    drop(runtime.shutdown().await);
    Ok(())
}

async fn reopened(runtime: &Nanocode, lane: &Lane) -> Result<(), String> {
    let (agent, events) = runtime
        .open_session(lane.session)
        .await
        .map_err(|error| format!("{:?} reopen: {error}", lane.backend))?;
    drop(events);
    for id in NEXT_TURNS {
        turn(&agent, lane, "TABLENEXT scan again", id).await?;
    }
    Ok(())
}

type Reopened = Vec<Result<Vec<String>, String>>;

async fn next_run(lanes: &Lanes, store: Store) -> Result<Reopened, String> {
    let facts = facts(&store, lanes.effect);
    let runtime = runtime(lanes, Arc::clone(&facts), &TABLES[1])?;
    let mut reopened_lanes = Vec::new();
    for lane in &lanes.lanes {
        reopened_lanes.push(reopened(&runtime, lane).await);
    }
    let mut intents = Vec::new();
    for (lane, reopened) in lanes.lanes.iter().zip(reopened_lanes) {
        intents.push(match reopened {
            Ok(()) => intended(&facts, lane.session).await,
            Err(error) => Err(error),
        });
    }
    drop(runtime.shutdown().await);
    Ok(intents)
}

async fn intended(
    facts: &Arc<nanocode_gates::GateFacts>,
    session: &str,
) -> Result<Vec<String>, String> {
    let store = nanocode_gates::GateStateStore::new(Arc::clone(facts));
    let logs = nanocode_durability_core::StateStore::facts(&store)
        .ok_or("a gate log store serves no fact logs")?;
    let replay = logs
        .scoped(session, true)
        .replay()
        .await
        .map_err(|error| format!("gate log facts unreadable: {error}"))?;
    Ok(replay
        .facts
        .iter()
        .filter_map(|(_, fact)| match fact {
            nanocode_durability_core::Fact::Intent(intent) => Some(intent.tool.clone()),
            _ => None,
        })
        .collect())
}

async fn tables(store: &dyn GateStore, session: &str) -> Result<Vec<Vec<String>>, String> {
    let session = Session::new(session);
    let mut resume = Resume::new(session.key());
    let head = store
        .live(&session, &mut resume)
        .await
        .map_err(|error| format!("gate log unreadable: {error}"))?;
    let live = resume
        .finish(head)
        .map_err(|error| format!("gate log unreadable: {error}"))?;
    Ok(live
        .entries()
        .iter()
        .filter_map(|live| match &live.entry {
            Entry::Tools(names) => Some(names.clone()),
            _ => None,
        })
        .collect())
}

fn conversation(backend: Backend, body: &str) -> Result<Vec<String>, String> {
    let field = match backend {
        Backend::Claude => "messages",
        Backend::Codex => "input",
        Backend::Gemini => "contents",
    };
    let fields: std::collections::BTreeMap<String, &RawValue> =
        serde_json::from_str(body).map_err(|error| format!("{backend:?} request: {error}"))?;
    let items: Vec<&RawValue> = serde_json::from_str(
        fields
            .get(field)
            .ok_or_else(|| format!("{backend:?} request has no {field}"))?
            .get(),
    )
    .map_err(|error| format!("{backend:?} {field}: {error}"))?;
    Ok(items
        .into_iter()
        .map(|item| item.get().to_owned())
        .filter(|item| !item.starts_with(TOOL_LIST))
        .collect())
}

fn named(value: &Value, names: &mut Vec<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| named(item, names)),
        Value::Object(fields) => {
            let kind = fields.get("type").and_then(Value::as_str);
            if matches!(kind, Some("tool_use" | "function_call"))
                && let Some(name) = fields.get("name").and_then(Value::as_str)
            {
                names.push(name.to_owned());
            }
            if let Some(name) = fields
                .get("functionCall")
                .and_then(|call| call.get("name"))
                .and_then(Value::as_str)
            {
                names.push(name.to_owned());
            }
            fields.values().for_each(|field| named(field, names));
        }
        _ => {}
    }
}

fn judged(lane: &Lane, first: usize, intents: &[String]) -> Result<(), String> {
    let backend = lane.backend;
    let bodies = lane.bodies.get();
    let before = first
        .checked_sub(1)
        .and_then(|last| bodies.get(last))
        .ok_or_else(|| {
            format!(
                "{backend:?} sent {} requests in the first run",
                bodies.len()
            )
        })?;
    let after = bodies
        .get(first)
        .ok_or_else(|| format!("{backend:?} sent no request after the restart"))?;
    let held = conversation(backend, before)?;
    let replayed = conversation(backend, after)?;
    if let Some((at, (old, new))) = held
        .iter()
        .zip(&replayed)
        .enumerate()
        .find(|(_, (old, new))| old != new)
    {
        return Err(format!(
            "{backend:?}'s history item {at} changed across the restart: {old} then {new}"
        ));
    }
    if replayed.len() <= held.len() {
        return Err(format!(
            "{backend:?}'s request after the restart holds {} history items, not more than {}",
            replayed.len(),
            held.len()
        ));
    }
    let mut names = Vec::new();
    for item in &replayed {
        let value: Value = serde_json::from_str(item).map_err(|error| error.to_string())?;
        named(&value, &mut names);
    }
    let called = &CALLS[..FIRST_RUN_CALLS];
    if names != called {
        return Err(format!(
            "{backend:?} replayed tool calls {names:?} after the restart, not {called:?}"
        ));
    }
    let results = replayed.iter().filter(|item| item.contains(MARKER)).count();
    if results < FIRST_RUN_CALLS {
        return Err(format!(
            "{backend:?} replayed {results} ledger results after the restart, not {FIRST_RUN_CALLS}"
        ));
    }
    if intents != CALLS {
        return Err(format!(
            "{backend:?}'s gate log names its tool calls {intents:?}, not {CALLS:?}"
        ));
    }
    Ok(())
}

fn recorded(lane: &Lane, store: &Store) -> Result<(), String> {
    let recorded = block_on(tables(store.as_ref(), lane.session))?;
    let listed: Vec<Vec<&str>> = recorded
        .iter()
        .map(|names| {
            names
                .iter()
                .skip(names.len().saturating_sub(TABLES[0].len()))
                .map(String::as_str)
                .collect()
        })
        .collect();
    if listed != TABLES {
        return Err(format!(
            "{:?}'s gate log records tool tables {recorded:?}, not one per tool list",
            lane.backend
        ));
    }
    Ok(())
}

fn lanes(effect: EffectClass) -> Lanes {
    Lanes {
        lanes: LANES
            .iter()
            .map(|(backend, session)| {
                Arc::new(Lane {
                    backend: *backend,
                    session,
                    bodies: Atom::default(),
                    calls: Atom::new(0),
                    planned: Atom::new(FIRST_RUN_CALLS),
                })
            })
            .collect(),
        effect,
    }
}

pub fn check(seed: u64) -> Result<u64, String> {
    Ok(released(seed)? + held(seed)?)
}

fn held(seed: u64) -> Result<u64, String> {
    let clock = &Clock::new();
    crate::host::enter(seed, clock);
    let label = "gate_table held".to_owned();
    let lanes = lanes(EffectClass::External);
    let media = match Rng::derive(seed, "gate_table held").pick(2) {
        0 => Media::Memory(Arc::new(MemoryGates::new())),
        _ => Media::sqlite()?,
    };
    let label = format!("{label} {}", media.name());
    let store = block_on(media.store()).map_err(|error| format!("{label}: {error}"))?;
    match epoch(seed, clock, &label, first_run(&lanes, Arc::clone(&store))) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: the runtime ended {ended:?}")),
    }
    let mut wrong = Vec::new();
    for lane in &lanes.lanes {
        let called = *lane.calls.get();
        if called != FIRST_RUN_CALLS {
            wrong.push(format!(
                "{:?} made {called} tool calls, not {FIRST_RUN_CALLS}",
                lane.backend
            ));
            continue;
        }
    }
    if !wrong.is_empty() {
        return Err(format!("{label}: {}", wrong.join("; ")));
    }
    Ok(lanes
        .lanes
        .iter()
        .map(|lane| lane.bodies.read(Vec::len) as u64)
        .sum())
}

fn released(seed: u64) -> Result<u64, String> {
    let clock = &Clock::new();
    crate::host::enter(seed, clock);
    let mut rng = Rng::derive(seed, "gate_table");
    let effect = match rng.pick(2) {
        0 => EffectClass::External,
        _ => EffectClass::mcp(true, false),
    };
    let media = match rng.pick(2) {
        0 => Media::Memory(Arc::new(MemoryGates::new())),
        _ => Media::sqlite()?,
    };
    let lanes = lanes(effect);
    let label = format!("gate_table {effect:?} {}", media.name());
    let store = block_on(media.store()).map_err(|error| format!("{label}: {error}"))?;
    match epoch(
        seed,
        clock,
        &format!("{label} first"),
        first_run(&lanes, store),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: the first runtime ended {ended:?}")),
    }
    let first: Vec<usize> = lanes
        .lanes
        .iter()
        .map(|lane| {
            lane.planned.set(CALLS.len());
            lane.bodies.read(Vec::len)
        })
        .collect();
    let store = block_on(media.store()).map_err(|error| format!("{label}: {error}"))?;
    let intents = match epoch(
        seed,
        clock,
        &format!("{label} next"),
        next_run(&lanes, Arc::clone(&store)),
    ) {
        (Ended::Finished, Some(Ok(intents))) => intents,
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: the restarted runtime ended {ended:?}")),
    };
    let wrong: Vec<String> = lanes
        .lanes
        .iter()
        .zip(first)
        .zip(intents)
        .filter_map(|((lane, from), intents)| {
            intents
                .and_then(|intents| judged(lane, from, &intents))
                .and_then(|()| recorded(lane, &store))
                .err()
        })
        .collect();
    if !wrong.is_empty() {
        return Err(format!("{label}: {}", wrong.join("; ")));
    }
    Ok(lanes
        .lanes
        .iter()
        .map(|lane| lane.bodies.read(Vec::len) as u64)
        .sum())
}
