use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nanocode::{
    Agent, ForkRequest, FunctionTool, OpenAi, PromptRequest, ServiceTier, Thinking, Tools,
};
use nanocode_backend_codex::{
    BuilderBackend, CodexBuilder,
    client::{
        ContentItem, FunctionOutputBody, FunctionOutputContent, MessageRole, Model, ModelConfig,
        OpenAiAuth, PromptCacheRetention, PromptCacheTtl, ResponseItem, ResponsesHistory,
        ToolDefinition,
        responses::{JsonSchema, RenderTemplate, RequestProfile},
        session::SessionId,
        transport::{
            ChatGateway, ResponsesTransport, anthropic as codex_anthropic,
            host::{
                ConnectedHost, HostConnectRequest, HostConnection, HostConnectionMetadata,
                HostError, HostFuture, HostHttpBody, HostHttpResponse, HostMessage, HostTransport,
            },
        },
    },
    durability::{CodexDecision, CodexExtract, CodexFacts, CodexFold},
    execution::{BeforeToolCall, ExecutionFuture, ToolCallDecision, ToolCallRequest},
    sim::prefix_key_for_sim,
};
use nanocode_durability::{
    DurableAgentExt, DurableSession, SharedStore, StateStore,
    facts::{DurableFold, Fact, Input, InputKind, ModelOut, OwnedFact},
};
use nanocode_gatelog::{AtRisk, Codec, MemoryGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, SharedGates, Window};
use nanocode_sync::Slot;
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    executor::{Clock, Ended, Executor},
    host,
    prompt_cache::{PromptCacheMutation, PromptCacheStats},
    rng::{Rng, fnv},
    sqlstore::SimSql,
};

const API_BASE: &str = "https://api.openai.com/v1";

pub fn run(
    seed: u64,
    _mutation: PromptCacheMutation,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    check_prompt_cache_retention_dropped(seed, digest, stats)?;
    check_prompt_cache_ttl_dropped(seed, digest, stats)?;
    check_unsorted_tool_schema_keys(seed, digest, stats)?;
    check_resumed_delta_cleared(seed, digest, stats)?;
    check_facts_session_id_unrestored(seed, digest, stats)?;
    check_resumed_continuation_policy_unseeded(seed, digest, stats)?;
    check_continuation_restored_after_image_rewrite(seed, digest, stats)?;
    check_tail_splice_discontinues(seed, digest, stats)?;
    check_legacy_restore_splices_live_tools(seed, digest, stats)?;
    check_chat_compaction_rewrites_system(seed, digest, stats)?;
    check_chat_drops_prompt_cache_key(seed, digest, stats)?;
    check_anthropic_single_message_breakpoint(seed, digest, stats)?;
    check_child_inherits_parent_session_cache_key(seed, digest, stats)?;
    check_stored_ws_renewal_drops_continuation(seed, digest, stats)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Deterministic async runner & helpers
// ---------------------------------------------------------------------------

fn run_async<T: 'static>(
    seed: u64,
    clock: &Arc<Clock>,
    crash_at_ns: Option<u64>,
    future: impl std::future::Future<Output = Result<T, String>> + 'static,
) -> Result<Option<T>, String> {
    let outcome: Arc<Slot<Result<T, String>>> = Arc::new(Slot::new(None));
    let out_slot = Arc::clone(&outcome);
    let ended = host::entered(seed, clock, || {
        let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, "codex-exec"));
        let task = Box::pin(async move {
            let res = future.await;
            let _ = out_slot.put(res);
        });
        executor.run(vec![task], crash_at_ns)
    });
    match ended {
        Ended::Finished => match outcome.take() {
            Some(Ok(val)) => Ok(Some(val)),
            Some(Err(err)) => Err(err),
            None => Err("task finished without producing an outcome".to_owned()),
        },
        Ended::Crashed => Ok(None),
        Ended::Stuck => Err("deterministic executor got stuck with no runnable tasks".to_owned()),
    }
}

fn run_to_completion<T: 'static>(
    seed: u64,
    clock: &Arc<Clock>,
    future: impl std::future::Future<Output = Result<T, String>> + 'static,
) -> Result<T, String> {
    run_async(seed, clock, None, future)?
        .ok_or_else(|| "expected task to complete without crashing".to_owned())
}

fn sim_workspace() -> PathBuf {
    std::env::temp_dir()
}

fn feed_bytes(digest: &mut u64, bytes: &[u8]) {
    *digest = fnv(*digest, bytes);
}

fn shuffle_slice<T>(rng: &mut Rng, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        let j = rng.pick(i + 1);
        items.swap(i, j);
    }
}

fn raw_json(value: &impl serde::Serialize) -> Result<Box<RawValue>, String> {
    serde_json::value::to_raw_value(value).map_err(|err| format!("raw json encode: {err}"))
}

fn harness_fact(turn: &str, decision: CodexDecision) -> Result<OwnedFact<CodexDecision>, String> {
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Harness,
        value: raw_json(&decision)?,
        metadata: raw_json(&())?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

fn deterministic_session_id(rng: &mut Rng) -> SessionId {
    let mut bytes = [0u8; 16];
    for chunk in bytes.chunks_exact_mut(8) {
        chunk.copy_from_slice(&rng.draw().to_be_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let formatted = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    );
    formatted
        .parse()
        .expect("deterministic uuid parses as SessionId")
}

// ---------------------------------------------------------------------------
// Scripted HostTransport (HTTP Responses SSE, Chat JSON/SSE, WebSocket)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct RecordedHttpRequest {
    session_id: String,
    body: String,
    json: Value,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
struct RecordedWsMessage {
    connection_gen: usize,
    body: String,
    json: Value,
}

#[derive(Clone)]
enum HttpPlan {
    ResponsesText {
        response_id: String,
        text: String,
    },
    ResponsesCustomToolCall {
        response_id: String,
        call_id: String,
        tool_name: String,
        input: String,
    },
    ChatText {
        id: String,
        text: String,
    },
    ChatCompaction {
        id: String,
        summary: String,
    },
}

#[derive(Clone)]
#[allow(dead_code)]
enum WsPlan {
    Text { response_id: String, text: String },
    ConnectionLimitReached,
}

struct ChunkBody(Option<Vec<u8>>);

impl HostHttpBody for ChunkBody {
    fn next(&mut self) -> HostFuture<'_, Result<Option<Vec<u8>>, HostError>> {
        let chunk = self.0.take();
        Box::pin(async move { Ok(chunk) })
    }
}

struct SimWireState {
    http_plans: VecDeque<HttpPlan>,
    http_recorded: Vec<RecordedHttpRequest>,
    ws_plans: VecDeque<WsPlan>,
    ws_recorded: Vec<RecordedWsMessage>,
    ws_connections: usize,
}

struct SimWire {
    clock: Arc<Clock>,
    state: Slot<SimWireState>,
}

impl SimWire {
    fn new(clock: Arc<Clock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            state: Slot::new(Some(SimWireState {
                http_plans: VecDeque::new(),
                http_recorded: Vec::new(),
                ws_plans: VecDeque::new(),
                ws_recorded: Vec::new(),
                ws_connections: 0,
            })),
        })
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut SimWireState) -> R) -> R {
        let mut st = self
            .state
            .take()
            .expect("single-threaded sim wire state never contended");
        let out = f(&mut st);
        let prev = self.state.put(st);
        debug_assert!(prev.is_none());
        out
    }

    fn push_http(&self, plan: HttpPlan) {
        self.with_state(|st| st.http_plans.push_back(plan));
    }

    #[allow(dead_code)]
    fn push_ws(&self, plan: WsPlan) {
        self.with_state(|st| st.ws_plans.push_back(plan));
    }

    fn http_requests(&self) -> Vec<RecordedHttpRequest> {
        self.with_state(|st| st.http_recorded.clone())
    }

    #[allow(dead_code)]
    fn ws_messages(&self) -> Vec<RecordedWsMessage> {
        self.with_state(|st| st.ws_recorded.clone())
    }

    #[allow(dead_code)]
    fn ws_connection_count(&self) -> usize {
        self.with_state(|st| st.ws_connections)
    }
}

