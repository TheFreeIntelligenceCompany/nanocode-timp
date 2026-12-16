use std::{collections::VecDeque, future::Future, path::PathBuf, pin::Pin, sync::Arc};

use nanocode::{
    BackendId, BackendKind, ForkRequest, FunctionHandler, FunctionTool, ImageHistory, Nanocode,
    PromptRequest, Thinking, Tools,
    antigravity::{AntigravityHarness, Auth, Endpoint, GoogleBuilder, Route},
};
use nanocode_backend_antigravity::AntigravityExtract;
use nanocode_backend_antigravity_client::{
    BodyFacts, Client, ContentsBody, RetryPolicy, Trajectory,
};
use nanocode_durability::MemoryBlobStore;
use nanocode_gatelog::{Codec, Key, MemoryGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_http::{
    StatusCode,
    header::HeaderMap,
    layer::{BoxFuture, Error as HttpError, Request, Response, Sender},
};
use nanocode_sync::Atom;
use nanocode_tool_host::effects::{EffectClass, Recovered};
use nanocode_tool_runtime::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
    contract::{ToolOutputBody, ToolOutputContent},
};
use serde_json::{Map, Value, json};

use crate::{
    executor::{Clock, Ended, Executor, Task},
    host,
    rng::{Rng, fnv},
    sqlstore::SimSql,
    steercarry::event_stream,
};

use super::{PromptCacheMutation, PromptCacheStats};

const MODEL: &str = "gemini-4-neon";
const DONE: &str = "done";

#[derive(Clone, Copy)]
struct Gemini;

impl BackendKind for Gemini {
    type Model = &'static str;

    fn backend_id() -> BackendId {
        BackendId::new(nanocode::antigravity::FAMILY)
    }

    fn model_id(model: &Self::Model) -> &str {
        model
    }
}

struct NoEffects;

impl nanocode_gates::Tools for NoEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::None
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        _key: &'a Key,
    ) -> nanocode::HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async { Ok(Recovered::NotDispatched) })
    }
}

struct DummyHandler;

impl FunctionHandler for DummyHandler {
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let name = name.to_owned();
        Box::pin(async move { Ok(Value::String(format!("ok:{name}"))) })
    }
}

struct PdfTool {
    file_data: String,
}

impl Tool for PdfTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            "fetch_pdf",
            "Return a PDF document attachment",
            json!({
                "type": "object",
                "properties": {
                    "n": { "type": "integer" }
                }
            }),
        )
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        _context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let file_data = self.file_data.clone();
        Box::pin(async move {
            let n = match input {
                ToolInput::Function(raw) => serde_json::from_str::<Value>(raw.get())
                    .ok()
                    .and_then(|v| v["n"].as_u64())
                    .unwrap_or(0),
                _ => 0,
            };
            let mut output = ToolOutput::text("");
            output.output = ToolOutputBody::Content(vec![
                ToolOutputContent::InputText {
                    text: format!("pdf-{n}"),
                },
                ToolOutputContent::InputFile { file_data },
            ]);
            Ok(output)
        })
    }
}

struct ScriptedGeminiSender {
    replies: Atom<VecDeque<Vec<Value>>>,
    bodies: Atom<Vec<Value>>,
}

impl ScriptedGeminiSender {
    fn new(replies: Vec<Vec<Value>>) -> Self {
        Self {
            replies: Atom::new(VecDeque::from(replies)),
            bodies: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<Value> {
        (*self.bodies.get()).clone()
    }
}

fn gemini_sse_response(parts: Vec<Value>) -> Response {
    let chunk = json!({
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 16, "candidatesTokenCount": 8, "totalTokenCount": 24},
        "modelVersion": MODEL,
    });
    let payload = format!("data: {chunk}\n\n");
    Response::new(
        StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::once(async move {
            Ok(payload.into_bytes())
        })),
    )
}

impl Sender for ScriptedGeminiSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            let raw = request.body.collect().await?;
            let body: Value = serde_json::from_slice(&raw)
                .map_err(|error| HttpError::new(format!("invalid gemini request json: {error}")))?;
            self.bodies.update(|seen| seen.push(body.clone()));
            let parts = self
                .replies
                .update(VecDeque::pop_front)
                .unwrap_or_else(|| vec![json!({"text": DONE})]);
            if request.url.contains("streamGenerateContent") {
                Ok(gemini_sse_response(parts))
            } else {
                let chunk = json!({
                    "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
                    "usageMetadata": {"promptTokenCount": 16, "candidatesTokenCount": 8, "totalTokenCount": 24},
                    "modelVersion": MODEL,
                })
                .to_string();
                Ok(Response::new(
                    StatusCode::OK,
                    nanocode_http::header::HeaderMap::new(),
                    Box::pin(nanocode_sync::stream::once(async move {
                        Ok(chunk.into_bytes())
                    })),
                ))
            }
        })
    }
}

struct SubscriptionCaptureSender {
    bodies: Atom<Vec<Value>>,
}

impl SubscriptionCaptureSender {
    fn new() -> Self {
        Self {
            bodies: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<Value> {
        (*self.bodies.get()).clone()
    }
}

impl Sender for SubscriptionCaptureSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            let raw = request.body.collect().await?;
            let body: Value = serde_json::from_slice(&raw).map_err(|error| {
                HttpError::new(format!("invalid subscription request json: {error}"))
            })?;
            self.bodies.update(|seen| seen.push(body.clone()));
            let payload = json!({
                "response": {
                    "candidates": [{"finishReason": "STOP"}]
                }
            });
            let streaming = request.url.contains("streamGenerateContent");
            let (headers, bytes) = if streaming {
                (event_stream(), format!("data: {payload}\n\n"))
            } else {
                (HeaderMap::new(), payload.to_string())
            };
            Ok(Response::new(
                StatusCode::OK,
                headers,
                Box::pin(nanocode_sync::stream::once(async move {
                    Ok(bytes.into_bytes())
                })),
            ))
        })
    }
}

