use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    antigravity::{AntigravityHarness, Auth, Endpoint, GoogleBuilder, Route},
    claude::transport::SenderTransport,
    codex::transport::host::{
        ConnectedHost, HostConnectRequest, HostError, HostFuture, HostHttpResponse, HostTransport,
        send_http,
    },
    http::{BoxFuture, Error, Request, Response, Sender},
};
use nanocode_agent_core::{AgentHandle, events::AgentEventKind};
use nanocode_subagents::{AgentStatus, AgentTask, AgentUpdate, DEFAULT_MAX_SUBAGENTS};
use nanocode_sync::Atom;
use serde_json::{Value, json};

use super::{
    ANSWER, BASE_URL, Backend, CHILD_DONE, CHILD_MARK, CHILD_TASK, CLAUDE_MODEL, FOUND,
    GEMINI_MODEL, Reply, claude_events, codex_events, gemini_events,
};
use nanocode_gatelog::{Codec, MemoryGates};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_turnlog::EffectClass;

use crate::{
    antigravitydurable::Gemini,
    executor::{Clock, Ended},
    steercarry::{epoch, event_stream},
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000057a2";
const ROOT_PROMPT: &str = "IDROOT start one worker and wait for it";
const ROOT_MARK: &str = "IDROOT";
const TASK_REQUEST: &str = "subagent-task:";
const WAIT_CALL: &str = "identified";
const WAIT_BOUND: Duration = Duration::from_secs(60);
const SUBMIT: &str = "submit_result";
const DIRECT_SUBMIT: &str = "\"name\":\"submit_result\"";
const RESULTS: [&str; 3] = ["call_output", "tool_result", "functionResponse"];
const EXEC: &str = "exec";
const UNSTARTED: &str = "could not start agent";
const TOOL: &str = "lookup";
const ACCEPTED: &str = "\"accepted\":true";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Durability {
    Bare,
    GateLog,
}

pub(super) const DURABILITIES: [Durability; 2] = [Durability::Bare, Durability::GateLog];

impl Durability {
    pub(super) const fn reaches(self, backend: Backend) -> bool {
        match self {
            Self::Bare => !matches!(backend, Backend::Gemini),
            Self::GateLog => matches!(backend, Backend::Claude),
        }
    }
}

struct GateEffects;

impl nanocode_gates::Tools for GateEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::External
    }
}

struct Model {
    backend: Backend,
    calls: AtomicU64,
    tasks: AtomicU64,
    after_receipt: AtomicU64,
    answered: Atom<Option<String>>,
}

impl Model {
    fn reply(&self, body: &str) -> Reply {
        let answered = RESULTS.iter().any(|result| body.contains(result));
        if body.contains(ROOT_MARK) {
            if answered {
                self.answered.update(|slot| *slot = Some(body.to_owned()));
                return Reply::Text(ANSWER);
            }
            return Reply::Tool(
                EXEC,
                json!({"code": format!(
                    "// @exec: {{\"yield_time_ms\": {bound}}}\nconst spawned = await tools.spawn_agent({{ role: \"worker\", task: \"{CHILD_TASK}\", harness: null, model: null, thinking: null, reasoning_mode: null, output_contract: {{ kind: \"string\" }} }});\nconst waited = await tools.wait_agent({{ agent_ids: [spawned.agent_id], timeout_ms: {bound} }});\ntext(JSON.stringify(waited));",
                    bound = WAIT_BOUND.as_millis()
                )}),
            );
        }
        if body.contains(CHILD_MARK) && !answered {
            self.tasks.fetch_add(1, Ordering::AcqRel);
        }
        if body.contains(CHILD_MARK) && body.replace('\\', "").contains(ACCEPTED) {
            self.after_receipt.fetch_add(1, Ordering::AcqRel);
        }
        match (answered, body.contains(DIRECT_SUBMIT)) {
            (true, _) => Reply::Text(CHILD_DONE),
            (false, true) => Reply::Tool(SUBMIT, json!({"output": FOUND})),
            (false, false) => Reply::Tool(
                EXEC,
                json!({"code": format!("const result = await tools.submit_result({{ output: \"{FOUND}\" }});\ntext(JSON.stringify(result));")}),
            ),
        }
    }
}

pub(super) fn codex_exec(number: usize, code: &str) -> String {
    let id = format!("resp_identified{number}");
    let item = json!({
        "type": "custom_tool_call",
        "id": format!("ctc_identified{number}"),
        "call_id": format!("call_identified{number}"),
        "name": EXEC,
        "input": code,
    });
    [
        json!({"type": "response.created", "response": {"id": id}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
    ]
    .iter()
    .map(|event| {
        format!(
            "event: {}
data: {event}

",
            event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
        )
    })
    .collect()
}

#[derive(Clone)]
struct Wire(Arc<Model>);

impl Sender for Wire {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>> {
        Box::pin(async move {
            nanocode_platform::sleep(Duration::from_millis(10)).await;
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let number = usize::try_from(number).unwrap_or(usize::MAX);
            let reply = self.0.reply(&body);
            let body = match (self.0.backend, &reply) {
                (Backend::Codex, Reply::Tool(EXEC, input)) => {
                    codex_exec(number, input["code"].as_str().unwrap_or_default())
                }
                (Backend::Claude, _) => claude_events(number, &reply),
                (Backend::Codex, _) => codex_events(number, &reply),
                (Backend::Gemini, _) => gemini_events(&reply),
            };
            Ok(Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(body.into_bytes()) },
                )),
            ))
        })
    }
}