fn responses_sse(response_id: &str, item: Value) -> Vec<u8> {
    let events = [
        json!({ "type": "response.created", "response": { "id": response_id } }),
        json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
        json!({
            "type": "response.completed",
            "response": {
                "id": response_id,
                "status": "completed",
                "output": [],
                "usage": { "input_tokens": 12, "output_tokens": 6, "total_tokens": 18 }
            }
        }),
    ];
    let mut out = String::new();
    for event in events {
        let ty = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push_str("event: ");
        out.push_str(ty);
        out.push_str("\ndata: ");
        out.push_str(&event.to_string());
        out.push_str("\n\n");
    }
    out.into_bytes()
}

fn chat_sse(id: &str, text: &str) -> Vec<u8> {
    let chunk1 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": null
        }]
    });
    let chunk2 = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25 }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n").into_bytes()
}

struct SimWsConnection {
    wire: Arc<SimWire>,
    connection_gen: usize,
    pending_events: Slot<VecDeque<HostMessage>>,
    closed: AtomicBool,
}

impl HostConnection for SimWsConnection {
    fn send<'a>(&'a self, message: &'a str) -> HostFuture<'a, Result<(), HostError>> {
        let body = message.to_owned();
        Box::pin(async move {
            let parsed: Value = serde_json::from_str(&body)
                .map_err(|err| HostError::new(format!("invalid ws json: {err}")))?;
            let plan = self.wire.with_state(|st| {
                st.ws_recorded.push(RecordedWsMessage {
                    connection_gen: self.connection_gen,
                    body,
                    json: parsed,
                });
                st.ws_plans.pop_front()
            });
            let mut queue = self.pending_events.take().unwrap_or_default();
            match plan {
                Some(WsPlan::Text { response_id, text }) => {
                    queue.push_back(HostMessage::Text(
                        json!({
                            "type": "response.created",
                            "response": { "id": response_id }
                        })
                        .to_string(),
                    ));
                    queue.push_back(HostMessage::Text(
                        json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": {
                                "type": "message",
                                "id": format!("msg_{response_id}"),
                                "role": "assistant",
                                "content": [{ "type": "output_text", "text": text }]
                            }
                        })
                        .to_string(),
                    ));
                    queue.push_back(HostMessage::Text(
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": response_id,
                                "status": "completed",
                                "output": [],
                                "usage": { "input_tokens": 10, "output_tokens": 4, "total_tokens": 14 }
                            }
                        })
                        .to_string(),
                    ));
                }
                Some(WsPlan::ConnectionLimitReached) => {
                    queue.push_back(HostMessage::Text(
                        json!({
                            "type": "error",
                            "error": {
                                "type": "invalid_request_error",
                                "code": "websocket_connection_limit_reached",
                                "message": "WebSocket connection limit reached"
                            }
                        })
                        .to_string(),
                    ));
                }
                None => {
                    return Err(HostError::new("no scripted ws plan remaining"));
                }
            }
            let _ = self.pending_events.put(queue);
            Ok(())
        })
    }

    fn next(&mut self) -> HostFuture<'_, Result<HostMessage, HostError>> {
        Box::pin(async move {
            let mut queue = self.pending_events.take().unwrap_or_default();
            let msg = queue.pop_front().unwrap_or_else(|| HostMessage::Closed {
                detail: "sim ws closed".to_owned(),
            });
            let _ = self.pending_events.put(queue);
            Ok(msg)
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

struct ArcSimWire(Arc<SimWire>);

impl HostTransport for ArcSimWire {
    fn connect<'a>(
        &'a self,
        _request: HostConnectRequest<'a>,
    ) -> HostFuture<'a, Result<ConnectedHost, HostError>> {
        Box::pin(async move {
            let conn_gen = self.0.with_state(|st| {
                st.ws_connections += 1;
                st.ws_connections
            });
            let conn = SimWsConnection {
                wire: Arc::clone(&self.0),
                connection_gen: conn_gen,
                pending_events: Slot::new(Some(VecDeque::new())),
                closed: AtomicBool::new(false),
            };
            Ok(ConnectedHost::new(
                conn,
                HostConnectionMetadata::new(101).with_request_id(format!("ws_req_{conn_gen}")),
            ))
        })
    }

    fn http<'a>(
        &'a self,
        request: HostConnectRequest<'a>,
        body: &'a str,
    ) -> HostFuture<'a, Result<HostHttpResponse, HostError>> {
        let session_id = request.session_id().to_owned();
        let body = body.to_owned();
        Box::pin(async move {
            let parsed: Value = serde_json::from_str(&body)
                .map_err(|err| HostError::new(format!("invalid request json: {err}")))?;
            let plan = self.0.with_state(|st| {
                st.http_recorded.push(RecordedHttpRequest {
                    session_id,
                    body,
                    json: parsed,
                });
                st.http_plans.pop_front()
            });
            let bytes = match plan {
                Some(HttpPlan::ResponsesText { response_id, text }) => {
                    let item = json!({
                        "type": "message",
                        "id": format!("msg_{response_id}"),
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }]
                    });
                    responses_sse(&response_id, item)
                }
                Some(HttpPlan::ResponsesCustomToolCall {
                    response_id,
                    call_id,
                    tool_name,
                    input,
                }) => {
                    let item = json!({
                        "type": "custom_tool_call",
                        "id": format!("ctc_{call_id}"),
                        "call_id": call_id,
                        "name": tool_name,
                        "input": input
                    });
                    responses_sse(&response_id, item)
                }
                Some(HttpPlan::ChatText { id, text }) => chat_sse(&id, &text),
                Some(HttpPlan::ChatCompaction { id, summary }) => json!({
                    "id": id,
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": summary },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 40 }
                })
                .to_string()
                .into_bytes(),
                None => {
                    return Err(HostError::new("no scripted http plan remaining"));
                }
            };
            Ok(HostHttpResponse {
                body: Box::new(ChunkBody(Some(bytes))),
                metadata: HostConnectionMetadata::new(200).with_request_id("req_sim"),
            })
        })
    }

    fn sleep<'a>(&'a self, _session_id: &'a str, duration: Duration) -> HostFuture<'a, ()> {
        let clock = Arc::clone(&self.0.clock);
        Box::pin(async move {
            clock.sleep(duration).await;
        })
    }
}

// ---------------------------------------------------------------------------
// Facts-only GateLog store helper
// ---------------------------------------------------------------------------

struct SimGateTools;

impl nanocode_gates::Tools for SimGateTools {
    fn effect(&self, _tool: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::External
    }
}

struct SimGateEnv {
    gates: Arc<MemoryGates>,
    facts: Arc<GateFacts>,
    store: SharedStore,
}

impl SimGateEnv {
    fn new(state_id: &str) -> Result<Self, String> {
        let gates = Arc::new(MemoryGates::new());
        let facts = Arc::new(GateFacts::new(GateConfig {
            store: Arc::clone(&gates) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: AtRisk { max: Some(0) },
                seen: Window::Turns(16),
                thinking: ThinkingRetention::Session,
            },
            extract: Arc::new(CodexExtract::new(false, Vec::new())),
            tools: Arc::new(SimGateTools),
            workspace: None,
        }));
        facts
            .bind(
                state_id,
                &(Arc::new(CodexExtract::new(false, Vec::new()))
                    as Arc<dyn nanocode_gates::Extract>),
            )
            .map_err(|err| format!("bind codex extract: {err}"))?;
        let store = SharedStore::new(GateStateStore::new(Arc::clone(&facts)))
            .map_err(|err| format!("SharedStore::new: {err}"))?;
        Ok(Self {
            gates,
            facts,
            store,
        })
    }

    fn reopen_store(&self, state_id: &str) -> Result<SharedStore, String> {
        let facts = Arc::new(GateFacts::new(GateConfig {
            store: Arc::clone(&self.gates) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: AtRisk { max: Some(0) },
                seen: Window::Turns(16),
                thinking: ThinkingRetention::Session,
            },
            extract: Arc::new(CodexExtract::new(false, Vec::new())),
            tools: Arc::new(SimGateTools),
            workspace: None,
        }));
        facts
            .bind(
                state_id,
                &(Arc::new(CodexExtract::new(false, Vec::new()))
                    as Arc<dyn nanocode_gates::Extract>),
            )
            .map_err(|err| format!("rebind codex extract: {err}"))?;
        SharedStore::new(GateStateStore::new(facts))
            .map_err(|err| format!("SharedStore::new reopen: {err}"))
    }

    async fn open_durable(&self, state_id: &str) -> Result<DurableSession, String> {
        DurableSession::open_shared(self.store.clone(), state_id.to_owned(), None)
            .await
            .map_err(|err| format!("open durable session: {err}"))
    }

    async fn reopen_durable(&self, state_id: &str) -> Result<DurableSession, String> {
        let store = self.reopen_store(state_id)?;
        DurableSession::open_shared(store, state_id.to_owned(), None)
            .await
            .map_err(|err| format!("reopen durable session: {err}"))
    }

    fn codex_facts(&self, state_id: &str) -> Result<CodexFacts, String> {
        let log: Arc<dyn nanocode_durability::FactLog> = self
            .store
            .facts()
            .ok_or_else(|| "gate store missing facts".to_owned())?
            .scoped(state_id, false);
        CodexFacts::open(log)
            .map(|f| f.keeping_only_facts(true))
            .map_err(|err| format!("open CodexFacts: {err}"))
    }
}