fn run_sim<T>(
    seed: u64,
    clock: &Arc<Clock>,
    label: &str,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let result = std::cell::RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, label));
    let task: Task<'_> = Box::pin(async {
        result.replace(Some(work.await));
    });
    let deadline = clock.now_ns().saturating_add(60_000_000_000);
    let ended = executor.run(vec![task], Some(deadline));
    drop(executor);
    loop {
        let spawned = host::spawned();
        if spawned.is_empty() {
            break;
        }
        drop(spawned);
    }
    match (ended, result.into_inner()) {
        (Ended::Finished, Some(res)) => res,
        (other, Some(Err(err))) => Err(format!("{label} ended {other:?}: {err}")),
        (other, _) => Err(format!("{label} did not finish cleanly: {other:?}")),
    }
}

fn open_gatelog(gates: &Arc<MemoryGates>) -> Arc<GateFacts> {
    Arc::new(
        GateFacts::new(GateConfig {
            store: Arc::clone(gates) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: Default::default(),
                seen: Window::Turns(8),
                thinking: ThinkingRetention::Session,
            },
            extract: Arc::new(AntigravityExtract::new(Vec::new())),
            tools: Arc::new(NoEffects),
            workspace: None,
        })
        .pin_model_boundaries(),
    )
}

fn agy_harness(
    sender: Arc<dyn Sender>,
    app_data: PathBuf,
    direct: bool,
    clearing: Option<(u32, u64)>,
) -> AntigravityHarness {
    let harness = AntigravityHarness::new()
        .direct_tools_for(move |_| direct)
        .endpoint(Endpoint {
            base_url: "http://model.sim".to_owned(),
            auth: Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route: Route::GeminiApi,
            notice: None,
        })
        .sender(sender)
        .app_data(app_data);
    match clearing {
        Some((keep, threshold)) => harness.tool_result_clearing(keep, threshold),
        None => harness,
    }
}

fn sim_workspace(seed: u64, tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("nanocode-sim-agy-pc-{tag}-{seed}"))
}

fn sim_uuid(rng: &mut Rng) -> String {
    let a = rng.draw();
    let b = rng.draw();
    format!(
        "{:08x}-{:04x}-7{:03x}-8{:03x}-{:012x}",
        (a >> 32) as u32,
        ((a >> 16) & 0xffff) as u16,
        (a & 0x0fff) as u16,
        ((b >> 48) & 0x0fff) as u16,
        b & 0x0000_ffff_ffff_ffff,
    )
}