impl HostTransport for Wire {
    fn connect<'a>(
        &'a self,
        _request: HostConnectRequest<'a>,
    ) -> HostFuture<'a, Result<ConnectedHost, HostError>> {
        Box::pin(async { Err(HostError::new("the simulated host serves HTTPS only")) })
    }

    fn http<'a>(
        &'a self,
        request: HostConnectRequest<'a>,
        body: &'a str,
    ) -> HostFuture<'a, Result<HostHttpResponse, HostError>> {
        Box::pin(send_http(self, request, body))
    }

    fn sleep<'a>(&'a self, _session_id: &'a str, duration: Duration) -> HostFuture<'a, ()> {
        Box::pin(nanocode_platform::sleep(duration))
    }
}

fn claude_client(wire: &Wire) -> Result<ClaudeClient, String> {
    ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))
    .map(|client| client.with_transport(SenderTransport(wire.clone())))
}

fn openai(wire: &Wire) -> Result<nanocode::OpenAi, String> {
    nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(BASE_URL)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .host_transport(wire.clone())
        .model(nanocode::codex::Model::Luna)
        .build()
        .map_err(|error| format!("openai client: {error}"))
}

fn accepted_requests(
    updates: &mut nanocode_sync::mpsc::UnboundedReceiver<nanocode_subagents::ScopedAgentUpdate>,
) -> Result<Vec<String>, String> {
    let mut accepted = Vec::new();
    while let Ok(scoped) = updates.try_recv() {
        if let AgentUpdate::Event { event, .. } = scoped.update
            && event.kind == AgentEventKind::InputAccepted
        {
            let payload: Value = serde_json::from_str(event.payload.get())
                .map_err(|error| format!("input accepted payload: {error}"))?;
            accepted.push(
                payload["request_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
        }
    }
    Ok(accepted)
}

async fn bare(wire: &Wire, backend: Backend) -> Result<Vec<String>, String> {
    let (registry, control, mut updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let captured = Arc::new(Atom::new(None::<AgentHandle>));
    let capture = Arc::clone(&captured);
    let install = Arc::clone(&registry);
    let root = match backend {
        Backend::Codex => {
            nanocode::Agent::builder(openai(wire)?)
                .tools_factory(move |parent| {
                    capture.update(|slot| {
                        slot.get_or_insert_with(|| parent.clone());
                    });
                    nanocode_subagents::install_tools(
                        Tools::default(),
                        parent,
                        Arc::clone(&install),
                    )
                })
                .build()
                .map_err(|error| format!("codex agent: {error}"))?
                .0
        }
        Backend::Claude => {
            nanocode::Agent::builder(nanocode::Claude::new(claude_client(wire)?, CLAUDE_MODEL))
                .tools_factory(move |parent| {
                    capture.update(|slot| {
                        slot.get_or_insert_with(|| parent.clone());
                    });
                    nanocode_subagents::install_tools(
                        nanocode::claude::ClaudeTools::default(),
                        parent,
                        Arc::clone(&install),
                    )
                    .map_err(|error| nanocode::NanocodeError::InvalidRequest(error.to_string()))
                })
                .build()
                .map_err(|error| format!("claude agent: {error}"))?
                .0
        }
        Backend::Gemini => {
            return Err("antigravity builds agents only through a runtime".to_owned());
        }
    };
    let parent = captured
        .read(Option::clone)
        .ok_or_else(|| format!("{backend:?}: the bare agent built no tools"))?;
    let task = AgentTask {
        role: "worker".to_owned(),
        task: CHILD_TASK.to_owned(),
        output_schema: Value::Bool(true),
    };
    let started = nanocode_subagents::start_agent(&parent, &registry, SESSION, task)
        .await
        .map_err(|error| format!("starting the child failed: {error}"))?;
    let (agents, _, timed_out, _) = registry
        .wait(SESSION, WAIT_CALL, &[started.agent_id], WAIT_BOUND)
        .await
        .map_err(|error| format!("wait: {error}"))?;
    let status = agents
        .first()
        .map(|agent| agent.status.clone())
        .ok_or("the wait listed no child")?;
    let accepted = accepted_requests(&mut updates)?;
    control.shutdown().await;
    root.shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    let found = Value::String(FOUND.to_owned());
    if timed_out || !matches!(&status, AgentStatus::Completed { output } if *output == found) {
        return Err(format!(
            "the child ended {status:?} (timed out: {timed_out})"
        ));
    }
    Ok(accepted)
}

fn gate_facts(gates: &Arc<MemoryGates>) -> Arc<GateFacts> {
    Arc::new(
        GateFacts::new(GateConfig {
            store: Arc::clone(gates) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: Default::default(),
                seen: Window::Turns(8),
                thinking: nanocode_gatelog::ThinkingRetention::Session,
            },
            extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
                TOOL.to_owned(),
                "exec".to_owned(),
                "wait".to_owned(),
                "spawn_agent".to_owned(),
                "submit_result".to_owned(),
            ])),
            tools: Arc::new(GateEffects),
            workspace: None,
        })
        .pin_model_boundaries(),
    )
}