fn direct_empty_tools() -> Tools {
    Tools::builder()
        .without_defaults()
        .exposure(nanocode_tool_host::ToolExposure::DirectOnly)
        .build()
        .expect("empty direct tools build")
}

async fn run_turn(agent: &Agent, prompt: &str, request_id: &str) -> Result<String, String> {
    let turn = agent
        .prompt(PromptRequest::new(prompt).request_id(request_id))
        .await
        .map_err(|err| format!("prompt {request_id}: {err}"))?;
    let completed = turn
        .result()
        .await
        .map_err(|err| format!("turn {request_id} result: {err}"))?;
    Ok(completed.final_message)
}

fn base_openai_https(wire: &Arc<SimWire>, model: Model, store: bool) -> Result<OpenAi, String> {
    OpenAi::builder(OpenAiAuth::api_key("sk-sim"))
        .api_base_url(API_BASE)
        .transport(ResponsesTransport::Https)
        .model(model)
        .store(store)
        .websocket_warmup(false)
        .host_transport(ArcSimWire(Arc::clone(wire)))
        .build()
        .map_err(|err| format!("openai build: {err}"))
}

// ---------------------------------------------------------------------------
// Check 1: codex_prompt_cache_retention_dropped
// ---------------------------------------------------------------------------

fn check_prompt_cache_retention_dropped(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-1");
    let clock = Clock::new();
    let state_id = format!("codex-retention-{seed}-{:x}", rng.draw());
    let prompt1 = format!("retention turn1 payload {:x}", rng.draw());
    let prompt2 = format!("retention turn2 payload {:x}", rng.draw());
    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_ret1_{seed}"),
        text: "ack-ret-1".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_ret2_{seed}"),
        text: "ack-ret-2".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x1001, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = OpenAi::builder(OpenAiAuth::api_key("sk-sim"))
            .api_base_url(API_BASE)
            .transport(ResponsesTransport::Https)
            .model(Model::Sol62)
            .store(true)
            .websocket_warmup(false)
            .prompt_cache_retention(PromptCacheRetention::Extended24h)
            .host_transport(ArcSimWire(Arc::clone(&wire_run)))
            .build()
            .map_err(|err| format!("openai1 build: {err}"))?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "ret-t1").await?;
        drop(agent1);

        // Cold-resume without re-specifying prompt_cache_retention on builder.
        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "ret-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 1: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    for (idx, req) in reqs.iter().enumerate() {
        let retention = req
            .json
            .get("prompt_cache_retention")
            .and_then(Value::as_str);
        if retention != Some("24h") {
            return Err(format!(
                "check 1 (prompt_cache_retention_dropped): turn {} missing prompt_cache_retention=24h (got {retention:?}, prev={:?}, cache_key={:?}, inputs={:?})",
                idx + 1,
                req.json.get("previous_response_id"),
                req.json.get("prompt_cache_key"),
                req.json
                    .get("input")
                    .and_then(Value::as_array)
                    .map(Vec::len),
            ));
        }
        feed_bytes(digest, req.body.as_bytes());
    }
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 2: codex_unsorted_tool_schema_keys
// ---------------------------------------------------------------------------

fn build_shuffled_object(rng: &mut Rng, entries: &mut Vec<(String, Value)>) -> Value {
    shuffle_slice(rng, entries);
    let mut map = Map::with_capacity(entries.len());
    for (k, v) in entries.drain(..) {
        map.insert(k, v);
    }
    Value::Object(map)
}

fn build_tool_schema(rng: &mut Rng, reverse: bool) -> JsonSchema {
    let mut leaf_a = vec![
        ("zeta".to_owned(), json!("string")),
        ("alpha".to_owned(), json!("description_a")),
        ("mu".to_owned(), json!(true)),
        ("beta".to_owned(), json!(42)),
    ];
    let mut leaf_b = vec![
        ("omega".to_owned(), json!("integer")),
        ("delta".to_owned(), json!(7)),
        ("gamma".to_owned(), json!("nested_b")),
    ];
    if reverse {
        leaf_a.reverse();
        leaf_b.reverse();
    }
    let prop_a = build_shuffled_object(rng, &mut leaf_a);
    let prop_b = build_shuffled_object(rng, &mut leaf_b);
    let mut props = vec![
        ("z_field".to_owned(), prop_a),
        ("a_field".to_owned(), prop_b),
        ("m_field".to_owned(), json!({ "type": "boolean" })),
    ];
    if reverse {
        props.reverse();
    }
    let props_obj = build_shuffled_object(rng, &mut props);
    let mut root = vec![
        ("type".to_owned(), json!("object")),
        ("properties".to_owned(), props_obj),
        ("additionalProperties".to_owned(), json!(false)),
        ("required".to_owned(), json!(["a_field", "z_field"])),
    ];
    if reverse {
        root.reverse();
    }
    JsonSchema::from(Arc::new(build_shuffled_object(rng, &mut root)))
}

fn make_tool_set(seed: u64, variant: u64) -> Vec<ToolDefinition> {
    let mut rng = Rng::derive(seed ^ variant, "codex-schema-keys");
    let reverse = (variant & 1) == 1;
    let fn_tool = ToolDefinition::Function {
        name: "alpha_op".into(),
        description: "Execute alpha operation".into(),
        strict: true,
        defer_loading: Some(false),
        asynchronous: false,
        parameters: build_tool_schema(&mut rng, reverse),
        output_schema: None,
    };
    let ns_child_a = ToolDefinition::Function {
        name: "query_ledger".into(),
        description: "Query ledger state".into(),
        strict: true,
        defer_loading: Some(false),
        asynchronous: false,
        parameters: build_tool_schema(&mut rng, !reverse),
        output_schema: None,
    };
    let ns_tool = ToolDefinition::Namespace {
        name: "tempo_ns".into(),
        description: "Tempo namespace tools".into(),
        tools: vec![ns_child_a],
    };
    vec![fn_tool, ns_tool]
}