fn shuffle<T>(rng: &mut Rng, items: &mut [T]) {
    let n = items.len();
    for i in (1..n).rev() {
        let j = (rng.draw() as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn base64_from_rng(rng: &mut Rng, len: usize) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(len);
    let mut bits: u64 = 0;
    let mut avail: u32 = 0;
    for _ in 0..len {
        if avail < 6 {
            bits = rng.draw();
            avail = 64;
        }
        let idx = (bits & 0x3f) as usize;
        bits >>= 6;
        avail -= 6;
        out.push(ALPHABET[idx] as char);
    }
    out
}

fn check_resume_rebuilds_prefix(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0001, "agy");
    let session_id = sim_uuid(&mut rng);
    let inst_v1 = format!("AGY_INST_V1_{:016x}", rng.draw());
    let inst_v2 = format!("AGY_INST_V2_{:016x}", rng.draw());
    let desc_v1 = format!("Probe tool description v1 {:08x}", rng.draw() as u32);
    let desc_v2 = format!("Probe tool description v2 {:08x}", rng.draw() as u32);
    let prompt_1 = format!("turn1 payload {:08x}", rng.draw() as u32);
    let prompt_2 = format!("turn2 payload {:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0001, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = sim_workspace(seed, "resume-ws");
    let app_data = sim_workspace(seed, "resume-app");

    let body1 = run_sim(seed, &clock, "agy_resume_turn1", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let inst_v1 = inst_v1.clone();
        let desc_v1 = desc_v1.clone();
        let prompt_1 = prompt_1.clone();
        let workspace = workspace.clone();
        let app_data = app_data.clone();
        async move {
            let sender = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": DONE})]]));
            let tools = Tools::builder()
                .without_defaults()
                .tool(FunctionTool::new(
                    "probe_tool",
                    desc_v1,
                    json!({"type": "object", "properties": {"x": {"type": "string"}}}),
                    Arc::new(DummyHandler),
                ))
                .build()
                .map_err(|e| format!("agy resume tools v1: {e}"))?;
            let facts = open_gatelog(&gates);
            let runtime = Nanocode::builder()
                .tools(tools)
                .instructions(inst_v1)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .google(agy_harness(
                    Arc::clone(&sender) as Arc<dyn Sender>,
                    app_data,
                    true,
                    None,
                ))
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("agy resume runtime v1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("agy resume spawn v1: {e}"))?;
            let result = agent
                .prompt(PromptRequest::new(prompt_1).request_id("agy-resume-t1"))
                .await
                .map_err(|e| format!("agy resume prompt1: {e}"))?
                .result()
                .await
                .map_err(|e| format!("agy resume result1: {e}"))?;
            agent
                .shutdown()
                .await
                .map_err(|e| format!("agy resume shutdown1: {e}"))?;
            if result.final_message != DONE {
                return Err(format!(
                    "agy resume turn1 unexpected reply: {:?}",
                    result.final_message
                ));
            }
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "agy resume turn1 captured no wire body".to_owned())
        }
    })?;

    let body2 = run_sim(seed, &clock, "agy_resume_turn2", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let inst_v2 = inst_v2.clone();
        let desc_v2 = desc_v2.clone();
        let prompt_2 = prompt_2.clone();
        let workspace = workspace.clone();
        let app_data = app_data.clone();
        async move {
            let sender = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": DONE})]]));
            let tools = Tools::builder()
                .without_defaults()
                .tool(FunctionTool::new(
                    "probe_tool",
                    desc_v2,
                    json!({"type": "object", "properties": {"x": {"type": "string"}, "y": {"type": "integer"}}}),
                    Arc::new(DummyHandler),
                ))
                .tool(FunctionTool::new(
                    "extra_after_resume",
                    "Added only after cold resume",
                    json!({"type": "object", "properties": {}}),
                    Arc::new(DummyHandler),
                ))
                .build()
                .map_err(|e| format!("agy resume tools v2: {e}"))?;
            let facts = open_gatelog(&gates);
            let runtime = Nanocode::builder()
                .tools(tools)
                .instructions(inst_v2)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .google(agy_harness(
                    Arc::clone(&sender) as Arc<dyn Sender>,
                    app_data,
                    true,
                    None,
                ))
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("agy resume runtime v2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("agy resume spawn v2: {e}"))?;
            let result = agent
                .prompt(PromptRequest::new(prompt_2).request_id("agy-resume-t2"))
                .await
                .map_err(|e| format!("agy resume prompt2: {e}"))?
                .result()
                .await
                .map_err(|e| format!("agy resume result2: {e}"))?;
            agent
                .shutdown()
                .await
                .map_err(|e| format!("agy resume shutdown2: {e}"))?;
            if result.final_message != DONE {
                return Err(format!(
                    "agy resume turn2 unexpected reply: {:?}",
                    result.final_message
                ));
            }
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "agy resume turn2 captured no wire body".to_owned())
        }
    })?;

    let sys1 = serde_json::to_string(&body1["systemInstruction"]).map_err(|e| e.to_string())?;
    let sys2 = serde_json::to_string(&body2["systemInstruction"]).map_err(|e| e.to_string())?;
    if sys1 != sys2 {
        return Err(
            "agy_resume_rebuilds_prefix: Turn 2 systemInstruction diverged from Turn 1 after cold GateLog resume"
                .to_owned(),
        );
    }
    if !sys1.contains(&inst_v1) || sys2.contains(&inst_v2) {
        return Err(
            "agy_resume_rebuilds_prefix: pinned systemInstruction did not keep Turn 1 instructions"
                .to_owned(),
        );
    }
    let tools1 = serde_json::to_string(&body1["tools"]).map_err(|e| e.to_string())?;
    let tools2 = serde_json::to_string(&body2["tools"]).map_err(|e| e.to_string())?;
    if tools1 != tools2 {
        return Err(
            "agy_resume_rebuilds_prefix: Turn 2 functionDeclarations diverged from Turn 1 after cold GateLog resume"
                .to_owned(),
        );
    }
    if !tools1.contains(&desc_v1) || tools2.contains("extra_after_resume") {
        return Err(
            "agy_resume_rebuilds_prefix: Turn 2 functionDeclarations leaked post-resume tool changes"
                .to_owned(),
        );
    }

    let trailing_user_has_system_msg = body2["contents"]
        .as_array()
        .and_then(|contents| contents.last())
        .and_then(|last| last["parts"].as_array())
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                part["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("<SYSTEM_MESSAGE>"))
            })
        });
    if !trailing_user_has_system_msg {
        return Err(
            "agy_resume_rebuilds_prefix: Turn 2 did not deliver prefix drift as a trailing <SYSTEM_MESSAGE> user part"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, sys1.as_bytes());
    *digest = fnv(*digest, tools1.as_bytes());
    stats.antigravity_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_fork_prefix_diverges(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0002, "agy");
    let parent_session = sim_uuid(&mut rng);
    let instructions = format!("AGY_FORK_INST_{:016x}", rng.draw());
    let parent_prompt = format!("parent prompt {:08x}", rng.draw() as u32);
    let fork_prompt = format!("fork prompt {:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0002, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = sim_workspace(seed, "fork-ws");
    let app_data = sim_workspace(seed, "fork-app");

    let (parent_body, fork_body, fork_session) = run_sim(seed, &clock, "agy_fork_prefix", {
        let parent_session = parent_session.clone();
        async move {
            let sender = Arc::new(ScriptedGeminiSender::new(vec![
                vec![json!({"text": DONE})],
                vec![json!({"text": DONE})],
            ]));
            let facts = open_gatelog(&gates);
            let runtime = Nanocode::builder()
                .instructions(instructions)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .google(agy_harness(
                    Arc::clone(&sender) as Arc<dyn Sender>,
                    app_data,
                    true,
                    None,
                ))
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("agy fork runtime build: {e}"))?;
            let (parent, _events) = runtime
                .spawn()
                .session_id(parent_session.clone())
                .build()
                .await
                .map_err(|e| format!("agy fork parent spawn: {e}"))?;
            let parent_turn = parent
                .prompt(PromptRequest::new(parent_prompt).request_id("agy-fork-parent"))
                .await
                .map_err(|e| format!("agy fork parent prompt: {e}"))?
                .result()
                .await
                .map_err(|e| format!("agy fork parent result: {e}"))?;
            if parent_turn.final_message != DONE {
                return Err(format!(
                    "agy fork parent unexpected reply: {:?}",
                    parent_turn.final_message
                ));
            }

            let (fork, _fork_events) = parent
                .fork(ForkRequest::latest())
                .await
                .map_err(|e| format!("agy fork() failed: {e}"))?;
            let fork_session = fork.session_id().to_owned();
            let fork_turn = fork
                .prompt(PromptRequest::new(fork_prompt).request_id("agy-fork-child"))
                .await
                .map_err(|e| format!("agy fork child prompt: {e}"))?
                .result()
                .await
                .map_err(|e| format!("agy fork child result: {e}"))?;
            if fork_turn.final_message != DONE {
                return Err(format!(
                    "agy fork child unexpected reply: {:?}",
                    fork_turn.final_message
                ));
            }
            fork.shutdown()
                .await
                .map_err(|e| format!("agy fork child shutdown: {e}"))?;
            parent
                .shutdown()
                .await
                .map_err(|e| format!("agy fork parent shutdown: {e}"))?;

            let mut bodies = sender.captured();
            if bodies.len() != 2 {
                return Err(format!(
                    "agy fork expected 2 requests, got {}",
                    bodies.len()
                ));
            }
            let fork_body = bodies.pop().expect("second body");
            let parent_body = bodies.pop().expect("first body");
            Ok((parent_body, fork_body, fork_session))
        }
    })?;

    if fork_session == parent_session {
        return Err("agy_fork_prefix_diverges: fork did not mint a distinct session_id".to_owned());
    }

    let parent_sys =
        serde_json::to_string(&parent_body["systemInstruction"]).map_err(|e| e.to_string())?;
    let fork_sys =
        serde_json::to_string(&fork_body["systemInstruction"]).map_err(|e| e.to_string())?;
    if parent_sys != fork_sys {
        return Err(
            "agy_fork_prefix_diverges: fork systemInstruction diverged from parent".to_owned(),
        );
    }

    let parent_tools = serde_json::to_string(&parent_body["tools"]).map_err(|e| e.to_string())?;
    let fork_tools = serde_json::to_string(&fork_body["tools"]).map_err(|e| e.to_string())?;
    if parent_tools != fork_tools {
        return Err(
            "agy_fork_prefix_diverges: fork functionDeclarations diverged from parent".to_owned(),
        );
    }

    *digest = fnv(*digest, parent_sys.as_bytes());
    *digest = fnv(*digest, parent_tools.as_bytes());
    stats.antigravity_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_subscription_session_constant(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0003, "agy");
    let project = format!("sim-proj-{:08x}", rng.draw() as u32);
    let cascade_a = sim_uuid(&mut rng);
    let mut cascade_b = sim_uuid(&mut rng);
    if cascade_a == cascade_b {
        cascade_b.push_str("-b");
    }
    let traj_a = sim_uuid(&mut rng);
    let traj_b = sim_uuid(&mut rng);

    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0003, &clock);

    let captured = run_sim(seed, &clock, "agy_subscription_session", async move {
        let sender = Arc::new(SubscriptionCaptureSender::new());
        let route = Route::Antigravity { project };
        let endpoint = Endpoint {
            base_url: "https://gemini.test".to_owned(),
            auth: Auth::None,
            user_agent: route.user_agent().to_owned(),
            route,
            notice: None,
        };
        let client = Client::new(endpoint, Arc::clone(&sender) as Arc<dyn Sender>)
            .with_retry(RetryPolicy::NONE);

        for (cascade, traj) in [
            (&cascade_a, &traj_a),
            (&cascade_b, &traj_b),
            (&cascade_a, &traj_a),
        ] {
            let body = ContentsBody::new(Arc::new(Vec::new()), None, "]}".to_owned());
            let facts = BodyFacts {
                thinking_level: false,
                trajectory: Some(Trajectory {
                    cascade: cascade.clone(),
                    id: traj.clone(),
                    step: 0,
                }),
            };
            client
                .stream_contents(MODEL, body, &facts, &mut |_| {})
                .await
                .map_err(|e| format!("subscription stream_contents: {e}"))?;
        }

        for (cascade, traj) in [(&cascade_a, &traj_a), (&cascade_b, &traj_b)] {
            let raw = json!({
                "contents": [],
                "labels": {
                    "cascade_id": cascade,
                    "trajectory_id": traj,
                    "last_step_index": "0",
                }
            })
            .to_string();
            client
                .generate(MODEL, &raw)
                .await
                .map_err(|e| format!("subscription generate: {e}"))?;
        }

        Ok(sender.captured())
    })?;

    if captured.len() != 5 {
        return Err(format!(
            "agy_subscription_session_constant: expected 5 requests, got {}",
            captured.len()
        ));
    }

    let extract_sid = |idx: usize| -> Result<String, String> {
        captured[idx]
            .pointer("/request/sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                format!(
                    "agy_subscription_session_constant: request[{idx}] missing /request/sessionId"
                )
            })
    };

    let stream_a = extract_sid(0)?;
    let stream_b = extract_sid(1)?;
    let stream_a2 = extract_sid(2)?;
    let gen_a = extract_sid(3)?;
    let gen_b = extract_sid(4)?;

    if stream_a == stream_b {
        return Err(format!(
            "agy_subscription_session_constant: distinct cascade IDs produced constant stream sessionId {stream_a:?}"
        ));
    }
    if stream_a != stream_a2 {
        return Err(format!(
            "agy_subscription_session_constant: same cascade ID produced nondeterministic sessionId ({stream_a:?} vs {stream_a2:?})"
        ));
    }
    if gen_a == gen_b {
        return Err(format!(
            "agy_subscription_session_constant: distinct cascade IDs produced constant generate sessionId {gen_a:?}"
        ));
    }
    if gen_a != stream_a || gen_b != stream_b {
        return Err(format!(
            "agy_subscription_session_constant: generate vs stream sessionId mismatch ({gen_a:?}/{stream_a:?}, {gen_b:?}/{stream_b:?})"
        ));
    }

    *digest = fnv(*digest, stream_a.as_bytes());
    *digest = fnv(*digest, stream_b.as_bytes());
    stats.antigravity_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn build_tool_schema(rng: &mut Rng, idx: usize) -> Value {
    let mut keys = vec!["zebra", "alpha", "middle", "delta"];
    shuffle(rng, &mut keys);
    let mut props = Map::new();
    for key in keys {
        props.insert(
            format!("{key}_{idx}"),
            json!({
                "type": "string",
                "description": format!("field {key} for tool {idx}")
            }),
        );
    }
    let mut root = Map::new();
    root.insert("type".to_owned(), Value::String("object".to_owned()));
    root.insert("properties".to_owned(), Value::Object(props));
    Value::Object(root)
}