async fn durable_gatelog(wire: &Wire, backend: Backend) -> Result<Vec<String>, String> {
    let gates = Arc::new(MemoryGates::new());
    let facts = gate_facts(&gates);
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let builder = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .gates(Arc::clone(&facts));
    let runtime = match backend {
        Backend::Claude => builder
            .claude(nanocode::ClaudeHarness::new(claude_client(wire)?).direct_tools_for(|_| false))
            .build(),
        Backend::Codex => builder
            .openai(nanocode::CodexHarness::new(openai(wire)?).direct_tools_for(|_| false))
            .build(),
        Backend::Gemini => builder
            .google(
                AntigravityHarness::new()
                    .direct_tools_for(|_| false)
                    .endpoint(Endpoint {
                        base_url: "http://model.sim".to_owned(),
                        auth: Auth::ApiKey("sim".to_owned()),
                        user_agent: "sim".to_owned(),
                        route: Route::GeminiApi,
                        notice: None,
                    })
                    .sender(Arc::new(wire.clone()))
                    .app_data(std::env::temp_dir().join("nanocode-sim-identified")),
            )
            .for_backend::<Gemini>()
            .model(GEMINI_MODEL)
            .build(),
    }
    .map_err(|error| format!("runtime build: {error}"))?;
    let mut updates = runtime
        .take_subagent_updates()
        .ok_or("the runtime has no subagent updates")?;
    let (root, _events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("root: {error}"))?;
    let turn = root
        .prompt(PromptRequest::new(ROOT_PROMPT))
        .await
        .map_err(|error| format!("root turn: {error}"))?;
    let result = turn
        .result()
        .await
        .map_err(|error| format!("root turn result: {error}"));
    let accepted = accepted_requests(&mut updates)?;
    root.shutdown()
        .await
        .map_err(|error| format!("root shutdown: {error}"))?;
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("runtime shutdown: {error}"))?;
    result?;
    let answered = wire.0.answered.read(Option::clone).unwrap_or_default();
    if answered.contains(UNSTARTED) || !answered.contains(FOUND) {
        let at = answered
            .find(UNSTARTED)
            .or_else(|| RESULTS.iter().find_map(|result| answered.find(result)))
            .unwrap_or_default();
        return Err(format!(
            "the root answered without the child's result: {:.300}",
            &answered[at..]
        ));
    }
    Ok(accepted)
}


async fn spawned(backend: Backend, durability: Durability, wire: &Wire) -> Result<(), String> {
    let accepted = match durability {
        Durability::Bare => bare(wire, backend).await?,
        Durability::GateLog => durable_gatelog(wire, backend).await?,
    };
    let tasks = wire.0.tasks.load(Ordering::Acquire);
    if tasks != 1 {
        return Err(format!(
            "the child's task reached the model {tasks} times instead of once"
        ));
    }
    let after_receipt = wire.0.after_receipt.load(Ordering::Acquire);
    if backend.ends_submitted_turns() && after_receipt != 0 {
        return Err(format!(
            "submitted_turn_continued: the child asked the model {after_receipt} more times after its submit_result was accepted"
        ));
    }
    if !accepted.iter().any(|id| id.starts_with(TASK_REQUEST)) {
        return Err(format!(
            "the child accepted its task without its request id, accepting {accepted:?}"
        ));
    }
    Ok(())
}

pub(super) fn simulate_case(seed: u64, backend: Backend, durability: Durability) -> (Vec<String>, u64) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let wire = Wire(Arc::new(Model {
        backend,
        calls: AtomicU64::new(0),
        tasks: AtomicU64::new(0),
        after_receipt: AtomicU64::new(0),
        answered: Atom::new(None),
    }));
    let (ended, result) = epoch(
        seed,
        &clock,
        &format!("host_interrupt identified {backend:?} {durability:?}"),
        spawned(backend, durability, &wire),
    );
    let calls = wire.0.calls.load(Ordering::Acquire);
    let wrong = match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => Vec::new(),
        (Ended::Finished, Some(Err(error))) => vec![error],
        (ended, _) => vec![format!("ended {ended:?} without a result")],
    };
    (wrong, calls)
}