fn check_unsorted_tool_schema_keys(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let tools_a = make_tool_set(seed, 0x2002_0000);
    let mut tools_b = make_tool_set(seed, 0x2002_0001);
    let mut tweak = 2u64;
    while serde_json::to_string(&tools_a).ok() == serde_json::to_string(&tools_b).ok() {
        tools_b = make_tool_set(seed, 0x2002_0000 + tweak);
        tweak += 1;
    }

    let system_prompt = format!("Deterministic Codex system prompt seed={seed}");
    let model = if (seed & 1) == 0 {
        Model::Sol62
    } else {
        Model::Astra62
    };

    let (key_a, prefix_a) =
        prefix_key_for_sim(model, tools_a.clone(), &system_prompt, false, false)
            .map_err(|err| format!("prefix_key_for_sim A: {err}"))?;
    let (key_b, prefix_b) =
        prefix_key_for_sim(model, tools_b.clone(), &system_prompt, false, false)
            .map_err(|err| format!("prefix_key_for_sim B: {err}"))?;

    if key_a != key_b {
        return Err(format!(
            "check 2 (unsorted_tool_schema_keys): prefix_key diverged ({key_a} != {key_b})"
        ));
    }

    let add_id = |items: &[ResponseItem]| -> Option<String> {
        items.iter().find_map(|item| match item {
            ResponseItem::AdditionalTools { id, .. } => id.as_ref().map(|i| i.as_str().to_owned()),
            _ => None,
        })
    };
    let id_a = add_id(&prefix_a).ok_or("check 2: missing AdditionalTools in prefix A")?;
    let id_b = add_id(&prefix_b).ok_or("check 2: missing AdditionalTools in prefix B")?;
    if id_a != id_b {
        return Err(format!(
            "check 2 (unsorted_tool_schema_keys): AdditionalTools.id diverged ({id_a} != {id_b})"
        ));
    }

    let clock_a = Clock::new();
    let clock_b = Clock::new();
    let wire_a = SimWire::new(Arc::clone(&clock_a));
    let wire_b = SimWire::new(Arc::clone(&clock_b));
    wire_a.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_schema_a_{seed}"),
        text: "ok".to_owned(),
    });
    wire_b.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_schema_b_{seed}"),
        text: "ok".to_owned(),
    });

    let cache_key = format!("schema-key-{seed}");
    let prompt_text = format!("schema check seed={seed}");

    let run_wire = |clock: &Arc<Clock>,
                    wire: &Arc<SimWire>,
                    tools: Vec<ToolDefinition>,
                    sys: String,
                    key: String,
                    prompt: String|
     -> Result<String, String> {
        let wire_run = Arc::clone(wire);
        run_to_completion(seed ^ 0x2002, clock, async move {
            let openai = base_openai_https(&wire_run, model, true)?;
            let mut session = openai
                .instructions(sys)
                .prompt_cache_key(key)
                .tool_definitions(tools)
                .build()
                .map_err(|err| format!("session build: {err}"))?;
            let _ = session
                .turn()
                .create(prompt)
                .await
                .map_err(|err| format!("session create: {err}"))?;
            Ok(())
        })?;
        let reqs = wire.http_requests();
        reqs.into_iter()
            .next()
            .map(|r| r.body)
            .ok_or_else(|| "check 2: missing recorded HTTP request".to_owned())
    };

    let wire_body_a = run_wire(
        &clock_a,
        &wire_a,
        tools_a,
        system_prompt.clone(),
        cache_key.clone(),
        prompt_text.clone(),
    )?;
    let wire_body_b = run_wire(
        &clock_b,
        &wire_b,
        tools_b,
        system_prompt,
        cache_key,
        prompt_text,
    )?;

    if wire_body_a != wire_body_b {
        return Err(
            "check 2 (unsorted_tool_schema_keys): serialized wire request JSON diverged on key order"
                .to_owned(),
        );
    }

    feed_bytes(digest, key_a.as_bytes());
    feed_bytes(digest, id_a.as_bytes());
    feed_bytes(digest, wire_body_a.as_bytes());
    stats.codex_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 3: codex_resumed_delta_cleared
// ---------------------------------------------------------------------------