fn check_tools_order_shuffled(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0004, "agy");
    let base_names = [
        "AAA_custom",
        "zebra_custom",
        "alpha_custom",
        "mango_custom",
        "delta_custom",
        "omega_custom",
        "kappa_custom",
    ];
    let mut specs_a: Vec<(String, String, Value)> = base_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            (
                format!("{name}_{:04x}", rng.draw() as u16),
                format!("Custom tool {name} #{i}"),
                build_tool_schema(&mut rng, i),
            )
        })
        .collect();
    let mut specs_b = specs_a.clone();
    shuffle(&mut rng, &mut specs_a);
    shuffle(&mut rng, &mut specs_b);
    if specs_a.iter().zip(specs_b.iter()).all(|(a, b)| a.0 == b.0) {
        specs_b.swap(0, 1);
    }

    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0004, &clock);
    let workspace = sim_workspace(seed, "tools-ws");
    let app_data = sim_workspace(seed, "tools-app");

    let run_order = |label: &str, specs: Vec<(String, String, Value)>| -> Result<Value, String> {
        let workspace = workspace.clone();
        let app_data = app_data.clone();
        let clock_inner = Arc::clone(&clock);
        run_sim(seed, &clock, label, async move {
            let sender = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": DONE})]]));
            let mut tb = Tools::builder()
                .without_defaults()
                .exposure(nanocode_tool_host::ToolExposure::DirectOnly);
            tb = tb.tool(FunctionTool::new(
                "read_file",
                "Read the contents of a text, image, pdf, video, or audio file. Each read returns at most 800 lines or 46080 bytes.",
                json!({"type": "object", "properties": {"Path": {"type": "string"}}, "required": ["Path"]}),
                Arc::new(DummyHandler),
            ));
            for (name, desc, schema) in specs {
                tb = tb.tool(FunctionTool::new(
                    name,
                    desc,
                    schema,
                    Arc::new(DummyHandler),
                ));
            }
            let tools = tb.build().map_err(|e| format!("tools build: {e}"))?;
            let kv = SimSql::open(seed, &clock_inner);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let runtime = Nanocode::builder()
                .tools(tools)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .durability(store)
                .google(agy_harness(
                    Arc::clone(&sender) as Arc<dyn Sender>,
                    app_data,
                    true,
                    None,
                ))
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("agy tools order runtime: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .build()
                .await
                .map_err(|e| format!("agy tools order spawn: {e}"))?;
            agent
                .prompt(PromptRequest::new("hello").request_id("agy-tools-order"))
                .await
                .map_err(|e| format!("agy tools order prompt: {e}"))?
                .result()
                .await
                .map_err(|e| format!("agy tools order result: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "agy tools order captured no body".to_owned())
        })
    };

    let body_a = run_order("agy_tools_order_a", specs_a)?;
    let body_b = run_order("agy_tools_order_b", specs_b)?;

    let decls_a = serde_json::to_string(&body_a["tools"]).map_err(|e| e.to_string())?;
    let decls_b = serde_json::to_string(&body_b["tools"]).map_err(|e| e.to_string())?;
    if decls_a != decls_b {
        return Err(
            "agy_tools_order_shuffled: functionDeclarations differed when registering the same 6 tools in two orders"
                .to_owned(),
        );
    }
    let decl_count: usize = body_a["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["functionDeclarations"].as_array().map(Vec::len))
        .sum();
    if decl_count < 7 {
        return Err(format!(
            "agy_tools_order_shuffled: expected >= 7 functionDeclarations, got {decl_count}"
        ));
    }
    let decl_names: Vec<&str> = body_a["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            entry["functionDeclarations"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .filter_map(|decl| decl["name"].as_str())
        .collect();
    let read_pos = decl_names.iter().position(|n| *n == "read_file");
    let aaa_pos = decl_names.iter().position(|n| n.starts_with("AAA_custom"));
    if let (Some(r), Some(a)) = (read_pos, aaa_pos)
        && a < r
    {
        return Err(format!(
            "agy_tools_order_shuffled: extra declaration appeared before builtin Read: {decl_names:?}"
        ));
    }

    *digest = fnv(*digest, decls_a.as_bytes());
    stats.antigravity_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_clearing_media_estimate_diverges(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0005, "agy");
    // 8000 base64 chars -> unmutated estimate = 1024; mutated inline estimate = 8000/4 + 256 = 2256.
    // With keep=1 and threshold=1500:
    //   Call 2 (1 eligible PDF): unmutated=1024 < 1500 (not cleared); mutated inline=2256 >= 1500 (cleared!) vs BlobUrl=1024 (not cleared).
    //   Call 3 (2 eligible PDFs): unmutated=2048 >= 1500 (both cleared!).
    let pdf_b64 = base64_from_rng(&mut rng, 8000);
    let pdf_data_url = format!("data:application/pdf;base64,{pdf_b64}");
    let session_id = sim_uuid(&mut rng);

    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0005, &clock);
    let workspace = sim_workspace(seed, "clearing-ws");
    let app_data = sim_workspace(seed, "clearing-app");

    let run_mode = |label: &str, use_blob_store: bool| -> Result<Vec<Value>, String> {
        let pdf_data_url = pdf_data_url.clone();
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        let app_data = app_data.clone();
        let clock_inner = Arc::clone(&clock);
        run_sim(seed, &clock, label, async move {
            let sender = Arc::new(ScriptedGeminiSender::new(vec![
                vec![json!({"functionCall": {"name": "fetch_pdf", "args": {"n": 0}}})],
                vec![json!({"functionCall": {"name": "fetch_pdf", "args": {"n": 1}}})],
                vec![json!({"functionCall": {"name": "fetch_pdf", "args": {"n": 2}}})],
                vec![json!({"text": DONE})],
            ]));
            let tools = Tools::builder()
                .without_defaults()
                .tool(PdfTool {
                    file_data: pdf_data_url,
                })
                .build()
                .map_err(|e| format!("clearing media tools: {e}"))?;
            let kv = SimSql::open(seed, &clock_inner);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let mut builder = Nanocode::builder()
                .tools(tools)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .durability(store);
            if use_blob_store {
                let blobs = Arc::new(MemoryBlobStore::new());
                builder = builder.images(ImageHistory::default().with_blob_store(blobs));
            }
            let runtime = builder
                .google(agy_harness(
                    Arc::clone(&sender) as Arc<dyn Sender>,
                    app_data,
                    true,
                    Some((1, 1500)),
                ))
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("clearing media runtime: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("clearing media spawn: {e}"))?;
            let res = agent
                .prompt(PromptRequest::new("fetch 3 pdfs").request_id("agy-clearing-media"))
                .await
                .map_err(|e| format!("clearing media prompt: {e}"))?
                .result()
                .await
                .map_err(|e| format!("clearing media result: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            if res.final_message != DONE {
                return Err(format!(
                    "clearing media unexpected reply: {:?}",
                    res.final_message
                ));
            }
            Ok(sender.captured())
        })
    };

    let inline_bodies = run_mode("agy_clearing_inline", false)?;
    let blob_bodies = run_mode("agy_clearing_blob", true)?;
    if inline_bodies.len() != 4 || blob_bodies.len() != 4 {
        return Err(format!(
            "agy_clearing_media_estimate_diverges: expected 4 model calls each, got inline={} blob={}",
            inline_bodies.len(),
            blob_bodies.len()
        ));
    }

    let count_inline_pdfs = |body: &Value| -> usize {
        serde_json::to_string(&body["contents"])
            .map(|s| s.matches("application/pdf").count())
            .unwrap_or(0)
    };

    // Call 2 has 2 tool responses (keep=1 -> 1 eligible PDF = 1024 < 1500 -> neither cleared, so 2 PDFs remain).
    let call2_inline_pdfs = count_inline_pdfs(&inline_bodies[2]);
    let call2_blob_pdfs = count_inline_pdfs(&blob_bodies[2]);
    if call2_inline_pdfs != call2_blob_pdfs || call2_inline_pdfs != 2 {
        return Err(format!(
            "agy_clearing_media_estimate_diverges: Call 2 clearing decision diverged between inline ({call2_inline_pdfs} pdfs) and BlobUrl ({call2_blob_pdfs} pdfs)"
        ));
    }

    // Call 3 has 3 tool responses (keep=1 -> 2 eligible PDFs = 2048 >= 1500 -> both cleared, so only 1 kept PDF remains).
    let call3_inline_pdfs = count_inline_pdfs(&inline_bodies[3]);
    let call3_blob_pdfs = count_inline_pdfs(&blob_bodies[3]);
    if call3_inline_pdfs != call3_blob_pdfs || call3_inline_pdfs != 1 {
        return Err(format!(
            "agy_clearing_media_estimate_diverges: Call 3 clearing decision diverged between inline ({call3_inline_pdfs} pdfs) and BlobUrl ({call3_blob_pdfs} pdfs)"
        ));
    }

    let call2_inline_bytes =
        serde_json::to_string(&inline_bodies[2]["contents"]).map_err(|e| e.to_string())?;
    let call2_blob_bytes =
        serde_json::to_string(&blob_bodies[2]["contents"]).map_err(|e| e.to_string())?;
    if call2_inline_bytes != call2_blob_bytes {
        return Err(
            "agy_clearing_media_estimate_diverges: Call 2 contents wire bytes diverged between inline and BlobUrl"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, call2_inline_bytes.as_bytes());
    *digest = fnv(
        *digest,
        serde_json::to_string(&inline_bodies[3]["contents"])
            .map_err(|e| e.to_string())?
            .as_bytes(),
    );
    stats.antigravity_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}


fn expected_agy_session_hash(id: &str) -> String {
    let hash = id.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    (hash as i64).to_string()
}

fn agy_harness_with_endpoint(
    endpoint: Endpoint,
    sender: Arc<dyn Sender>,
    app_data: PathBuf,
    direct: bool,
) -> AntigravityHarness {
    AntigravityHarness::new()
        .direct_tools_for(move |_| direct)
        .endpoint(endpoint)
        .sender(sender)
        .app_data(app_data)
}

struct FuzzEchoHandler {
    chars: usize,
}

impl FunctionHandler for FuzzEchoHandler {
    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let idx = input.get("i").and_then(Value::as_u64).unwrap_or(0);
        let payload = format!("{name}:{idx}:{}", "a".repeat(self.chars));
        Box::pin(async move { Ok(Value::String(payload)) })
    }
}

fn check_upstream_thought_fuzz_and_append_only(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0006, "agy_thought_fuzz");
    let session_id = sim_uuid(&mut rng);
    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0006, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = sim_workspace(seed, "agy-fuzz-thoughts");

    let mut replies: Vec<Vec<Value>> = Vec::new();
    let mut expect_thought_kept: Vec<bool> = Vec::new();
    let mut step_shapes: Vec<u64> = Vec::new();
    let steps = 8usize;
    for i in 0..steps {
        let shape = if i < 6 {
            i as u64
        } else {
            rng.draw() % 6
        };
        step_shapes.push(shape);
        let parts = match shape {
            0 => {
                // C1: unsigned thought + signed functionCall -> drop thought
                expect_thought_kept.push(false);
                vec![
                    json!({"thought": true, "text": format!("C1_raw_{i}")}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}, "thoughtSignature": "c2lnMQ=="}),
                ]
            }
            1 => {
                // C2: unsigned thought + unsigned text + signed functionCall -> drop thought
                expect_thought_kept.push(false);
                vec![
                    json!({"thought": true, "text": format!("C2_raw_{i}")}),
                    json!({"text": format!("C2_vis_{i}")}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}, "thoughtSignature": "c2lnMg=="}),
                ]
            }
            2 => {
                // C3: signed thought + unsigned functionCall -> keep thought, move sig to fnCall
                expect_thought_kept.push(true);
                vec![
                    json!({"thought": true, "text": format!("C3_sig_{i}"), "thoughtSignature": "c2lnMw=="}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}}),
                ]
            }
            3 => {
                // C4: unsigned thought + unsigned functionCall -> drop thought
                expect_thought_kept.push(false);
                vec![
                    json!({"thought": true, "text": format!("C4_raw_{i}")}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}}),
                ]
            }
            4 => {
                // C6: signed thought + signed fn1 + unsigned fn2 -> keep thought, fn1 keeps own sig, fn2 stays unsigned!
                expect_thought_kept.push(true);
                vec![
                    json!({"thought": true, "text": format!("C6_sig_{i}"), "thoughtSignature": "c2lnNmE="}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}, "thoughtSignature": "c2lnNmI="}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i + 100}}}),
                ]
            }
            _ => {
                // E1: unsigned thought + signed text + signed fnCall -> keep thought (signed non-call text present)
                expect_thought_kept.push(true);
                vec![
                    json!({"thought": true, "text": format!("E1_kept_{i}")}),
                    json!({"text": format!("E1_vis_{i}"), "thoughtSignature": "c2lnMWE="}),
                    json!({"functionCall": {"name": "probe", "args": {"i": i}}, "thoughtSignature": "c2lnMWI="}),
                ]
            }
        };
        replies.push(parts);
    }
    replies.push(vec![
        json!({"thought": true, "text": "C7_final_raw"}),
        json!({"text": DONE}),
    ]);

    let sender1 = Arc::new(ScriptedGeminiSender::new(replies));
    let turn1_bodies = run_sim(seed ^ 0xa610_0006, &clock, "agy_fuzz_t1", async {
        let harness = agy_harness(Arc::clone(&sender1) as Arc<dyn Sender>, workspace.clone(), true, None);
        let tools = Tools::builder()
            .without_defaults()
            .tool(FunctionTool::new(
                "probe",
                "Return large deterministic text",
                json!({"type": "object", "properties": {"i": {"type": "integer"}}}),
                Arc::new(FuzzEchoHandler { chars: 1_200 }),
            ))
            .build()
            .map_err(|e| e.to_string())?;
        let runtime = Nanocode::builder()
            .tools(tools)
            .runner_management(false)
            .thinking(Thinking::Low)
            .workspace(workspace.clone())
            .gates(open_gatelog(&gates))
            .google(harness)
            .for_backend::<Gemini>()
            .model(MODEL)
            .build()
            .map_err(|e| format!("agy fuzz runtime1: {e}"))?;
        let (agent, _events) = runtime
            .spawn()
            .session_id(session_id.clone())
            .build()
            .await
            .map_err(|e| format!("agy fuzz spawn1: {e}"))?;
        let res = agent
            .prompt(PromptRequest::new("fuzz upstream thoughts").request_id("agy-fuzz-1"))
            .await
            .map_err(|e| e.to_string())?
            .result()
            .await
            .map_err(|e| e.to_string())?;
        agent.shutdown().await.map_err(|e| e.to_string())?;
        if res.final_message != DONE {
            return Err(format!("agy fuzz t1 unexpected reply: {:?}", res.final_message));
        }
        Ok(sender1.captured())
    })?;

    // Cold GateLog resume -> Turn 2!
    let sender2 = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": DONE})]]));
    let turn2_bodies = run_sim(seed ^ 0xa610_0007, &clock, "agy_fuzz_t2", async {
        let harness = agy_harness(Arc::clone(&sender2) as Arc<dyn Sender>, workspace.clone(), true, None);
        let tools = Tools::builder()
            .without_defaults()
            .tool(FunctionTool::new(
                "probe",
                "Return large deterministic text",
                json!({"type": "object", "properties": {"i": {"type": "integer"}}}),
                Arc::new(FuzzEchoHandler { chars: 1_200 }),
            ))
            .build()
            .map_err(|e| e.to_string())?;
        let runtime = Nanocode::builder()
            .tools(tools)
            .runner_management(false)
            .thinking(Thinking::Low)
            .workspace(workspace)
            .gates(open_gatelog(&gates))
            .google(harness)
            .for_backend::<Gemini>()
            .model(MODEL)
            .build()
            .map_err(|e| format!("agy fuzz runtime2: {e}"))?;
        let (agent, _events) = runtime
            .spawn()
            .session_id(session_id)
            .build()
            .await
            .map_err(|e| format!("agy fuzz spawn2: {e}"))?;
        let res = agent
            .prompt(PromptRequest::new("follow-up after cold resume").request_id("agy-fuzz-2"))
            .await
            .map_err(|e| e.to_string())?
            .result()
            .await
            .map_err(|e| e.to_string())?;
        agent.shutdown().await.map_err(|e| e.to_string())?;
        if res.final_message != DONE {
            return Err(format!("agy fuzz t2 unexpected reply: {:?}", res.final_message));
        }
        Ok(sender2.captured())
    })?;

    if turn1_bodies.len() != steps + 1 || turn2_bodies.len() != 1 {
        return Err(format!(
            "agy_fuzz: unexpected call counts t1={} t2={}",
            turn1_bodies.len(),
            turn2_bodies.len()
        ));
    }
    // 1. Assert strict append-only prefix across EVERY step in Turn 1 AND into Turn 2 cold resume (and zero premature clearing)!
    let mut all_bodies = turn1_bodies;
    all_bodies.extend(turn2_bodies);
    for w in all_bodies.windows(2) {
        let prev = w[0]["contents"].as_array().ok_or("prev contents")?;
        let cur = w[1]["contents"].as_array().ok_or("cur contents")?;
        if cur.len() < prev.len() || prev.iter().zip(cur.iter()).any(|(a, b)| a != b) {
            return Err("agy_fuzz: contents prefix was not strictly append-only".to_owned());
        }
        if serde_json::to_string(cur)
            .unwrap_or_default()
            .contains("[Old tool result content cleared]")
        {
            return Err("agy_fuzz: default harness cleared tool results instead of matching upstream append-only".to_owned());
        }
    }
    // 2. Verify EVERY model message in Turn 2 matches exact upstream agy 1.5.30 thought/signature rules!
    let final_contents = all_bodies.last().ok_or("empty")?["contents"]
        .as_array()
        .ok_or("final contents")?;
    let model_msgs: Vec<&Value> = final_contents
        .iter()
        .filter(|c| c.get("role").and_then(Value::as_str) == Some("model"))
        .collect();
    if model_msgs.len() != steps + 1 {
        return Err(format!(
            "agy_fuzz: expected {} model messages, got {}",
            steps + 1,
            model_msgs.len()
        ));
    }
    for (i, msg) in model_msgs.iter().take(steps).enumerate() {
        let parts = msg["parts"].as_array().ok_or("model parts")?;
        let has_thought = parts
            .iter()
            .any(|p| p.get("thought").and_then(Value::as_bool) == Some(true));
        if has_thought != expect_thought_kept[i] {
            return Err(format!(
                "agy_raw_thoughts_echoed: step {i} (shape {}) has_thought={has_thought}, expected {}",
                step_shapes[i], expect_thought_kept[i]
            ));
        }
        if step_shapes[i] == 4 {
            // C6: fn2 (parts[2]) must NOT receive leaked carry signature!
            if parts.len() != 3 || parts[2].get("thoughtSignature").is_some() {
                return Err(format!(
                    "agy_fuzz C6: carried thoughtSignature leaked onto second functionCall: {:?}",
                    parts
                ));
            }
        }
    }
    // C7 final turn: unsigned thought dropped!
    let c7_parts = model_msgs[steps]["parts"].as_array().ok_or("c7 parts")?;
    if c7_parts
        .iter()
        .any(|p| p.get("thought").and_then(Value::as_bool) == Some(true))
    {
        return Err(format!(
            "agy_raw_thoughts_echoed: C7 unsigned thought echoed on final text turn: {c7_parts:?}"
        ));
    }

    *digest = fnv(
        *digest,
        serde_json::to_string(final_contents).map_err(|e| e.to_string())?.as_bytes(),
    );
    stats.antigravity_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += steps as u64 + 1;
    Ok(())
}

