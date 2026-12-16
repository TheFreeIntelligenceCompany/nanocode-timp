use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Tools,
    antigravity::GoogleBuilder,
    backend::Prompt,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_sync::Atom;
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json, value::RawValue};

use crate::{
    executor::{Clock, Ended},
    rng::Rng,
    steercarry::{CRASH_AFTER, epoch, event_stream},
};

const TOOL: &str = "mcp__ledger__probe";
const MARKER: &str = "PROBEMARK";
const OUTPUT: &str = "PROBEMARK \"quoted\" caf\u{e9} \u{2603}\ttab\nline two";
const TURN: &str = "probe-turn";
const STEER_ID: &str = "probe-steer";
const BASE_URL: &str = "http://model.sim/v1";
const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const GEMINI_MODEL: &str = "gemini-4-neon";
const POLL: Duration = Duration::from_millis(5);
const RESULT_KEYS: [&str; 3] = ["tool_use_id", "call_id", "functionResponse"];
const EXEC: &str = "exec";
const SCRIPT: &str = "// @exec: {\"yield_time_ms\": 3600000}\ntext(JSON.stringify(await tools.mcp__ledger__probe({})));";
const REPLAYED: &str = "This nested call was running when its cell moved to another host";
const GATE_UNKNOWN: &str = "Tool execution interrupted by a host crash";
const KILL_MARGIN: Duration = Duration::from_secs(30);
const SYSTEM_DATE: &str = "Today's date: ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Claude,
    Codex,
    Gemini,
}

const LANES: [(Backend, &str); 3] = [
    (Backend::Claude, "0190f5a2-7c1e-7000-8000-0000006a7e01"),
    (Backend::Codex, "0190f5a2-7c1e-7000-8000-0000006a7e02"),
    (Backend::Gemini, "0190f5a2-7c1e-7000-8000-0000006a7e03"),
];

const CODE_LANES: [(Backend, &str); 3] = [
    (Backend::Claude, "0190f5a2-7c1e-7000-8000-0000006a7c01"),
    (Backend::Codex, "0190f5a2-7c1e-7000-8000-0000006a7c02"),
    (Backend::Gemini, "0190f5a2-7c1e-7000-8000-0000006a7c03"),
];

struct Lane {
    backend: Backend,
    session: &'static str,
    code: bool,
    bodies: Atom<Vec<String>>,
    hung_at: Atom<Option<usize>>,
    issued: AtomicU64,
    hang: AtomicBool,
}

impl Lane {
    fn steer(&self) -> String {
        format!("STEERMARK-{:?} use the second ledger", self.backend)
    }

    async fn reply(&self, body: &[u8]) -> Option<u64> {
        let body = String::from_utf8_lossy(body).into_owned();
        let resulted = if self.code {
            self.issued.load(Ordering::Acquire) > 0
        } else {
            body.contains(MARKER)
        };
        let at = self.bodies.update(|bodies| {
            bodies.push(body.clone());
            bodies.len() - 1
        });
        if resulted && self.hang.load(Ordering::Acquire) {
            self.hung_at.set(Some(at));
            std::future::pending::<()>().await;
        }
        (!resulted && self.issued.load(Ordering::Acquire) == 0)
            .then(|| self.issued.fetch_add(1, Ordering::AcqRel) + 1)
    }
}

struct Lanes {
    lanes: Vec<Arc<Lane>>,
    code: bool,
    effect: EffectClass,
    runs: AtomicU64,
    entered: AtomicU64,
    released: AtomicBool,
}

impl Lanes {
    fn of(&self, backend: Backend) -> &Arc<Lane> {
        self.lanes
            .iter()
            .find(|lane| lane.backend == backend)
            .expect("every backend has a lane")
    }
}

struct Probe(Arc<Lanes>);

impl nanocode::FunctionHandler for Probe {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            self.0.runs.fetch_add(1, Ordering::AcqRel);
            self.0.entered.fetch_add(1, Ordering::AcqRel);
            while !self.0.released.load(Ordering::Acquire) {
                nanocode_platform::sleep(POLL).await;
            }
            Ok(Value::String(OUTPUT.to_owned()))
        })
    }
}