fn check_resumed_delta_cleared(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-3");
    let clock = Clock::new();
    let state_id = format!("codex-delta-{seed}-{:x}", rng.draw());
    let resp1_id = format!("resp_delta1_{seed}");
    let unsent_marker = format!("UNSENT_CLIENT_DELTA_{seed}_{:x}", rng.draw());
    let prompt1 = format!("delta turn1 {:x}", rng.draw());
    let prompt2 = format!("delta turn2 {:x}", rng.draw());

    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: resp1_id.clone(),
        text: "turn1-ok".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_delta2_{seed}"),
        text: "turn2-ok".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    let marker_run = unsent_marker.clone();
    run_to_completion(seed ^ 0x3003, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "delta-t1").await?;
        drop(agent1);

        let mut client_item = ResponseItem::message(
            MessageRole::Developer,
            [ContentItem::input_text(marker_run)],
        );
        if let ResponseItem::Message { id, .. } = &mut client_item {
            *id = Some("msg_unsent_client_1".into());
        }
        let facts = env.codex_facts(&state_id)?;
        let _ = facts
            .commit(harness_fact(
                "delta-client",
                CodexDecision::ClientItems(vec![client_item]),
            )?)
            .await
            .map_err(|err| format!("commit client item: {err}"))?;
        let _ = env
            .facts
            .log(&state_id)
            .ack()
            .await
            .map_err(|err| format!("ack client item: {err}"))?;

        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "delta-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 3: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    let req2 = &reqs[1];
    let prev_id = req2
        .json
        .get("previous_response_id")
        .and_then(Value::as_str);
    if prev_id != Some(resp1_id.as_str()) {
        return Err(format!(
            "check 3: expected turn 2 previous_response_id={resp1_id:?}, got {prev_id:?}"
        ));
    }
    if !req2.body.contains(&unsent_marker) {
        return Err(format!(
            "check 3 (resumed_delta_cleared): turn 2 incremental request dropped unsent delta item {unsent_marker}"
        ));
    }
    feed_bytes(digest, req2.body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 4: codex_facts_session_id_unrestored
// ---------------------------------------------------------------------------

fn check_facts_session_id_unrestored(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-4");
    let clock = Clock::new();
    let state_id = format!("codex-state-only-{seed}-{:x}", rng.draw());
    let explicit_session = deterministic_session_id(&mut rng);
    let explicit_session_str = explicit_session.to_string();
    assert_ne!(state_id, explicit_session_str);

    let prompt1 = format!("session-id turn1 {:x}", rng.draw());
    let prompt2 = format!("session-id turn2 {:x}", rng.draw());

    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_sid1_{seed}"),
        text: "sid-1".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_sid2_{seed}"),
        text: "sid-2".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x4004, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .session_id(explicit_session)
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "sid-t1").await?;
        drop(agent1);

        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "sid-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 4: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    if reqs[0].session_id != explicit_session_str {
        return Err(format!(
            "check 4: turn 1 session-id header was {:?}, expected {:?}",
            reqs[0].session_id, explicit_session_str
        ));
    }
    if reqs[1].session_id != reqs[0].session_id {
        return Err(format!(
            "check 4 (facts_session_id_unrestored): turn 2 session-id header {:?} != turn 1 {:?}",
            reqs[1].session_id, reqs[0].session_id
        ));
    }
    feed_bytes(digest, reqs[0].session_id.as_bytes());
    feed_bytes(digest, reqs[1].session_id.as_bytes());
    feed_bytes(digest, reqs[1].body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 5: codex_resumed_continuation_policy_unseeded
// ---------------------------------------------------------------------------

fn check_resumed_continuation_policy_unseeded(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-5");
    let clock = Clock::new();
    let state_id = format!("codex-policy-{seed}-{:x}", rng.draw());
    let prompt1 = format!("policy turn1 {:x}", rng.draw());
    let prompt2 = format!("policy turn2 {:x}", rng.draw());

    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_pol1_{seed}"),
        text: "pol-1".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_pol2_{seed}"),
        text: "pol-2".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x5005, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .service_tier(ServiceTier::Fast)
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "pol-t1").await?;
        drop(agent1);

        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        agent2
            .set_service_tier(ServiceTier::Standard)
            .await
            .map_err(|err| format!("set_service_tier: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "pol-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 5: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    let req2 = &reqs[1];
    let prev_id = req2
        .json
        .get("previous_response_id")
        .and_then(Value::as_str);
    if prev_id.is_some() {
        return Err(format!(
            "check 5 (resumed_continuation_policy_unseeded): turn 2 sent stale previous_response_id={prev_id:?} after service_tier changed Fast -> Standard"
        ));
    }
    feed_bytes(digest, req2.body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 6: codex_continuation_restored_after_image_rewrite
// ---------------------------------------------------------------------------

fn check_continuation_restored_after_image_rewrite(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-6");
    let clock = Clock::new();
    let state_id = format!("codex-img-{seed}-{:x}", rng.draw());
    let prompt1 = format!("img turn1 {:x}", rng.draw());
    let prompt2 = format!("img turn2 {:x}", rng.draw());

    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_img1_{seed}"),
        text: "img-1".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_img2_{seed}"),
        text: "img-2".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x6006, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "img-t1").await?;
        drop(agent1);

        let call_id = format!("call_bad_img_{seed}");
        let bad_call_item: ResponseItem = serde_json::from_value(json!({
            "type": "function_call",
            "id": format!("fc_bad_img_{seed}"),
            "name": "read_image",
            "arguments": "{}",
            "call_id": call_id,
        }))
        .map_err(|err| format!("build bad call item: {err}"))?;
        let bad_img_item = ResponseItem::function_call_output(
            call_id,
            FunctionOutputBody::Content(vec![FunctionOutputContent::InputImage {
                image_url: "data:image/png;base64,!!!NOT_VALID_BASE64!!!".into(),
                detail: None,
            }]),
        );
        let facts = env.codex_facts(&state_id)?;
        let _ = facts
            .commit(harness_fact(
                "img-inject",
                CodexDecision::Items(vec![bad_call_item, bad_img_item]),
            )?)
            .await
            .map_err(|err| format!("commit bad image item: {err}"))?;
        let _ = env
            .facts
            .log(&state_id)
            .ack()
            .await
            .map_err(|err| format!("ack bad image item: {err}"))?;

        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "img-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 6: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    let req2 = &reqs[1];
    let prev_id = req2
        .json
        .get("previous_response_id")
        .and_then(Value::as_str);
    if prev_id.is_some() {
        return Err(format!(
            "check 6 (continuation_restored_after_image_rewrite): turn 2 blindly re-attached previous_response_id={prev_id:?} after invalid tool image rewrite"
        ));
    }
    feed_bytes(digest, req2.body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 7: codex_tail_splice_discontinues
// ---------------------------------------------------------------------------

fn fold_history_len(fold: &CodexFold) -> Result<u32, String> {
    let val = serde_json::to_value(fold).map_err(|err| format!("serialize CodexFold: {err}"))?;
    let len = val
        .get("history")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    u32::try_from(len).map_err(|err| format!("history len u32: {err}"))
}

fn check_tail_splice_discontinues(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-7");
    let clock = Clock::new();
    let state_id = format!("codex-splice-{seed}-{:x}", rng.draw());
    let resp1_id = format!("resp_splice1_{seed}");
    let prompt1 = format!("splice turn1 {:x}", rng.draw());
    let prompt2 = format!("splice turn2 {:x}", rng.draw());
    let env_diff_text = format!(
        "<environment_context>\n  <current_date>2026-12-14</current_date>\n  <seed>{seed}</seed>\n</environment_context>"
    );

    // Part A: Direct CodexFold check via DurableFold::apply with RenderTemplate (store=true),
    // ModelOut, and a pure tail-only CodexDecision::Splice { from: len, to: len, items: [env_diff] }.
    let mut fold = CodexFold::default();
    let mut seq = 1u64;
    let mut next_seq = || {
        let s = seq;
        seq += 1;
        s
    };

    let (_, prefix) = prefix_key_for_sim(Model::Sol62, Vec::new(), "fold system", false, false)
        .map_err(|err| format!("prefix_key_for_sim: {err}"))?;
    let profile = RequestProfile::new(
        format!("sess-fold-{seed}"),
        format!("pck-fold-{seed}"),
        Arc::from(prefix.clone()),
    );
    let mut cfg = ModelConfig::for_sim(Model::Sol62);
    cfg.store_responses = true;
    cfg.responses_history = ResponsesHistory::Incremental;
    let render_tpl = RenderTemplate::resolve(
        &cfg,
        Model::Sol62,
        Thinking::Medium,
        ServiceTier::Standard,
        &profile,
    )
    .map_err(|err| format!("RenderTemplate::resolve: {err}"))?;

    let user_item = ResponseItem::message(
        MessageRole::User,
        [ContentItem::input_text(prompt1.clone())],
    );

    let apply_owned =
        |fold: &mut CodexFold, s: u64, owned: OwnedFact<CodexDecision>| -> Result<(), String> {
            fold.apply(s, owned.seen())
                .map_err(|err| format!("fold.apply seq {s}: {err}"))
        };

    apply_owned(
        &mut fold,
        next_seq(),
        Fact::Decision(nanocode_durability::facts::Decision::Backend(
            CodexDecision::Render(Box::new(render_tpl)),
        )),
    )?;
    apply_owned(
        &mut fold,
        next_seq(),
        harness_fact("t1", CodexDecision::Prefix(prefix))?,
    )?;
    apply_owned(
        &mut fold,
        next_seq(),
        harness_fact("t1", CodexDecision::Items(vec![user_item]))?,
    )?;
    let out_body = json!({
        "id": resp1_id,
        "output": [{
            "type": "message",
            "id": format!("msg_fold_{seed}"),
            "role": "assistant",
            "content": [{ "type": "output_text", "text": "fold-ack" }]
        }]
    });
    apply_owned(
        &mut fold,
        next_seq(),
        Fact::ModelOut(ModelOut {
            turn: "t1".to_owned(),
            response: raw_json(&out_body)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }),
    )?;

    let history_len = fold_history_len(&fold)?;
    let env_diff_item =
        ResponseItem::message(MessageRole::User, [ContentItem::input_text(env_diff_text)]);
    apply_owned(
        &mut fold,
        next_seq(),
        harness_fact(
            "t2-midnight",
            CodexDecision::Splice {
                from: history_len,
                to: history_len,
                items: vec![env_diff_item.clone()],
            },
        )?,
    )?;

    let folded_json =
        serde_json::to_value(&fold).map_err(|err| format!("serialize CodexFold: {err}"))?;
    let rendered_sent = folded_json
        .get("render")
        .and_then(|r| r.get("sent"))
        .and_then(Value::as_u64);
    let fold_prev_id = folded_json
        .get("previous_response_id")
        .and_then(Value::as_str);
    if rendered_sent.is_none() || fold_prev_id != Some(resp1_id.as_str()) {
        return Err(format!(
            "check 7 (tail_splice_discontinues): direct CodexFold lost continuation after pure tail splice (sent={rendered_sent:?}, prev={fold_prev_id:?})"
        ));
    }
    feed_bytes(digest, folded_json.to_string().as_bytes());

    // Part B: End-to-end facts-only Codex session with simulated midnight rollover (+24h)
    // and pure tail-only Splice committed to GateLog before Turn 2 cold-resume.
    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: resp1_id.clone(),
        text: "day1-ack".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_splice2_{seed}"),
        text: "day2-ack".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    let clock_run = Arc::clone(&clock);
    let env_diff_for_session = env_diff_item;
    run_to_completion(seed ^ 0x7007, &clock, async move {
        let env = SimGateEnv::new(&state_id)?;
        let openai1 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable1 = env.open_durable(&state_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability1: {err}"))?
            .build()
            .map_err(|err| format!("agent1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "splice-t1").await?;
        drop(agent1);

        clock_run.skip(Duration::from_secs(86_400));

        let facts = env.codex_facts(&state_id)?;
        let current_len = facts
            .read(fold_history_len)
            .await
            .map_err(|err| format!("facts.read: {err}"))??;
        let _ = facts
            .commit(harness_fact(
                "splice-midnight",
                CodexDecision::Splice {
                    from: current_len,
                    to: current_len,
                    items: vec![env_diff_for_session],
                },
            )?)
            .await
            .map_err(|err| format!("commit tail splice: {err}"))?;

        let openai2 = base_openai_https(&wire_run, Model::Sol62, true)?;
        let durable2 = env.reopen_durable(&state_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability2: {err}"))?
            .build()
            .map_err(|err| format!("agent2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "splice-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 7: expected 2 HTTP requests, got {}",
            reqs.len()
        ));
    }
    let prev_id = reqs[1]
        .json
        .get("previous_response_id")
        .and_then(Value::as_str);
    if prev_id != Some(resp1_id.as_str()) {
        return Err(format!(
            "check 7 (tail_splice_discontinues): turn 2 lost previous_response_id after tail splice (got {prev_id:?}, expected {resp1_id:?})"
        ));
    }
    feed_bytes(digest, reqs[1].body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.midnight_rollovers += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 8: codex_legacy_restore_splices_live_tools
// ---------------------------------------------------------------------------

struct DummyHandler {
    clock: Option<Arc<Clock>>,
    entered: Option<Arc<AtomicUsize>>,
}

impl nanocode::FunctionHandler for DummyHandler {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let clock = self.clock.clone();
        let entered = self.entered.clone();
        Box::pin(async move {
            if let Some(entered) = entered {
                entered.fetch_add(1, Ordering::AcqRel);
            }
            if let Some(clock) = clock {
                clock.sleep(Duration::from_secs(60)).await;
            }
            Ok(Value::String("ok".to_owned()))
        })
    }
}

struct LegacyCrashBeforeTool {
    clock: Arc<Clock>,
    park_before_crash: bool,
    entered: Arc<AtomicUsize>,
}

impl BeforeToolCall for LegacyCrashBeforeTool {
    fn before(
        &self,
        _call: ToolCallRequest,
    ) -> ExecutionFuture<'_, Result<ToolCallDecision, String>> {
        let clock = Arc::clone(&self.clock);
        let park = self.park_before_crash;
        let entered = Arc::clone(&self.entered);
        Box::pin(async move {
            entered.fetch_add(1, Ordering::AcqRel);
            if park {
                clock.sleep(Duration::from_secs(60)).await;
            }
            Ok(ToolCallDecision::Deny(
                "sim legacy resume denied".to_owned(),
            ))
        })
    }
}

fn code_mode_tools_with_desc(
    desc: &str,
    clock: Option<Arc<Clock>>,
    entered: Option<Arc<AtomicUsize>>,
) -> Tools {
    Tools::builder()
        .without_defaults()
        .exposure(nanocode_tool_host::ToolExposure::CodeModeOnly)
        .tool(FunctionTool::new(
            "sim_nested_op",
            desc,
            json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
            Arc::new(DummyHandler { clock, entered }),
        ))
        .build()
        .expect("code-mode tools build")
}

fn check_legacy_restore_splices_live_tools(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-8");
    let clock = Clock::new();
    let sql = SimSql::open(seed ^ 0x8008, &clock);
    let state_id = format!("codex-legacy-{seed}-{:x}", rng.draw());
    let op_id = format!("legacy-op-{seed}");
    let v1_marker = format!("LEGACY_CODEMODE_V1_{seed}_{:x}", rng.draw());
    let v2_marker = format!("LEGACY_CODEMODE_V2_{seed}_{:x}", rng.draw());
    let prompt_text = format!("legacy crash turn {:x}", rng.draw());

    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesCustomToolCall {
        response_id: format!("resp_leg1_{seed}"),
        call_id: format!("call_leg_{seed}"),
        tool_name: "exec".to_owned(),
        input: "await tools.sim_nested_op({ x: \"1\" }); text(1)".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_leg2_{seed}"),
        text: "legacy-resumed-ok".to_owned(),
    });

    let entered_epoch1 = Arc::new(AtomicUsize::new(0));
    let crash_horizon_ns = Duration::from_secs(5).as_nanos() as u64;
    let sql_store1 = sql.store();
    let wire1 = Arc::clone(&wire);
    let clock1 = Arc::clone(&clock);
    let state1 = state_id.clone();
    let op1 = op_id.clone();
    let v1_desc = v1_marker.clone();
    let prompt1 = prompt_text.clone();
    let entered1 = Arc::clone(&entered_epoch1);

    let epoch1_res = run_async(
        seed ^ 0x8008_0010,
        &clock,
        Some(crash_horizon_ns),
        async move {
            let store1 =
                SharedStore::new(sql_store1).map_err(|err| format!("sql store1: {err}"))?;
            let openai = base_openai_https(&wire1, Model::Sol62, false)?;
            let durable = DurableSession::open_shared(store1, state1, None)
                .await
                .map_err(|err| format!("legacy open1: {err}"))?;
            let (agent, _events) = openai
                .into_builder()
                .workspace(sim_workspace())
                .tools(code_mode_tools_with_desc(&v1_desc, None, None))
                .before_tool_call(Arc::new(LegacyCrashBeforeTool {
                    clock: clock1,
                    park_before_crash: true,
                    entered: entered1,
                }))
                .durability(durable)
                .await
                .map_err(|err| format!("legacy durability1: {err}"))?
                .build()
                .map_err(|err| format!("legacy agent1 build: {err}"))?;
            let _ = run_turn(&agent, &prompt1, &op1).await?;
            Ok(())
        },
    )
    .map_err(|e| {
        format!(
            "check 8 epoch1: {e} (reqs={}, entered={}, req0_tools={:?})",
            wire.http_requests().len(),
            entered_epoch1.load(Ordering::Acquire),
            wire.http_requests()
                .first()
                .map(|r| r.body.contains("exec"))
        )
    })?;

    if epoch1_res.is_some() {
        return Err(
            "check 8: epoch 1 unexpectedly finished instead of crashing mid-turn".to_owned(),
        );
    }
    if entered_epoch1.load(Ordering::Acquire) == 0 {
        return Err("check 8: epoch 1 crashed before entering before_tool_call".to_owned());
    }

    let wire2 = Arc::clone(&wire);
    let clock2 = Arc::clone(&clock);
    let entered2 = Arc::new(AtomicUsize::new(0));
    let v2_desc = v2_marker.clone();
    run_to_completion(seed ^ 0x8008_0020, &clock, async move {
        let store2 = SharedStore::new(sql.store()).map_err(|err| format!("sql store2: {err}"))?;
        let openai = base_openai_https(&wire2, Model::Sol62, false)?;
        let durable = DurableSession::open_shared(store2, state_id, None)
            .await
            .map_err(|err| format!("legacy open2: {err}"))?;
        let (agent, _events) = openai
            .into_builder()
            .workspace(sim_workspace())
            .tools(code_mode_tools_with_desc(&v2_desc, None, None))
            .before_tool_call(Arc::new(LegacyCrashBeforeTool {
                clock: Arc::clone(&clock2),
                park_before_crash: false,
                entered: entered2,
            }))
            .durability(durable)
            .await
            .map_err(|err| format!("legacy durability2: {err}"))?
            .build()
            .map_err(|err| format!("legacy agent2 build: {err}"))?;
        let _ = run_turn(&agent, &prompt_text, &op_id).await?;
        Ok(())
    })
    .map_err(|e| format!("check 8 epoch2: {e}"))?;

    let reqs = wire.http_requests();
    if reqs.len() < 2 {
        return Err(format!(
            "check 8: expected >= 2 HTTP requests across crash+resume, got {}",
            reqs.len()
        ));
    }
    let req1 = &reqs[0];
    let req2 = &reqs[reqs.len() - 1];
    if !req1.body.contains(&v1_marker) {
        return Err(
            "check 8: epoch 1 wire request did not contain V1 code-mode tool description"
                .to_owned(),
        );
    }
    if !req2.body.contains(&v1_marker) || req2.body.contains(&v2_marker) {
        return Err(format!(
            "check 8 (legacy_restore_splices_live_tools): resumed request spliced V2 live tools instead of preserving V1 AdditionalTools (has_v1={}, has_v2={})",
            req2.body.contains(&v1_marker),
            req2.body.contains(&v2_marker)
        ));
    }
    feed_bytes(digest, req1.body.as_bytes());
    feed_bytes(digest, req2.body.as_bytes());
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 9: codex_chat_compaction_rewrites_system
// ---------------------------------------------------------------------------

fn check_chat_compaction_rewrites_system(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-9");
    let clock = Clock::new();
    let wire = SimWire::new(Arc::clone(&clock));
    let instructions = format!("Chat transport system prompt seed={seed} {:x}", rng.draw());
    let prompt_text = format!("Chat turn payload {:x}", rng.draw());
    let tool = ToolDefinition::Function {
        name: "chat_lookup".into(),
        description: "Lookup data in chat transport".into(),
        strict: true,
        defer_loading: Some(false),
        asynchronous: false,
        parameters: build_tool_schema(&mut rng, false),
        output_schema: None,
    };

    wire.push_http(HttpPlan::ChatText {
        id: format!("chat_t1_{seed}"),
        text: "chat-turn-answer".to_owned(),
    });
    wire.push_http(HttpPlan::ChatCompaction {
        id: format!("chat_cmp_{seed}"),
        summary: "Concise continuation summary.".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x9009, &clock, async move {
        let openai = OpenAi::builder(OpenAiAuth::api_key("sk-or-sim"))
            .model(Model::Astra62)
            .chat_gateway(ChatGateway::openrouter())
            .host_transport(ArcSimWire(Arc::clone(&wire_run)))
            .build()
            .map_err(|err| format!("chat openai build: {err}"))?;
        let mut session = openai
            .instructions(instructions)
            .prompt_cache_key(format!("chat-cmp-key-{seed}"))
            .tool_definitions(vec![tool])
            .build()
            .map_err(|err| format!("chat session build: {err}"))?;
        let _ = session
            .turn()
            .create(prompt_text)
            .await
            .map_err(|err| format!("chat turn1: {err}"))?;
        let _ = session
            .turn()
            .compact()
            .await
            .map_err(|err| format!("chat compact: {err}"))?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 2 {
        return Err(format!(
            "check 9: expected 2 chat HTTP requests (turn + compact), got {}",
            reqs.len()
        ));
    }
    let normal = &reqs[0].json;
    let compact = &reqs[1].json;

    let normal_sys = normal
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| m.first())
        .ok_or("check 9: normal chat request missing messages[0]")?;
    let compact_msgs = compact
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("check 9: compact chat request missing messages")?;
    let compact_sys = compact_msgs
        .first()
        .ok_or("check 9: compact chat request missing messages[0]")?;

    let normal_sys_bytes = serde_json::to_vec(normal_sys).map_err(|e| e.to_string())?;
    let compact_sys_bytes = serde_json::to_vec(compact_sys).map_err(|e| e.to_string())?;
    if normal_sys_bytes != compact_sys_bytes {
        return Err(
            "check 9 (chat_compaction_rewrites_system): compaction messages[0] diverged from normal turn system prompt"
                .to_owned(),
        );
    }

    let normal_tools_bytes =
        serde_json::to_vec(normal.get("tools").ok_or("check 9: normal missing tools")?)
            .map_err(|e| e.to_string())?;
    let compact_tools_bytes = serde_json::to_vec(
        compact
            .get("tools")
            .ok_or("check 9 (chat_compaction_rewrites_system): compaction dropped tools")?,
    )
    .map_err(|e| e.to_string())?;
    if normal_tools_bytes != compact_tools_bytes {
        return Err(
            "check 9 (chat_compaction_rewrites_system): compaction tools diverged from normal turn tools"
                .to_owned(),
        );
    }

    if compact.get("tool_choice").and_then(Value::as_str) != Some("none") {
        return Err(format!(
            "check 9 (chat_compaction_rewrites_system): expected compaction tool_choice=none, got {:?}",
            compact.get("tool_choice")
        ));
    }
    let last_msg = compact_msgs
        .last()
        .ok_or("check 9: empty compact messages")?;
    if last_msg.get("role").and_then(Value::as_str) != Some("user") {
        return Err(format!(
            "check 9: expected compaction trailing message role=user, got {:?}",
            last_msg.get("role")
        ));
    }

    feed_bytes(digest, &compact_sys_bytes);
    feed_bytes(digest, &compact_tools_bytes);
    feed_bytes(digest, reqs[1].body.as_bytes());
    stats.codex_checks += 1;
    stats.compactions += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 10: codex_chat_drops_prompt_cache_key
// ---------------------------------------------------------------------------

fn check_chat_drops_prompt_cache_key(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-10");
    let clock = Clock::new();
    let wire = SimWire::new(Arc::clone(&clock));
    let expected_key = format!("or-pck-{seed}-{:x}", rng.draw());
    let prompt_text = format!("openrouter chat key check {:x}", rng.draw());

    wire.push_http(HttpPlan::ChatText {
        id: format!("or_chat_{seed}"),
        text: "or-ok".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    let key_run = expected_key.clone();
    run_to_completion(seed ^ 0xA00A, &clock, async move {
        let openai = OpenAi::builder(OpenAiAuth::api_key("sk-or-sim"))
            .model(Model::Glm53)
            .chat_gateway(ChatGateway::openrouter())
            .host_transport(ArcSimWire(Arc::clone(&wire_run)))
            .build()
            .map_err(|err| format!("openrouter openai build: {err}"))?;
        let mut session = openai
            .instructions("OpenRouter prompt cache key test")
            .prompt_cache_key(key_run)
            .build()
            .map_err(|err| format!("openrouter session build: {err}"))?;
        let _ = session
            .turn()
            .create(prompt_text)
            .await
            .map_err(|err| format!("openrouter turn: {err}"))?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 1 {
        return Err(format!(
            "check 10: expected 1 OpenRouter chat request, got {}",
            reqs.len()
        ));
    }
    let got_key = reqs[0].json.get("prompt_cache_key").and_then(Value::as_str);
    if got_key != Some(expected_key.as_str()) {
        return Err(format!(
            "check 10 (chat_drops_prompt_cache_key): OpenRouter Chat body missing prompt_cache_key (expected {expected_key:?}, got {got_key:?})"
        ));
    }
    feed_bytes(digest, reqs[0].body.as_bytes());
    stats.codex_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 11: codex_anthropic_single_message_breakpoint
// ---------------------------------------------------------------------------

fn count_message_cache_breakpoints(messages: &[Value]) -> usize {
    let mut count = 0usize;
    for msg in messages {
        if let Some(content) = msg.get("content").and_then(Value::as_array) {
            for block in content {
                if block.get("cache_control").is_some() {
                    count += 1;
                }
            }
        }
    }
    count
}

fn check_anthropic_single_message_breakpoint(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-11");
    let body = json!({
        "model": "claude-opus-5-5",
        "instructions": format!("Anthropic cross-provider system prompt seed={seed}"),
        "max_output_tokens": 1024,
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": format!("turn 1 user {:x}", rng.draw()) }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": format!("turn 1 assistant {:x}", rng.draw()) }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": format!("turn 2 user {:x}", rng.draw()) }]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": format!("turn 2 assistant {:x}", rng.draw()) }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": format!("turn 3 user {:x}", rng.draw()) }]
            }
        ]
    });

    let (translated_str, _custom, _names) =
        codex_anthropic::translate_request(&body.to_string(), false)
            .map_err(|err| format!("anthropic translate_request: {err}"))?;
    let translated: Value = serde_json::from_str(&translated_str)
        .map_err(|err| format!("parse translated Anthropic request: {err}"))?;
    let messages = translated
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("check 11: translated Anthropic request missing messages array")?;
    let breakpoints = count_message_cache_breakpoints(messages);
    if breakpoints < 2 {
        return Err(format!(
            "check 11 (anthropic_single_message_breakpoint): expected >= 2 cache_control breakpoints in messages, got {breakpoints}"
        ));
    }

    feed_bytes(digest, translated_str.as_bytes());
    stats.codex_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 12: codex_child_inherits_parent_session_cache_key
// ---------------------------------------------------------------------------

fn check_child_inherits_parent_session_cache_key(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-12");
    let clock = Clock::new();
    let wire = SimWire::new(Arc::clone(&clock));
    let root_prompt = format!("root turn {:x}", rng.draw());
    let clean_prompt = format!("clean child turn {:x}", rng.draw());
    let fork_prompt = format!("fork child turn {:x}", rng.draw());

    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_root_{seed}"),
        text: "root-ok".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_clean_{seed}"),
        text: "clean-ok".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_fork_{seed}"),
        text: "fork-ok".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0xC00C, &clock, async move {
        let openai = base_openai_https(&wire_run, Model::Sol62, true)?;
        let (root, _events) = CodexBuilder::from(openai.into_builder())
            .per_session_prompt_cache_key()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .build()
            .map_err(|err| format!("root build: {err}"))?;
        let _ = run_turn(&root, &root_prompt, "root-t1").await?;

        let (clean_child, _clean_events) = root
            .spawn()
            .await
            .map_err(|err| format!("clean child spawn: {err}"))?;
        let _ = run_turn(&clean_child, &clean_prompt, "clean-t1").await?;

        let (fork_child, _fork_events) = root
            .fork(ForkRequest::latest())
            .await
            .map_err(|err| format!("fork child: {err}"))?;
        let _ = run_turn(&fork_child, &fork_prompt, "fork-t1").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 3 {
        return Err(format!(
            "check 12: expected 3 HTTP requests (root, clean child, fork), got {}",
            reqs.len()
        ));
    }
    let key_of = |req: &RecordedHttpRequest, label: &str| -> Result<String, String> {
        req.json
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("check 12: {label} request missing prompt_cache_key"))
    };
    let root_key = key_of(&reqs[0], "root")?;
    let clean_key = key_of(&reqs[1], "clean_child")?;
    let fork_key = key_of(&reqs[2], "fork")?;

    if clean_key == root_key {
        return Err(format!(
            "check 12 (child_inherits_parent_session_cache_key): clean subagent inherited parent prompt_cache_key {root_key:?}"
        ));
    }
    if fork_key != root_key {
        return Err(format!(
            "check 12: fork did not share parent prompt_cache_key (fork={fork_key:?} != root={root_key:?})"
        ));
    }
    feed_bytes(digest, root_key.as_bytes());
    feed_bytes(digest, clean_key.as_bytes());
    feed_bytes(digest, fork_key.as_bytes());
    stats.codex_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Check 13: codex_stored_ws_renewal_drops_continuation
// ---------------------------------------------------------------------------

fn check_stored_ws_renewal_drops_continuation(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-13");
    let prev_id = format!("resp_ws_prev_{seed}_{:x}", rng.draw());
    let prompt_text = format!("after ws fallback {:x}", rng.draw());
    let clock = Clock::new();

    let prev_id_run = prev_id.clone();
    let (full_when_stored, full_when_unstored, kept_prev_id) =
        run_to_completion(seed ^ 0xD00D, &clock, async move {
            let (sink, _raw) = nanocode_backend_codex::client::events::EventSink::channel(format!(
                "ws-sim-{seed}"
            ));
            let prefix: Arc<[ResponseItem]> = Arc::from([ResponseItem::message(
                MessageRole::Developer,
                [ContentItem::input_text("WS renewal test instructions")],
            )]);
            let profile = nanocode_backend_codex::client::responses::RequestProfile::new(
                format!("ws-sim-{seed}"),
                format!("ws-pck-{seed}"),
                prefix,
            );
            let factory = nanocode_backend_codex::client::__private::ResponsesAttemptFactory::new(
                profile,
                sink,
                Arc::new(nanocode_backend_codex::client::TransportStats::default()),
            );
            let mut state =
                nanocode_backend_codex::client::__private::ManagedSessionState::new(vec![
                    ResponseItem::message(MessageRole::User, [ContentItem::input_text("turn 1")]),
                    ResponseItem::message(
                        MessageRole::Assistant,
                        [ContentItem::output_text("ok 1")],
                    ),
                ]);
            let _ = state.resume_continuation(&prev_id_run, 2);
            state.append([ResponseItem::message(
                MessageRole::User,
                [ContentItem::input_text(prompt_text)],
            )]);
            let request_history = state.generation_request();

            let mut stored_attempt = factory.generation(
                2,
                &request_history,
                Model::Sol62,
                nanocode_backend_codex::Thinking::default(),
                ServiceTier::Standard,
            );
            let full_when_stored = stored_attempt.prepare_transport_fallback_for_sim(true);
            let kept_prev_id = stored_attempt.previous_response_id().map(str::to_owned);

            let mut unstored_attempt = factory.generation(
                2,
                &request_history,
                Model::Sol62,
                nanocode_backend_codex::Thinking::default(),
                ServiceTier::Standard,
            );
            let full_when_unstored = unstored_attempt.prepare_transport_fallback_for_sim(false);

            Ok((full_when_stored, full_when_unstored, kept_prev_id))
        })?;

    if full_when_stored {
        return Err(
            "check 13 (stored_ws_renewal_drops_continuation): store_responses=true fallback forced full replay and dropped previous_response_id"
                .to_owned(),
        );
    }
    if !full_when_unstored {
        return Err("check 13: store_responses=false fallback must force full replay".to_owned());
    }
    if kept_prev_id.as_deref() != Some(prev_id.as_str()) {
        return Err(format!(
            "check 13: expected preserved previous_response_id={prev_id:?}, got {kept_prev_id:?}"
        ));
    }

    *digest = fnv(*digest, b"codex:check13:ok:");
    *digest = fnv(*digest, prev_id.as_bytes());
    stats.codex_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_prompt_cache_ttl_dropped(
    seed: u64,
    digest: &mut u64,
    stats: &mut PromptCacheStats,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "codex-check-ttl");
    let clock = Clock::new();
    let default_id = format!("codex-ttl-default-{seed}-{:x}", rng.draw());
    let ttl_id = format!("codex-ttl-12h-{seed}-{:x}", rng.draw());
    let prompt_def = format!("ttl default payload {:x}", rng.draw());
    let prompt1 = format!("ttl turn1 payload {:x}", rng.draw());
    let prompt2 = format!("ttl turn2 payload {:x}", rng.draw());
    let wire = SimWire::new(Arc::clone(&clock));
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_ttldef_{seed}"),
        text: "ack-def".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_ttl1_{seed}"),
        text: "ack-ttl-1".to_owned(),
    });
    wire.push_http(HttpPlan::ResponsesText {
        response_id: format!("resp_ttl2_{seed}"),
        text: "ack-ttl-2".to_owned(),
    });

    let wire_run = Arc::clone(&wire);
    run_to_completion(seed ^ 0x1014, &clock, async move {
        let def_env = SimGateEnv::new(&default_id)?;
        let openai_def = base_openai_https(&wire_run, Model::Astra62, false)?;
        let durable_def = def_env.open_durable(&default_id).await?;
        let (agent_def, _events_def) = openai_def
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable_def)
            .await
            .map_err(|err| format!("durability def: {err}"))?
            .build()
            .map_err(|err| format!("agent def build: {err}"))?;
        let _ = run_turn(&agent_def, &prompt_def, "ttl-def").await?;
        drop(agent_def);

        let env = SimGateEnv::new(&ttl_id)?;
        let openai1 = OpenAi::builder(OpenAiAuth::api_key("sk-sim"))
            .api_base_url(API_BASE)
            .transport(ResponsesTransport::Https)
            .model(Model::Astra62)
            .store(false)
            .websocket_warmup(false)
            .prompt_cache_ttl(PromptCacheTtl::TwelveHours)
            .host_transport(ArcSimWire(Arc::clone(&wire_run)))
            .build()
            .map_err(|err| format!("openai ttl1 build: {err}"))?;
        let durable1 = env.open_durable(&ttl_id).await?;
        let (agent1, _events1) = openai1
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable1)
            .await
            .map_err(|err| format!("durability ttl1: {err}"))?
            .build()
            .map_err(|err| format!("agent ttl1 build: {err}"))?;
        let _ = run_turn(&agent1, &prompt1, "ttl-t1").await?;
        drop(agent1);

        let openai2 = base_openai_https(&wire_run, Model::Astra62, false)?;
        let durable2 = env.reopen_durable(&ttl_id).await?;
        let (agent2, _events2) = openai2
            .into_builder()
            .workspace(sim_workspace())
            .tools(direct_empty_tools())
            .durability(durable2)
            .await
            .map_err(|err| format!("durability ttl2: {err}"))?
            .build()
            .map_err(|err| format!("agent ttl2 build: {err}"))?;
        let _ = run_turn(&agent2, &prompt2, "ttl-t2").await?;
        Ok(())
    })?;

    let reqs = wire.http_requests();
    if reqs.len() != 3 {
        return Err(format!(
            "codex_prompt_cache_ttl_dropped: expected 3 requests, got {}",
            reqs.len()
        ));
    }
    let def_body: Value = serde_json::from_str(&reqs[0].body).map_err(|e| e.to_string())?;
    if def_body.get("prompt_cache_options").is_some()
        || def_body.get("prompt_cache_retention").is_some()
    {
        return Err(format!(
            "codex_prompt_cache_ttl_dropped: default Codex config must omit prompt_cache_options and prompt_cache_retention: {def_body}"
        ));
    }
    for (idx, req) in reqs[1..].iter().enumerate() {
        let body: Value = serde_json::from_str(&req.body).map_err(|e| e.to_string())?;
        if body
            .pointer("/prompt_cache_options/ttl")
            .and_then(Value::as_str)
            != Some("12h")
        {
            return Err(format!(
                "codex_prompt_cache_ttl_dropped: turn {} missing prompt_cache_options.ttl=12h: {:?}",
                idx + 1,
                body.get("prompt_cache_options")
            ));
        }
    }

    feed_bytes(digest, b"codex:ttl:ok:");
    stats.codex_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}