fn check_all_routes_upstream_session_and_labels(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0xa610_0008, "agy_all_routes");
    let raw_session = format!("Sess_{}", sim_uuid(&mut rng).to_uppercase());
    let expected_hash = expected_agy_session_hash(&raw_session);
    let expected_vertex_label: String = raw_session
        .chars()
        .map(|c| {
            let l = c.to_ascii_lowercase();
            if l.is_ascii_lowercase() || l.is_ascii_digit() || l == '-' || l == '_' {
                l
            } else {
                '-'
            }
        })
        .take(63)
        .collect();

    let routes: Vec<(&str, Endpoint)> = vec![
        (
            "gemini_api_default",
            Endpoint {
                route: Route::GeminiApi,
                base_url: "https://generativelanguage.googleapis.com".to_owned(),
                auth: Auth::ApiKey("sim-key".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
        ),
        (
            "gemini_api_custom",
            Endpoint {
                route: Route::GeminiApi,
                base_url: "https://custom-proxy.example.test".to_owned(),
                auth: Auth::ApiKey("sim-key".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
        ),
        (
            "vertex",
            Endpoint {
                route: Route::Vertex {
                    project: "sim-proj".to_owned(),
                    location: "global".to_owned(),
                },
                base_url: "https://aiplatform.googleapis.com".to_owned(),
                auth: Auth::Bearer("sim-token".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
        ),
        (
            "vertex_express",
            Endpoint {
                route: Route::VertexExpress,
                base_url: "https://aiplatform.googleapis.com".to_owned(),
                auth: Auth::ApiKey("sim-express-key".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
        ),
        (
            "gateway",
            Endpoint {
                route: Route::Gateway,
                base_url: "https://gateway.example.test".to_owned(),
                auth: Auth::ApiKey("sim-gw-key".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
        ),
    ];

    for (label, endpoint) in routes {
        let clock = Clock::new();
        host::enter(seed ^ 0xa610_0008, &clock);
        let gates = Arc::new(MemoryGates::new());
        let workspace = sim_workspace(seed, label);
        let sender = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": DONE})]]));
        let captured = run_sim(seed ^ 0xa610_0008, &clock, label, async {
            let harness = agy_harness_with_endpoint(
                endpoint,
                Arc::clone(&sender) as Arc<dyn Sender>,
                workspace.clone(),
                true,
            );
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let runtime = Nanocode::builder()
                .tools(tools)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(open_gatelog(&gates))
                .google(harness)
                .for_backend::<Gemini>()
                .model(MODEL)
                .build()
                .map_err(|e| format!("{label} runtime: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(raw_session.clone())
                .build()
                .await
                .map_err(|e| format!("{label} spawn: {e}"))?;
            let _ = agent
                .prompt(PromptRequest::new("route parity check").request_id(label))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            Ok(sender.captured())
        })?;
        let body = captured.first().ok_or_else(|| format!("{label}: no request"))?;
        match label {
            "gemini_api_default" => {
                if body.get("sessionId").and_then(Value::as_str) != Some(expected_hash.as_str()) {
                    return Err(format!(
                        "agy_gemini_api_session_id_omitted: default GeminiApi missing expected sessionId {expected_hash:?}, got {:?}",
                        body.get("sessionId")
                    ));
                }
            }
            "gemini_api_custom" => {
                if body.get("sessionId").is_some() {
                    return Err(format!(
                        "agy_all_routes: custom GEMINI_BASE_URL must omit sessionId, got {:?}",
                        body.get("sessionId")
                    ));
                }
            }
            "vertex" => {
                if body.get("sessionId").is_some() {
                    return Err(format!(
                        "agy_all_routes: Vertex must omit top-level sessionId, got {:?}",
                        body.get("sessionId")
                    ));
                }
                let conv = body.pointer("/labels/conversation_id").and_then(Value::as_str);
                if conv != Some(expected_vertex_label.as_str()) {
                    return Err(format!(
                        "agy_vertex_conversation_label_omitted: Vertex expected labels.conversation_id={expected_vertex_label:?}, got {:?}",
                        body.get("labels")
                    ));
                }
                if body.pointer("/labels/model_enum").is_some() {
                    return Err(format!(
                        "agy_all_routes: Vertex emitted invalid gateway labels: {:?}",
                        body.get("labels")
                    ));
                }
            }
            "vertex_express" => {
                if body.get("sessionId").is_some() || body.get("labels").is_some() {
                    return Err(format!(
                        "agy_all_routes: VertexExpress must omit sessionId and labels: {body}"
                    ));
                }
            }
            "gateway" => {
                if body.pointer("/labels/trajectory_source").and_then(Value::as_str)
                    != Some("CORTEX_TRAJECTORY_SOURCE_CLI")
                {
                    return Err(format!(
                        "agy_gateway_trajectory_source_omitted: Gateway missing trajectory_source label: {:?}",
                        body.get("labels")
                    ));
                }
            }
            _ => {}
        }
        *digest = fnv(*digest, body.to_string().as_bytes());
    }

    // Also verify Antigravity Client::generate on default GeminiApi injects the exact same sessionId!
    let gen_sender = Arc::new(ScriptedGeminiSender::new(vec![vec![json!({"text": "ok"})]]));
    let clock = Clock::new();
    host::enter(seed ^ 0xa610_0009, &clock);
    let gen_captured = run_sim(seed ^ 0xa610_0009, &clock, "gemini_api_generate_sid", async {
        let client = Client::new(
            Endpoint {
                route: Route::GeminiApi,
                base_url: "https://generativelanguage.googleapis.com".to_owned(),
                auth: Auth::ApiKey("sim-key".to_owned()),
                user_agent: "sim".to_owned(),
                notice: None,
            },
            Arc::clone(&gen_sender) as Arc<dyn Sender>,
        );
        let req = json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "labels": {"cascade_id": raw_session}
        })
        .to_string();
        let _ = client
            .generate(MODEL, &req)
            .await
            .map_err(|e| format!("generate failed: {e}"))?;
        Ok(gen_sender.captured())
    })?;
    if gen_captured
        .first()
        .and_then(|body| body.get("sessionId"))
        .and_then(Value::as_str)
        != Some(expected_hash.as_str())
    {
        return Err(format!(
            "agy_gemini_api_session_id_omitted: Client::generate on default GeminiApi missing sessionId {expected_hash:?}"
        ));
    }

    stats.antigravity_checks += 1;
    stats.cache_hits += 5;
    Ok(())
}

pub fn run(
    seed: u64,
    _mutation: PromptCacheMutation,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    check_resume_rebuilds_prefix(seed, stats, digest)?;
    check_fork_prefix_diverges(seed, stats, digest)?;
    check_subscription_session_constant(seed, stats, digest)?;
    check_tools_order_shuffled(seed, stats, digest)?;
    check_clearing_media_estimate_diverges(seed, stats, digest)?;
    check_upstream_thought_fuzz_and_append_only(seed, stats, digest)?;
    check_all_routes_upstream_session_and_labels(seed, stats, digest)?;
    Ok(())
}