struct ProbeEffects(EffectClass);

impl nanocode_gates::Tools for ProbeEffects {
    fn effect(&self, tool: &str) -> EffectClass {
        if tool == TOOL {
            self.0
        } else {
            EffectClass::External
        }
    }
}

struct ClaudeWire(Arc<Lane>);

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let call = self.0.reply(request.body.as_bytes()).await;
            drop(request);
            let (block, delta, stop) = match call {
                Some(number) if self.0.code => (
                    json!({"type": "tool_use", "id": format!("toolu_probe{number}"), "name": EXEC, "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": json!({"code": SCRIPT}).to_string()}),
                    "tool_use",
                ),
                Some(number) => (
                    json!({"type": "tool_use", "id": format!("toolu_probe{number}"), "name": TOOL, "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": "{}"}),
                    "tool_use",
                ),
                None => (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": "done"}),
                    "end_turn",
                ),
            };
            let sse = crate::server::events(CLAUDE_MODEL, "probe", &block, Some(delta), stop);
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
            let call = self.0.reply(&body).await;
            let number = self.0.bodies.read(Vec::len);
            let id = format!("resp_probe{number}");
            let item = match call {
                Some(call) if self.0.code => json!({
                    "type": "custom_tool_call",
                    "id": format!("ctc_probe{call}"),
                    "call_id": format!("call_probe{call}"),
                    "name": EXEC,
                    "input": SCRIPT,
                }),
                Some(call) => json!({
                    "type": "function_call",
                    "id": format!("fc_probe{call}"),
                    "call_id": format!("call_probe{call}"),
                    "name": TOOL,
                    "arguments": "{}",
                }),
                None => json!({
                    "type": "message",
                    "id": format!("msg_probe{number}"),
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
            let part = match self.0.reply(&body).await {
                Some(_) if self.0.code => {
                    json!({"functionCall": {"name": EXEC, "args": {"code": SCRIPT}}})
                }
                Some(_) => json!({"functionCall": {"name": TOOL, "args": {}}}),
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

fn facts(
    gates: &Arc<nanocode_gatelog::MemoryGates>,
    effect: EffectClass,
) -> Arc<nanocode_gates::GateFacts> {
    Arc::new(nanocode_gates::GateFacts::new(nanocode_gates::GateConfig {
        store: Arc::clone(gates) as nanocode_gates::SharedGates,
        policy: nanocode_gates::Policy {
            codec: nanocode_gatelog::Codec::Plain,
            at_risk: nanocode_gatelog::AtRisk { max: None },
            seen: nanocode_gates::Window::Turns(1),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(ProbeEffects(effect)),
        workspace: None,
    }))
}

fn probe_tools(lanes: &Arc<Lanes>) -> Result<Tools, nanocode_tool_host::ToolsBuildError> {
    Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Read one ledger line from the ledger server",
            json!({"type": "object", "properties": {}}),
            Arc::new(Probe(Arc::clone(lanes))),
        ))
        .build()
}

fn runtime(lanes: &Arc<Lanes>, facts: Arc<nanocode_gates::GateFacts>) -> Result<Nanocode, String> {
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
    let held = Arc::clone(lanes);
    let direct = !lanes.code;
    Nanocode::builder()
        .runner_management(false)
        .tools_factory(move |_| probe_tools(&held))
        .gates(facts)
        .claude(nanocode::ClaudeHarness::new(claude).direct_tools_for(move |_| direct))
        .openai(nanocode::CodexHarness::new(openai).direct_tools_for(move |_| direct))
        .google(
            nanocode::antigravity::AntigravityHarness::new()
                .direct_tools_for(move |_| direct)
                .endpoint(nanocode::antigravity::Endpoint {
                    base_url: "http://model.sim".to_owned(),
                    auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
                    user_agent: "sim".to_owned(),
                    route: nanocode::antigravity::Route::GeminiApi,
                    notice: None,
                })
                .sender(Arc::new(GeminiWire(Arc::clone(lanes.of(Backend::Gemini)))))
                .app_data(std::env::temp_dir().join("nanocode-sim-gate-tools")),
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

async fn killed(
    lanes: &Arc<Lanes>,
    gates: &Arc<nanocode_gatelog::MemoryGates>,
) -> Result<(), String> {
    let facts = facts(gates, lanes.effect);
    let runtime = runtime(lanes, Arc::clone(&facts))?;
    let mut turns = Vec::new();
    for lane in &lanes.lanes {
        let agent = spawned(&runtime, lane).await?;
        let turn = agent
            .prompt(
                PromptRequest::new(format!("PROBETURN read the ledger {:?}", lane.backend))
                    .request_id(TURN),
            )
            .await
            .map_err(|error| format!("{:?} prompt: {error}", lane.backend))?;
        turns.push((agent, turn));
    }
    while lanes.entered.load(Ordering::Acquire) < LANES.len() as u64 {
        nanocode_platform::sleep(POLL).await;
    }
    if lanes.code {
        for lane in &lanes.lanes {
            facts
                .log(lane.session)
                .ack()
                .await
                .map_err(|error| format!("{:?} ack: {error}", lane.backend))?;
        }
        std::future::pending::<()>().await;
    }
    for (lane, (_, turn)) in lanes.lanes.iter().zip(&turns) {
        turn.steer_with_id(STEER_ID.to_owned(), Prompt::new(lane.steer()))
            .await
            .map_err(|error| format!("{:?} steer: {error}", lane.backend))?;
    }
    lanes.released.store(true, Ordering::Release);
    while lanes.lanes.iter().any(|lane| lane.hung_at.get().is_none()) {
        nanocode_platform::sleep(POLL).await;
    }
    for lane in &lanes.lanes {
        facts
            .log(lane.session)
            .ack()
            .await
            .map_err(|error| format!("{:?} ack: {error}", lane.backend))?;
    }
    std::future::pending::<()>().await;
    drop(turns);
    Ok(())
}

async fn closed(
    facts: &Arc<nanocode_gates::GateFacts>,
    session: &str,
) -> Result<(usize, usize), String> {
    let store = nanocode_gates::GateStateStore::new(Arc::clone(facts));
    let logs = nanocode_durability_core::StateStore::facts(&store)
        .ok_or("a gate log store serves no fact logs")?;
    let replay = logs
        .scoped(session, true)
        .replay()
        .await
        .map_err(|error| format!("gate log facts unreadable: {error}"))?;
    let mut held = (0, 0);
    for (_, fact) in &replay.facts {
        match fact {
            nanocode_durability_core::Fact::Input(input)
                if input.turn == TURN
                    && input.kind == nanocode_durability_core::InputKind::Prompt =>
            {
                held.0 += 1;
            }
            nanocode_durability_core::Fact::Marker(nanocode_durability_core::Marker::Status {
                turn,
                status: nanocode_durability_core::TurnStatus::Finished { .. },
            }) if turn == TURN => held.1 += 1,
            _ => {}
        }
    }
    Ok(held)
}

async fn resumed(
    lanes: &Arc<Lanes>,
    gates: &Arc<nanocode_gatelog::MemoryGates>,
) -> Result<(), String> {
    let facts = facts(gates, lanes.effect);
    let runtime = runtime(lanes, Arc::clone(&facts))?;
    let mut agents = Vec::new();
    for lane in &lanes.lanes {
        let (agent, events) = runtime
            .open_session(lane.session)
            .await
            .map_err(|error| format!("{:?} reopen: {error}", lane.backend))?;
        drop(events);
        if !agent.interrupted_requests().iter().any(|id| id == TURN) {
            return Err(format!(
                "{:?} reopened without {TURN} among its interrupted turns",
                lane.backend
            ));
        }
        agents.push(agent);
    }
    for (lane, agent) in lanes.lanes.iter().zip(&agents) {
        agent
            .resume_interrupted_turns()
            .await
            .map_err(|error| format!("{:?} resume: {error}", lane.backend))?;
    }
    for agent in &agents {
        agent.requests_settled().await;
    }
    for lane in &lanes.lanes {
        let held = closed(&facts, lane.session).await?;
        if held != (1, 1) {
            return Err(format!(
                "{:?}'s gate log holds {TURN}'s prompt {} times and its finish {} times, not once each",
                lane.backend, held.0, held.1
            ));
        }
    }
    drop(agents);
    drop(runtime.shutdown().await);
    Ok(())
}

fn innermost<'a>(raw: &'a RawValue, marker: &str) -> Option<&'a str> {
    let text = raw.get();
    if !text.contains(marker) {
        return None;
    }
    if let Ok(items) = serde_json::from_str::<Vec<&'a RawValue>>(text) {
        return items.into_iter().find_map(|item| innermost(item, marker));
    }
    let fields: HashMap<String, &'a RawValue> = serde_json::from_str(text).ok()?;
    fields
        .values()
        .find_map(|field| innermost(field, marker))
        .or_else(|| {
            RESULT_KEYS
                .iter()
                .any(|key| fields.contains_key(*key))
                .then_some(text)
        })
}

fn fragment(body: &str) -> Option<&str> {
    innermost(serde_json::from_str(body).ok()?, MARKER)
}

fn judged_cell(lane: &Lane, resumed_from: usize) -> Result<(), String> {
    let backend = lane.backend;
    let bodies = lane.bodies.get();
    let after = bodies
        .get(resumed_from)
        .ok_or_else(|| format!("{backend:?} sent no request after the resume"))?;
    if after.contains(GATE_UNKNOWN) || !after.contains(REPLAYED) {
        let at = after
            .rfind("tool_result")
            .or_else(|| after.rfind("custom_tool_call_output"))
            .or_else(|| after.rfind("functionResponse"))
            .unwrap_or(0);
        let shown: String = after[at..].chars().take(600).collect();
        return Err(format!(
            "{backend:?}'s exec result after the resume is not Code Mode's replay of its journal: ...{shown}"
        ));
    }
    Ok(())
}

fn until_tomorrow() -> Duration {
    let now = nanocode_platform::system_time();
    let since = now
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let local = i64::try_from(since).unwrap_or(i64::MAX)
        + i64::from(nanocode_platform::utc_offset_seconds(now));
    Duration::from_secs(86_400 - local.rem_euclid(86_400).unsigned_abs())
}

fn kept_system(lane: &Lane, resumed_from: usize) -> Result<(), String> {
    let bodies = lane.bodies.get();
    let system = |at: usize| {
        let body = bodies
            .get(at)
            .ok_or("Claude sent no request on one side of the resume")?;
        serde_json::from_str::<Value>(body)
            .map(|mut body| {
                if let Some(blocks) = body["system"].as_array_mut() {
                    for block in blocks {
                        if let Some(obj) = block.as_object_mut() {
                            obj.remove("cache_control");
                        }
                    }
                }
                body["system"].to_string()
            })
            .map_err(|error| format!("a Claude request body is not JSON: {error}"))
    };
    let before = system(
        resumed_from
            .checked_sub(1)
            .ok_or("Claude sent no request before the kill")?,
    )?;
    let after = system(resumed_from)?;
    if !before.contains(SYSTEM_DATE) {
        return Err(format!("Claude's system prompt shows no date: {before}"));
    }
    if before != after {
        return Err(format!(
            "Claude reopened past midnight sent a different system prompt than before the kill: {before} then {after}"
        ));
    }
    Ok(())
}

fn judged(lane: &Lane, resumed_from: usize) -> Result<(), String> {
    let backend = lane.backend;
    let bodies = lane.bodies.get();
    let before = (*lane.hung_at.get())
        .and_then(|at| bodies.get(at))
        .ok_or_else(|| format!("{backend:?} never sent its tool result before the kill"))?;
    let after = bodies
        .get(resumed_from)
        .ok_or_else(|| format!("{backend:?} sent no request after the resume"))?;
    let held = fragment(before)
        .ok_or_else(|| format!("{backend:?}'s request before the kill holds no {TOOL} result"))?;
    let Some(replayed) = fragment(after) else {
        return Err(format!(
            "{backend:?}'s request after the resume lost the {TOOL} result {held}"
        ));
    };
    if replayed != held {
        return Err(format!(
            "{backend:?}'s {TOOL} result changed across the resume: {held} then {replayed}"
        ));
    }
    let steer = lane.steer();
    let steered = (
        before.matches(&steer).count(),
        after.matches(&steer).count(),
    );
    if steered.0 == 0 || steered.0 != steered.1 {
        return Err(format!(
            "{backend:?} held the mid-turn steer {} times before the kill and {} times after the resume",
            steered.0, steered.1
        ));
    }
    Ok(())
}

pub fn check(seed: u64) -> Result<u64, String> {
    Ok(run(seed, false)? + run(seed, true)?)
}

fn run(seed: u64, code: bool) -> Result<u64, String> {
    let clock = &Clock::new();
    crate::host::enter(seed, clock);
    let mut rng = Rng::derive(seed, "gate_tools");
    if code {
        clock.skip(until_tomorrow().saturating_sub(CRASH_AFTER + KILL_MARGIN));
    }
    let effect = match rng.pick(2) {
        _ if code => EffectClass::External,
        0 => EffectClass::External,
        _ => EffectClass::mcp(true, false),
    };
    let lanes = Arc::new(Lanes {
        lanes: if code { CODE_LANES } else { LANES }
            .iter()
            .map(|(backend, session)| {
                Arc::new(Lane {
                    backend: *backend,
                    session,
                    code,
                    bodies: Atom::default(),
                    hung_at: Atom::new(None),
                    issued: AtomicU64::new(0),
                    hang: AtomicBool::new(true),
                })
            })
            .collect(),
        code,
        effect,
        runs: AtomicU64::new(0),
        entered: AtomicU64::new(0),
        released: AtomicBool::new(false),
    });
    let gates = Arc::new(nanocode_gatelog::MemoryGates::new());
    let label = if code {
        format!("gate_cells {effect:?}")
    } else {
        format!("gate_tools {effect:?}")
    };
    match epoch(
        seed,
        clock,
        &format!("{label} killed"),
        killed(&lanes, &gates),
    ) {
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (Ended::Finished, _) => {
            return Err(format!("{label}: the killed runtime finished its turns"));
        }
        (Ended::Crashed | Ended::Stuck, _) => {}
    }
    if let Some(lane) = lanes
        .lanes
        .iter()
        .find(|lane| !code && lane.hung_at.get().is_none())
    {
        return Err(format!(
            "{label}: {:?} never sent its tool result before the kill",
            lane.backend
        ));
    }
    let resumed_from: Vec<usize> = lanes
        .lanes
        .iter()
        .map(|lane| {
            lane.hang.store(false, Ordering::Release);
            lane.bodies.read(Vec::len)
        })
        .collect();
    if code {
        clock.skip(until_tomorrow());
    }
    match epoch(
        seed,
        clock,
        &format!("{label} resumed"),
        resumed(&lanes, &gates),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: the resumed runtime ended {ended:?}")),
    }
    let runs = lanes.runs.load(Ordering::Acquire);
    if runs != LANES.len() as u64 {
        return Err(format!(
            "{label}: {TOOL} ran {runs} times for {} sessions",
            LANES.len()
        ));
    }
    for (lane, from) in lanes.lanes.iter().zip(resumed_from) {
        if code && lane.backend == Backend::Claude {
            judged_cell(lane, from).and_then(|()| kept_system(lane, from))
        } else if code {
            judged_cell(lane, from)
        } else {
            judged(lane, from)
        }
        .map_err(|error| format!("{label}: {error}"))?;
    }
    Ok(lanes
        .lanes
        .iter()
        .map(|lane| lane.bodies.read(Vec::len) as u64)
        .sum())
}
