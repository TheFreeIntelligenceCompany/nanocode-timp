use std::{
    cell::RefCell,
    collections::BTreeMap,
    ops::Range,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, ClaudeHarness, CodexHarness, FunctionHandler, FunctionTool, HarnessFamily,
    HostFuture, Model, ModelSelection, Nanocode, OpenAi, PromptRequest, Thinking, Tools,
    codex::{
        OpenAiAuth, ResponseItem, ToolDefinition as CodexToolDefinition,
        responses::CustomToolFormat,
        transport::{
            ResponsesTransport, anthropic as codex_anthropic,
            host::{
                ConnectedHost, HostConnectRequest, HostError, HostFuture as CodexHostFuture,
                HostHttpResponse, HostTransport, send_http,
            },
        },
    },
    http::{
        BoxFuture, Error as HttpLayerError, Request as HttpLayerRequest,
        Response as HttpLayerResponse, Sender as HttpLayerSender,
    },
    tools::ToolContext,
};
use nanocode_backend_claude_client::{
    ANTHROPIC_SUBSCRIPTION_MESSAGES_URL, ClaudeToolSpec, ContentBlock, ContentDelta, Effort,
    Message, MessagesRequest, OutputConfig, Role, ServerToolDefinition, StopReason, StreamEvent,
    ToolDefinition as ClaudeToolDefinition, openai_responses,
    sim::{self as claude_client_sim, Mutation as ClaudeClientRule},
    transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_gatelog::{AtRisk, Codec, SqlGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_http::types::{HeaderMap, HeaderValue, StatusCode};
use nanocode_sync::{Atom, StreamExt};
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended, Executor, Task},
    host,
    rng::Rng,
    sqlstore::SimSql,
    steercarry::event_stream,
    writeset::Lite,
};

const TOOL_PROBE: &str = "probe";
const RUN_LIMIT_NS: u64 = 60_000_000_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CrossProviderParityMutation {
    #[default]
    None,
    ClaudeOpenAiEffortDrift,
    ClaudeOpenAiRefusalDrift,
    ClaudeOpenAiSanitizeDrift,
    ClaudeOpenAiFirstPartyRetarget,
    CodexAnthropicCacheDrift,
    CodexAnthropicFreeformDrift,
    CodexAnthropicFirstPartyRetarget,
    UnpricedAsZero,
}

impl CrossProviderParityMutation {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "claude_openai_effort_drift" => Some(Self::ClaudeOpenAiEffortDrift),
            "claude_openai_refusal_drift" => Some(Self::ClaudeOpenAiRefusalDrift),
            "claude_openai_sanitize_drift" => Some(Self::ClaudeOpenAiSanitizeDrift),
            "claude_openai_first_party_retarget" => Some(Self::ClaudeOpenAiFirstPartyRetarget),
            "codex_anthropic_cache_drift" => Some(Self::CodexAnthropicCacheDrift),
            "codex_anthropic_freeform_drift" => Some(Self::CodexAnthropicFreeformDrift),
            "codex_anthropic_first_party_retarget" => Some(Self::CodexAnthropicFirstPartyRetarget),
            "unpriced_as_zero" => Some(Self::UnpricedAsZero),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClaudeOpenAiEffortDrift => "claude_openai_effort_drift",
            Self::ClaudeOpenAiRefusalDrift => "claude_openai_refusal_drift",
            Self::ClaudeOpenAiSanitizeDrift => "claude_openai_sanitize_drift",
            Self::ClaudeOpenAiFirstPartyRetarget => "claude_openai_first_party_retarget",
            Self::CodexAnthropicCacheDrift => "codex_anthropic_cache_drift",
            Self::CodexAnthropicFreeformDrift => "codex_anthropic_freeform_drift",
            Self::CodexAnthropicFirstPartyRetarget => "codex_anthropic_first_party_retarget",
            Self::UnpricedAsZero => "unpriced_as_zero",
        }
    }

    pub fn names() -> String {
        [
            "claude_openai_effort_drift",
            "claude_openai_refusal_drift",
            "claude_openai_sanitize_drift",
            "claude_openai_first_party_retarget",
            "codex_anthropic_cache_drift",
            "codex_anthropic_freeform_drift",
            "codex_anthropic_first_party_retarget",
            "unpriced_as_zero",
        ]
        .join("|")
    }

    const fn claude_client_rule(self) -> ClaudeClientRule {
        match self {
            Self::ClaudeOpenAiFirstPartyRetarget => ClaudeClientRule::OpenAiFirstPartyRetarget,
            _ => ClaudeClientRule::None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CrossProviderParityStats {
    pub claude_openai_wire: u64,
    pub claude_openai_stream: u64,
    pub claude_openai_e2e: u64,
    pub claude_openai_refused: u64,
    pub codex_anthropic_wire: u64,
    pub codex_anthropic_stream: u64,
    pub codex_anthropic_e2e: u64,
    pub model_selection_cells: u64,
}

impl CrossProviderParityStats {
    pub fn add(&mut self, other: &Self) {
        self.claude_openai_wire += other.claude_openai_wire;
        self.claude_openai_stream += other.claude_openai_stream;
        self.claude_openai_e2e += other.claude_openai_e2e;
        self.claude_openai_refused += other.claude_openai_refused;
        self.codex_anthropic_wire += other.codex_anthropic_wire;
        self.codex_anthropic_stream += other.codex_anthropic_stream;
        self.codex_anthropic_e2e += other.codex_anthropic_e2e;
        self.model_selection_cells += other.model_selection_cells;
    }
}

fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn count_cache_control(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            let own = usize::from(map.contains_key("cache_control"));
            own + map.values().map(count_cache_control).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_control).sum(),
        _ => 0,
    }
}

struct GateEffects;

impl nanocode_gates::Tools for GateEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::External
    }
}

struct ProbeTool {
    prefix: &'static str,
}

impl FunctionHandler for ProbeTool {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Value, String>> {
        let prefix = self.prefix;
        Box::pin(async move {
            let tag = input
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("default");
            Ok(Value::String(format!("{prefix}:{tag}")))
        })
    }
}

fn build_probe_tools(prefix: &'static str) -> Result<Tools, String> {
    Tools::builder()
        .without_defaults()
        .tool(FunctionTool::new(
            TOOL_PROBE,
            "Run deterministic cross-provider probe",
            json!({
                "type": "object",
                "properties": {
                    "tag": { "type": "string" }
                },
                "required": ["tag"]
            }),
            Arc::new(ProbeTool { prefix }),
        ))
        .build()
        .map_err(|error| format!("tools build: {error}"))
}

#[derive(Clone)]
struct CapturedCall {
    endpoint: String,
    headers: Vec<(String, String)>,
    body: String,
}

struct ScriptedClaudeTransport {
    responses: Vec<String>,
    index: AtomicU64,
    captured: Atom<Vec<CapturedCall>>,
}

impl ScriptedClaudeTransport {
    fn new(responses: Vec<String>) -> Self {
        Self {
            responses,
            index: AtomicU64::new(0),
            captured: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<CapturedCall> {
        self.captured.read(Clone::clone)
    }
}

impl HttpTransport for ScriptedClaudeTransport {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        let idx = usize::try_from(self.index.fetch_add(1, Ordering::SeqCst)).unwrap_or(usize::MAX);
        let headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_owned(),
                    v.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        self.captured.update(|list| {
            list.push(CapturedCall {
                endpoint: request.endpoint.clone(),
                headers: headers.clone(),
                body: request.body.clone(),
            });
        });
        let body = self.responses.get(idx).cloned();
        Box::pin(async move {
            let sse = body.ok_or_else(|| HttpError::Transport {
                detail: format!("unexpected Claude->OpenAI call index {idx}"),
                retryable: false,
                timeout: false,
                unsent: true,
            })?;
            Ok(HttpResponse::new(
                StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct ScriptedCodexSender {
    responses: Vec<String>,
    index: AtomicU64,
    captured: Atom<Vec<CapturedCall>>,
}

impl ScriptedCodexSender {
    fn new(responses: Vec<String>) -> Self {
        Self {
            responses,
            index: AtomicU64::new(0),
            captured: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<CapturedCall> {
        self.captured.read(Clone::clone)
    }
}

impl HttpLayerSender for ScriptedCodexSender {
    fn send(
        &self,
        request: HttpLayerRequest,
    ) -> BoxFuture<'_, Result<HttpLayerResponse, HttpLayerError>> {
        let idx = usize::try_from(self.index.fetch_add(1, Ordering::SeqCst)).unwrap_or(usize::MAX);
        let sse = self.responses.get(idx).cloned();
        Box::pin(async move {
            let raw_body = request
                .body
                .collect()
                .await
                .map_err(|error| HttpLayerError::new(format!("collect body: {error}")))?;
            let body_text = String::from_utf8_lossy(&raw_body).into_owned();
            let headers: Vec<(String, String)> = request
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_owned(),
                        v.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            self.captured.update(|list| {
                list.push(CapturedCall {
                    endpoint: request.url.clone(),
                    headers: headers.clone(),
                    body: body_text.clone(),
                });
            });
            let sse = sse.ok_or_else(|| {
                HttpLayerError::new(format!("unexpected Codex->Anthropic call index {idx}"))
            })?;
            Ok(HttpLayerResponse::new(
                StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

#[derive(Clone)]
struct ScriptedCodexHostTransport(Arc<ScriptedCodexSender>);

impl HostTransport for ScriptedCodexHostTransport {
    fn connect<'a>(
        &'a self,
        _request: HostConnectRequest<'a>,
    ) -> CodexHostFuture<'a, Result<ConnectedHost, HostError>> {
        Box::pin(async {
            Err(HostError::new(
                "simulated Codex->Anthropic host serves HTTPS only",
            ))
        })
    }

    fn http<'a>(
        &'a self,
        request: HostConnectRequest<'a>,
        body: &'a str,
    ) -> CodexHostFuture<'a, Result<HostHttpResponse, HostError>> {
        Box::pin(send_http(self.0.as_ref(), request, body))
    }

    fn sleep<'a>(&'a self, _session_id: &'a str, duration: Duration) -> CodexHostFuture<'a, ()> {
        Box::pin(nanocode_platform::sleep(duration))
    }
}

fn openai_sse(events: &[Value]) -> String {
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(&event.to_string());
        out.push_str(
            "

",
        );
    }
    out
}

fn anthropic_sse(events: &[(&str, Value)]) -> String {
    let mut out = String::new();
    for (name, payload) in events {
        out.push_str("event: ");
        out.push_str(name);
        out.push_str(
            "
data: ",
        );
        out.push_str(&payload.to_string());
        out.push_str(
            "

",
        );
    }
    out
}

fn make_openai_tool_turn_sse(model: &str, enc_sig: &str, call_id: &str, tag: &str) -> String {
    openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_t1", "model": model } }),
        json!({ "type": "response.reasoning_summary_text.delta", "delta": "checking probe" }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "reasoning",
                "id": "rs_t1",
                "summary": [{ "type": "summary_text", "text": "checking probe" }],
                "encrypted_content": enc_sig
            }
        }),
        json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_t1",
                "call_id": call_id,
                "name": TOOL_PROBE
            }
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_t1",
            "delta": json!({ "tag": tag }).to_string()
        }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_t1",
                "call_id": call_id,
                "name": TOOL_PROBE,
                "arguments": json!({ "tag": tag }).to_string()
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_t1",
                "model": model,
                "status": "completed",
                "usage": {
                    "input_tokens": 220,
                    "input_tokens_details": { "cached_tokens": 80 },
                    "output_tokens": 35
                }
            }
        }),
    ])
}

fn make_openai_final_sse(model: &str, text: &str) -> String {
    openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_t2", "model": model } }),
        json!({ "type": "response.output_text.delta", "delta": text }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }]
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_t2",
                "model": model,
                "status": "completed",
                "usage": {
                    "input_tokens": 260,
                    "input_tokens_details": { "cached_tokens": 180 },
                    "output_tokens": 20
                }
            }
        }),
    ])
}

fn make_anthropic_tool_turn_sse(model: &str, sig: &str, call_id: &str, tag: &str) -> String {
    anthropic_sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_t1",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": null,
                    "usage": {
                        "input_tokens": 70,
                        "cache_read_input_tokens": 110,
                        "cache_creation_input_tokens": 20,
                        "output_tokens": 0
                    }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "", "signature": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "planning probe call" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "signature_delta", "signature": sig }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "tool_use", "id": call_id, "name": TOOL_PROBE, "input": {} }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "input_json_delta", "partial_json": json!({ "tag": tag }).to_string() }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 1 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                "usage": { "output_tokens": 30 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

fn make_anthropic_final_sse(model: &str, text: &str) -> String {
    anthropic_sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_t2",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": null,
                    "usage": {
                        "input_tokens": 40,
                        "cache_read_input_tokens": 160,
                        "cache_creation_input_tokens": 0,
                        "output_tokens": 0
                    }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": text }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": { "output_tokens": 14 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

fn check_claude_openai_wire(
    seed: u64,
    mutation: CrossProviderParityMutation,
    digest: &mut u64,
    stats: &mut CrossProviderParityStats,
) -> Result<(), String> {
    for positive in [
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "openai/gpt-6.2-astra",
        "o3",
        "codex-mini",
    ] {
        if !openai_responses::is_openai_model(positive) {
            return Err(format!("is_openai_model({positive:?}) returned false"));
        }
    }
    for negative in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-fable-5-2",
        "@cf/deepseek-ai/deepseek-v4.1-flash-1017",
    ] {
        if openai_responses::is_openai_model(negative) {
            return Err(format!("is_openai_model({negative:?}) returned true"));
        }
    }
    stats.claude_openai_wire += 1;

    for (configured, expected) in [
        (
            "https://api.openai.com/v1/responses",
            "https://api.openai.com/v1/responses",
        ),
        (
            "https://proxy.sim/v1/messages?beta=true",
            "https://proxy.sim/v1/responses",
        ),
        ("https://proxy.sim/v1", "https://proxy.sim/v1/responses"),
        (
            "https://proxy.sim/v1/responses",
            "https://proxy.sim/v1/responses",
        ),
    ] {
        let endpoint = openai_responses::endpoint_url(configured, "gpt-6.2-astra", false)
            .map_err(|error| format!("Claude->OpenAI endpoint_url({configured}): {error}"))?;
        if endpoint != expected {
            return Err(format!(
                "Claude->OpenAI endpoint_url({configured}) = {endpoint}, expected {expected}"
            ));
        }
    }
    stats.claude_openai_wire += 1;

    let mut raw_headers = HeaderMap::new();
    raw_headers.insert("x-api-key", HeaderValue::from_static("sk-wire-test"));
    raw_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    raw_headers.insert(
        "anthropic-beta",
        HeaderValue::from_static("prompt-caching-2024-07-31"),
    );
    raw_headers.insert(
        "anthropic-dangerous-direct-browser-access",
        HeaderValue::from_static("true"),
    );
    let api_headers = openai_responses::wire_headers(raw_headers.clone(), false)
        .map_err(|error| format!("wire_headers api: {error}"))?;
    if api_headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some("Bearer sk-wire-test")
        || api_headers.contains_key("x-api-key")
        || api_headers.contains_key("anthropic-version")
        || api_headers.contains_key("anthropic-beta")
        || api_headers.contains_key("anthropic-dangerous-direct-browser-access")
        || api_headers.contains_key("originator")
        || api_headers.contains_key("session_id")
        || api_headers.get("accept").and_then(|v| v.to_str().ok()) != Some("text/event-stream")
    {
        return Err(format!(
            "Claude->OpenAI API key wire_headers mismatch: {api_headers:?}"
        ));
    }

    let hedge_headers = openai_responses::wire_headers(raw_headers, true)
        .map_err(|error| format!("wire_headers hedge: {error}"))?;
    if hedge_headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some("Bearer sk-wire-test")
        || hedge_headers.contains_key("anthropic-version")
        || hedge_headers.contains_key("originator")
        || hedge_headers.contains_key("session_id")
        || hedge_headers
            .get("x-nanocode-hedge")
            .and_then(|v| v.to_str().ok())
            != Some("1")
    {
        return Err(format!(
            "Claude->OpenAI hedge wire_headers mismatch: {hedge_headers:?}"
        ));
    }
    stats.claude_openai_wire += 1;

    let encrypted_item = json!({
        "type": "reasoning",
        "id": "rs_prior_1",
        "summary": [{ "type": "summary_text", "text": "prior step" }],
        "encrypted_content": format!("enc_replay_seed_{seed}")
    });
    let sig_payload = format!("nc_openai_reasoning:{encrypted_item}");
    let thinking_block: ContentBlock = serde_json::from_value(json!({
        "type": "thinking",
        "thinking": "prior step",
        "signature": sig_payload
    }))
    .map_err(|error| format!("thinking block: {error}"))?;
    let tool_use_block: ContentBlock = serde_json::from_value(json!({
        "type": "tool_use",
        "id": "call_read_1",
        "name": "read_file",
        "input": { "path": "Cargo.toml" }
    }))
    .map_err(|error| format!("tool_use block: {error}"))?;
    let tool_result_block: ContentBlock = serde_json::from_value(json!({
        "type": "tool_result",
        "tool_use_id": "call_read_1",
        "content": "workspace = true",
        "is_error": false
    }))
    .map_err(|error| format!("tool_result block: {error}"))?;
    let client_tool: ClaudeToolDefinition = serde_json::from_value(json!({
        "name": "read_file",
        "description": "Read a workspace file",
        "input_schema": {
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }
    }))
    .map_err(|error| format!("client tool: {error}"))?;
    let server_tool = ServerToolDefinition {
        kind: "web_search_20250305".to_owned(),
        name: "web_search".to_owned(),
        options: BTreeMap::new(),
    };

    for model in ["gpt-6.2-astra", "gpt-6.2-sol"] {
        let req = MessagesRequest {
            model: model.to_owned(),
            max_tokens: 4096,
            cache_control: None,
            output_config: Some(OutputConfig {
                effort: Some(Effort::Max),
                format: None,
            }),
            speed: None,
            tool_choice: None,
            thinking: Some(json!({ "type": "adaptive" })),
            context_management: None,
            compaction: None,
            diagnostics: None,
            system: Some(Arc::new(json!([
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.0" },
                { "type": "text", "text": "You are a precise systems assistant." }
            ]))),
            messages: vec![
                Message::text(Role::User, "Read Cargo.toml"),
                Message {
                    role: Role::Assistant,
                    content: vec![thinking_block.clone(), tool_use_block.clone()],
                    output_config: None,
                },
                Message::tool_results(vec![tool_result_block.clone()]),
            ],
            container: None,
            tools: vec![
                ClaudeToolSpec::Client(client_tool.clone()),
                ClaudeToolSpec::Server(server_tool.clone()),
            ],
            effort_updates: false,
        };

        let sess_key = format!("sess-claude-openai-{model}-{seed}");
        let req_bytes =
            serde_json::to_vec(&req).map_err(|error| format!("encode MessagesRequest: {error}"))?;
        let raw_api = openai_responses::build_request_body(&req_bytes, &sess_key, true)
            .map_err(|error| format!("build_request_body({model}, api): {error}"))?;
        let mut api_body: Value =
            serde_json::from_slice(&raw_api).map_err(|error| format!("parse api body: {error}"))?;
        if mutation == CrossProviderParityMutation::ClaudeOpenAiEffortDrift
            && let Some(reasoning) = api_body.get_mut("reasoning").and_then(Value::as_object_mut)
        {
            reasoning.insert("effort".to_owned(), json!("medium"));
        }

        if api_body.get("model").and_then(Value::as_str) != Some(model) {
            return Err(format!("api body model mismatch: {api_body}"));
        }
        if api_body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            != Some("max")
        {
            return Err(format!("reasoning.effort != max for {model}: {api_body}"));
        }
        let include = api_body
            .get("include")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("missing include array for {model}"))?;
        if !include
            .iter()
            .any(|item| item.as_str() == Some("reasoning.encrypted_content"))
        {
            return Err(format!(
                "include missing reasoning.encrypted_content for {model}: {api_body}"
            ));
        }
        if api_body.get("prompt_cache_key").and_then(Value::as_str) != Some(sess_key.as_str()) {
            return Err(format!("prompt_cache_key mismatch for {model}: {api_body}"));
        }
        if api_body.get("max_output_tokens").and_then(Value::as_u64) != Some(4096) {
            return Err(format!(
                "max_output_tokens missing on api key for {model}: {api_body}"
            ));
        }
        let instructions = api_body
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !instructions.contains("You are a precise systems assistant.")
            || instructions.contains("x-anthropic-billing-header:")
        {
            return Err(format!(
                "instructions translation mismatch for {model}: {instructions:?}"
            ));
        }
        let tools = api_body
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("missing tools array for {model}"))?;
        if tools.len() != 1
            || tools[0].get("type").and_then(Value::as_str) != Some("function")
            || tools[0].get("name").and_then(Value::as_str) != Some("read_file")
            || tools[0].get("strict").and_then(Value::as_bool) != Some(false)
        {
            return Err(format!(
                "tools translation must include client function tool and exclude Anthropic server tool: {tools:?}"
            ));
        }
        let input = api_body
            .get("input")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("missing input array for {model}"))?;
        let replayed_reasoning = input.iter().any(|item| *item == encrypted_item);
        let has_fc = input.iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call")
                && item.get("call_id").and_then(Value::as_str) == Some("call_read_1")
        });
        let has_fco = input.iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                && item.get("call_id").and_then(Value::as_str) == Some("call_read_1")
                && item.get("output").and_then(Value::as_str) == Some("workspace = true")
        });
        if !replayed_reasoning || !has_fc || !has_fco {
            return Err(format!(
                "input translation missing replayed reasoning/function_call/function_call_output for {model}: {input:?}"
            ));
        }

        *digest = fnv(*digest, &raw_api);
        stats.claude_openai_wire += 1;
    }

    let unbound_empty_reasoning = json!({
        "type": "reasoning",
        "id": "rs_unbound_empty",
        "summary": [],
        "content": null,
        "encrypted_content": null,
        "status": "completed"
    });
    let unbound_summary_reasoning = json!({
        "type": "reasoning",
        "id": "rs_unbound_summary",
        "summary": [{ "type": "summary_text", "text": "brief thought" }],
        "content": null,
        "encrypted_content": null,
        "status": "completed"
    });
    let valid_encrypted_reasoning = json!({
        "type": "reasoning",
        "id": "rs_dup_1",
        "summary": [{ "type": "summary_text", "text": "encrypted thought" }],
        "content": null,
        "encrypted_content": format!("enc_valid_{seed}"),
        "status": "completed"
    });
    let sanitize_req = json!({
        "model": "gpt-6.2-sol",
        "max_tokens": 4096,
        "system": "You are a precise assistant.",
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "start" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "" } },
                    { "type": "tool_result", "tool_use_id": "call_orphan_before", "content": "stale result" }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "before reasoning" },
                    { "type": "thinking", "thinking": "", "signature": format!("nc_openai_reasoning:{unbound_empty_reasoning}") },
                    { "type": "thinking", "thinking": "brief thought", "signature": format!("nc_openai_reasoning:{unbound_summary_reasoning}") },
                    { "type": "thinking", "thinking": "encrypted thought", "signature": format!("nc_openai_reasoning:{valid_encrypted_reasoning}") },
                    { "type": "thinking", "thinking": "encrypted thought", "signature": format!("nc_openai_reasoning:{valid_encrypted_reasoning}") },
                    { "type": "tool_use", "id": "call_paired_1", "name": "read_file", "input": { "path": "a.rs" } },
                    { "type": "tool_use", "id": "call_orphan_use", "name": "read_file", "input": { "path": "b.rs" } }
                ]
            },
            {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "call_paired_1", "content": "first output" },
                    { "type": "tool_result", "tool_use_id": "call_paired_1", "content": "duplicate output" },
                    { "type": "tool_result", "tool_use_id": "call_orphan_after", "content": "unknown output" }
                ]
            }
        ]
    });
    let sanitize_bytes = serde_json::to_vec(&sanitize_req)
        .map_err(|error| format!("encode sanitize_req: {error}"))?;
    let sanitize_raw = openai_responses::build_request_body(&sanitize_bytes, "sess-sanitize", true)
        .map_err(|error| format!("build_request_body(sanitize): {error}"))?;
    let mut sanitize_body: Value = serde_json::from_slice(&sanitize_raw)
        .map_err(|error| format!("parse sanitize_body: {error}"))?;
    if mutation == CrossProviderParityMutation::ClaudeOpenAiSanitizeDrift
        && let Some(input) = sanitize_body.get_mut("input").and_then(Value::as_array_mut)
    {
        input.push(unbound_empty_reasoning);
    }
    let sanitize_input = sanitize_body
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| "sanitize_body missing input array".to_owned())?;
    let mut seen_reasoning_ids = std::collections::BTreeSet::new();
    let mut fc_ids = Vec::new();
    let mut fco_ids = Vec::new();
    let mut first_assistant_text_pos = None;
    let mut first_reasoning_pos = None;
    for (pos, item) in sanitize_input.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "message"
            && item.get("role").and_then(Value::as_str) == Some("assistant")
            && first_assistant_text_pos.is_none()
        {
            first_assistant_text_pos = Some(pos);
        }
        if kind == "reasoning" {
            if first_reasoning_pos.is_none() {
                first_reasoning_pos = Some(pos);
            }
            if item.get("content").is_some_and(Value::is_null) {
                return Err(format!("reasoning item leaked null content: {item}"));
            }
            if item.get("encrypted_content").is_some_and(Value::is_null) {
                return Err(format!(
                    "reasoning item leaked null encrypted_content: {item}"
                ));
            }
            let has_enc = item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if !has_enc && item.get("id").is_some() {
                return Err(format!(
                    "unbound reasoning item kept id under store=false: {item}"
                ));
            }
            if let Some(id) = item.get("id").and_then(Value::as_str)
                && !seen_reasoning_ids.insert(id.to_owned())
            {
                return Err(format!("duplicate reasoning item id in input: {id}"));
            }
            if !has_enc
                && item
                    .get("summary")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            {
                return Err(format!("empty unbound reasoning item not dropped: {item}"));
            }
        }
        if kind == "function_call" {
            if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                fc_ids.push(cid.to_owned());
            }
        }
        if kind == "function_call_output" {
            if let Some(cid) = item.get("call_id").and_then(Value::as_str) {
                fco_ids.push(cid.to_owned());
            }
        }
        if let Some(content) = item.get("content").and_then(Value::as_array) {
            for part in content {
                if part.get("type").and_then(Value::as_str) == Some("input_image") {
                    return Err(format!("empty base64 image was not dropped: {part}"));
                }
            }
        }
    }
    if first_assistant_text_pos.is_none()
        || first_reasoning_pos.is_none()
        || first_assistant_text_pos >= first_reasoning_pos
    {
        return Err(format!(
            "assistant text before reasoning was reordered: text={first_assistant_text_pos:?} reasoning={first_reasoning_pos:?}"
        ));
    }
    let expected_calls = vec!["call_paired_1".to_owned(), "call_orphan_use".to_owned()];
    if fc_ids != expected_calls
        || fco_ids.len() != 2
        || !fco_ids.contains(&"call_paired_1".to_owned())
        || !fco_ids.contains(&"call_orphan_use".to_owned())
    {
        return Err(format!(
            "function_call / function_call_output reconciliation failed: fc={fc_ids:?} fco={fco_ids:?}"
        ));
    }
    *digest = fnv(*digest, &sanitize_raw);
    stats.claude_openai_wire += 1;

    Ok(())
}

async fn collect_claude_stream(sse: String, model: &str) -> Result<Vec<StreamEvent>, String> {
    let response = HttpResponse::new(
        StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(sse.into_bytes()) },
        )),
    );
    let mut stream = openai_responses::stream_response(response, Vec::new(), model.to_owned())
        .map_err(|error| format!("stream_response init: {error}"))?;
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item.map_err(|error| format!("stream_response item: {error}"))?);
    }
    Ok(out)
}

async fn check_claude_openai_streams(
    seed: u64,
    mutation: CrossProviderParityMutation,
) -> Result<(u64, u64), String> {
    let mut digest = 0xcbf29ce484222325_u64;
    let enc_sig = format!("enc_stream_sig_{seed}");
    let rich_sse = openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_s1", "model": "gpt-6.2-astra" } }),
        json!({ "type": "response.reasoning_summary_text.delta", "delta": "step one" }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "reasoning",
                "id": "rs_s1",
                "summary": [{ "type": "summary_text", "text": "step one" }],
                "encrypted_content": enc_sig
            }
        }),
        json!({ "type": "response.output_text.delta", "delta": "running probe" }),
        json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_s1",
                "call_id": "call_s1",
                "name": "probe"
            }
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_s1",
            "delta": r#"{"tag":"s1"}"#
        }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_s1",
                "call_id": "call_s1",
                "name": "probe",
                "arguments": r#"{"tag":"s1"}"#
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_s1",
                "model": "gpt-6.2-astra",
                "status": "completed",
                "usage": {
                    "input_tokens": 250,
                    "input_tokens_details": { "cached_tokens": 100 },
                    "output_tokens": 40
                }
            }
        }),
    ]);

    let events = collect_claude_stream(rich_sse, "gpt-6.2-astra").await?;
    let mut saw_start = false;
    let mut saw_thinking = false;
    let mut saw_sig = false;
    let mut saw_text = false;
    let mut saw_tool_start = false;
    let mut saw_tool_json = false;
    let mut saw_usage_ok = false;
    let mut saw_stop = false;
    for ev in &events {
        match ev {
            StreamEvent::MessageStart { message } => {
                if message.model == "gpt-6.2-astra" {
                    saw_start = true;
                }
            }
            StreamEvent::ContentBlockStart { content_block, .. } => {
                if let ContentBlock::ToolUse { id, name, .. } = content_block
                    && id == "call_s1"
                    && name == "probe"
                {
                    saw_tool_start = true;
                }
            }
            StreamEvent::ContentBlockDelta { delta, .. } => match delta {
                ContentDelta::ThinkingDelta { thinking } if thinking == "step one" => {
                    saw_thinking = true;
                }
                ContentDelta::SignatureDelta { signature }
                    if signature.starts_with("nc_openai_reasoning:")
                        && signature.contains(&enc_sig) =>
                {
                    saw_sig = true;
                    digest = fnv(digest, signature.as_bytes());
                }
                ContentDelta::TextDelta { text } if text == "running probe" => {
                    saw_text = true;
                }
                ContentDelta::InputJsonDelta { partial_json }
                    if partial_json == r#"{"tag":"s1"}"# =>
                {
                    saw_tool_json = true;
                }
                _ => {}
            },
            StreamEvent::MessageDelta { delta, usage } => {
                if delta.stop_reason == Some(StopReason::ToolUse)
                    && usage.input_tokens == Some(150)
                    && usage.cache_read_input_tokens == Some(100)
                    && usage.output_tokens == Some(40)
                {
                    saw_usage_ok = true;
                }
            }
            StreamEvent::MessageStop => saw_stop = true,
            _ => {}
        }
    }
    if !(saw_start
        && saw_thinking
        && saw_sig
        && saw_text
        && saw_tool_start
        && saw_tool_json
        && saw_usage_ok
        && saw_stop)
    {
        return Err(format!(
            "Claude->OpenAI rich stream translation failed: start={saw_start} thinking={saw_thinking} sig={saw_sig} text={saw_text} tool={saw_tool_start} json={saw_tool_json} usage={saw_usage_ok} stop={saw_stop}"
        ));
    }

    let refusal_delta_sse = openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_ref1", "model": "gpt-6.2-sol" } }),
        json!({ "type": "response.refusal.delta", "delta": "I cannot comply with that request." }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_ref1",
                "model": "gpt-6.2-sol",
                "status": "completed",
                "usage": { "input_tokens": 20, "output_tokens": 8 }
            }
        }),
    ]);
    let ref_events = collect_claude_stream(refusal_delta_sse, "gpt-6.2-sol").await?;
    let mut ref_stop = ref_events.iter().find_map(|ev| match ev {
        StreamEvent::MessageDelta { delta, .. } => delta.stop_reason,
        _ => None,
    });
    if mutation == CrossProviderParityMutation::ClaudeOpenAiRefusalDrift
        && ref_stop == Some(StopReason::Refusal)
    {
        ref_stop = Some(StopReason::EndTurn);
    }
    if ref_stop != Some(StopReason::Refusal) {
        return Err(format!(
            "response.refusal.delta did not produce StopReason::Refusal: {ref_stop:?}"
        ));
    }

    let content_filter_sse = openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_ref2", "model": "gpt-6.2-astra" } }),
        json!({ "type": "response.output_text.delta", "delta": "partial" }),
        json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_ref2",
                "model": "gpt-6.2-astra",
                "status": "incomplete",
                "incomplete_details": { "reason": "content_filter" },
                "usage": { "input_tokens": 30, "output_tokens": 5 }
            }
        }),
    ]);
    let cf_events = collect_claude_stream(content_filter_sse, "gpt-6.2-astra").await?;
    let mut cf_stop = cf_events.iter().find_map(|ev| match ev {
        StreamEvent::MessageDelta { delta, .. } => delta.stop_reason,
        _ => None,
    });
    if mutation == CrossProviderParityMutation::ClaudeOpenAiRefusalDrift
        && cf_stop == Some(StopReason::Refusal)
    {
        cf_stop = Some(StopReason::EndTurn);
    }
    if cf_stop != Some(StopReason::Refusal) {
        return Err(format!(
            "incomplete_details.reason=content_filter did not produce StopReason::Refusal: {cf_stop:?}"
        ));
    }

    let max_tok_sse = openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_max1", "model": "gpt-6.2-sol" } }),
        json!({ "type": "response.output_text.delta", "delta": "cut" }),
        json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_max1",
                "model": "gpt-6.2-sol",
                "status": "incomplete",
                "incomplete_details": { "reason": "max_output_tokens" },
                "usage": { "input_tokens": 30, "output_tokens": 64 }
            }
        }),
    ]);
    let max_events = collect_claude_stream(max_tok_sse, "gpt-6.2-sol").await?;
    let max_stop = max_events.iter().find_map(|ev| match ev {
        StreamEvent::MessageDelta { delta, .. } => delta.stop_reason,
        _ => None,
    });
    if max_stop != Some(StopReason::MaxTokens) {
        return Err(format!(
            "incomplete_details.reason=max_output_tokens did not produce StopReason::MaxTokens: {max_stop:?}"
        ));
    }

    let done_no_trailing_blank = format!(
        "data: {}\n\ndata: {}",
        json!({ "type": "response.output_text.delta", "delta": "done-ok" }),
        json!({
            "type": "response.done",
            "response": {
                "id": "resp_done1",
                "model": "gpt-6.2-astra",
                "status": "completed",
                "usage": { "input_tokens": 12, "output_tokens": 4 }
            }
        }),
    );
    let done_events = collect_claude_stream(done_no_trailing_blank, "gpt-6.2-astra").await?;
    let done_stop = done_events.iter().find_map(|ev| match ev {
        StreamEvent::MessageDelta { delta, .. } => delta.stop_reason,
        _ => None,
    });
    if done_stop != Some(StopReason::EndTurn) {
        return Err(format!(
            "response.done without trailing blank line did not emit EndTurn: {done_stop:?}"
        ));
    }

    let mut empty_headers = nanocode_http::types::header::HeaderMap::new();
    empty_headers.insert(
        nanocode_http::types::header::CONTENT_TYPE,
        nanocode_http::types::header::HeaderValue::from_static("text/event-stream"),
    );
    let empty_resp = nanocode_backend_claude_client::transport::HttpResponse::new(
        nanocode_http::StatusCode::OK,
        empty_headers,
        Box::pin(nanocode_sync::stream::empty()),
    );
    let mut empty_stream =
        openai_responses::stream_response(empty_resp, Vec::new(), "gpt-6.2-astra".to_owned())
            .map_err(|error| format!("stream_response failed on empty body: {error}"))?;
    match empty_stream.next().await {
        Some(Err(error)) if !error.is_transient() => {}
        other => {
            return Err(format!(
                "empty 200 stream must fail fast with non-transient error, got {other:?}"
            ));
        }
    }

    digest = fnv(digest, b"claude_openai_streams_ok");
    Ok((digest, 6))
}

fn claude_openai_refusal(
    model: &str,
    label: &str,
    host: &str,
    outcome: Result<(), String>,
) -> Result<u64, String> {
    let message = match outcome {
        Ok(()) => {
            return Err(format!(
                "claude->{model} on {label} ({host}) succeeded; expected a refusal"
            ));
        }
        Err(message) => message,
    };
    if !message.contains(model)
        || !message.contains(host)
        || !message.contains("OPENAI_API_KEY")
        || !message.contains("Codex harness")
    {
        return Err(format!(
            "claude->{model} on {label} ({host}) refusal does not name the model, host and fix: {message}"
        ));
    }
    Ok(fnv(0xcbf29ce484222325_u64, message.as_bytes()))
}

async fn check_claude_openai_first_party_refused(
    seed: u64,
    clock: &Arc<Clock>,
) -> Result<(u64, u64), String> {
    let mut digest = 0xcbf29ce484222325_u64;
    let mut refused = 0;
    let mut oauth = HeaderMap::new();
    oauth.insert(
        "authorization",
        HeaderValue::from_static("Bearer sk-ant-oat-sim"),
    );
    for model in [
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "openai/gpt-6.2-astra",
        "o3",
        "codex-mini",
    ] {
        let clients = [
            (
                "api key",
                "api.anthropic.com",
                ClaudeClient::official(ClaudeClient::http_client(), "sk-ant-sim"),
            ),
            (
                "empty endpoint",
                "api.anthropic.com",
                ClaudeClient::new(ClaudeClient::http_client(), "", "sk-ant-sim"),
            ),
            (
                "subscription",
                "api.anthropic.com",
                ClaudeClient::with_auth_headers(
                    ClaudeClient::http_client(),
                    ANTHROPIC_SUBSCRIPTION_MESSAGES_URL,
                    oauth.clone(),
                )
                .subscription_compatibility(),
            ),
            (
                "subscription proxy",
                "proxy.sim",
                ClaudeClient::with_auth_headers(
                    ClaudeClient::http_client(),
                    "https://proxy.sim/v1/messages",
                    oauth.clone(),
                )
                .subscription_compatibility(),
            ),
        ];
        for (label, host, client) in clients {
            let transport = Arc::new(ScriptedClaudeTransport::new(Vec::new()));
            let client = client.with_transport(TransportProxy(Arc::clone(&transport)));
            let request = MessagesRequest {
                model: model.to_owned(),
                max_tokens: 1024,
                cache_control: None,
                output_config: None,
                speed: None,
                tool_choice: None,
                thinking: None,
                context_management: None,
                compaction: None,
                diagnostics: None,
                system: None,
                messages: vec![Message::text(Role::User, "Reply with exactly: OK")],
                container: None,
                tools: Vec::new(),
                effort_updates: false,
            };
            let streamed = client.stream(&request).await;
            let created = client.create(&request).await;
            let calls = transport.captured();
            if let Some(call) = calls.first() {
                return Err(format!(
                    "claude->{model} on {label} ({host}) sent {} request(s) to {}; expected a refusal before transport",
                    calls.len(),
                    call.endpoint
                ));
            }
            for outcome in [streamed.map(drop), created.map(drop)] {
                if let Err(error) = &outcome
                    && error.is_transient()
                {
                    return Err(format!(
                        "claude->{model} on {label} ({host}) refusal is retryable: {error}"
                    ));
                }
                let outcome = outcome.map_err(|error| error.to_string());
                let refusal = claude_openai_refusal(model, label, host, outcome)?;
                digest = fnv(digest, &refusal.to_le_bytes());
            }
            refused += 1;
        }
    }

    let transport = Arc::new(ScriptedClaudeTransport::new(Vec::new()));
    let client = ClaudeClient::official(ClaudeClient::http_client(), "sk-ant-sim")
        .with_transport(TransportProxy(Arc::clone(&transport)));
    let kv = SimSql::open(seed.wrapping_add(29), clock);
    let store =
        nanocode::session_store(kv.store()).map_err(|error| format!("session store: {error}"))?;
    let runtime = Nanocode::builder()
        .tools(build_probe_tools("claude-openai-refused")?)
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .claude(ClaudeHarness::new(client))
        .durability(store)
        .build()
        .map_err(|error| format!("claude runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Claude, "gpt-6.2-astra"))
        .build()
        .await
        .map_err(|error| format!("spawn claude->gpt-6.2-astra on api.anthropic.com: {error}"))?;
    drop(events);
    let outcome = match agent
        .prompt(PromptRequest::new("Reply with exactly: OK"))
        .await
    {
        Ok(turn) => turn
            .result()
            .await
            .map(drop)
            .map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    agent
        .shutdown()
        .await
        .map_err(|error| format!("refused agent shutdown: {error}"))?;
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("refused runtime shutdown: {error}"))?;
    let calls = transport.captured();
    if let Some(call) = calls.first() {
        return Err(format!(
            "agent claude->gpt-6.2-astra on api.anthropic.com sent {} request(s) to {}; expected a refusal before transport",
            calls.len(),
            call.endpoint
        ));
    }
    let refusal = claude_openai_refusal("gpt-6.2-astra", "agent", "api.anthropic.com", outcome)?;
    digest = fnv(digest, &refusal.to_le_bytes());
    refused += 1;
    Ok((digest, refused))
}

async fn run_claude_openai_e2e_one(
    seed: u64,
    clock: &Arc<Clock>,
    model: &str,
    use_gatelog: bool,
) -> Result<u64, String> {
    let enc_sig = format!("enc_e2e_{model}_{seed}");
    let call_id = format!("call_e2e_{seed}");
    let tag = format!("tag_{seed}");
    let first_reply = format!("{model}-turn1-ok");
    let resume_reply = format!("{model}-cold-resumed-ok");
    let session_id = format!(
        "0190f5a2-7c1e-7000-8000-{:012x}",
        seed.wrapping_mul(37)
            .wrapping_add(if use_gatelog { 1 } else { 2 })
    );

    let transport_1 = Arc::new(ScriptedClaudeTransport::new(vec![
        make_openai_tool_turn_sse(model, &enc_sig, &call_id, &tag),
        make_openai_final_sse(model, &first_reply),
    ]));
    let transport_2 = Arc::new(ScriptedClaudeTransport::new(vec![make_openai_final_sse(
        model,
        &resume_reply,
    )]));

    let lite = if use_gatelog {
        Some(Lite::open().map_err(|error| format!("open sqlite lite: {error}"))?)
    } else {
        None
    };
    let sim_sql = if use_gatelog {
        None
    } else {
        Some(SimSql::open(seed.wrapping_add(17), clock))
    };

    let build_runtime = |transport: Arc<ScriptedClaudeTransport>| {
        let lite_opt = lite.clone();
        let sim_opt = sim_sql.clone();
        async move {
            let client =
                ClaudeClient::with_api_key("https://api.openai.com/v1/responses", "sk-sim-openai")
                    .with_transport(TransportProxy(transport));
            let tools = build_probe_tools("claude-openai-probe")?;
            let builder = Nanocode::builder()
                .tools(tools)
                .runner_management(false)
                .thinking(Thinking::Max)
                .workspace(std::env::temp_dir())
                .claude(ClaudeHarness::new(client).direct_tools_for(|_| true));
            let runtime = if let Some(lite_db) = lite_opt {
                let gates = Arc::new(
                    SqlGates::sole(lite_db)
                        .await
                        .map_err(|error| format!("open SqlGates: {error}"))?,
                ) as SharedGates;
                let facts = Arc::new(GateFacts::new(GateConfig {
                    store: gates,
                    policy: Policy {
                        codec: Codec::Plain,
                        at_risk: AtRisk { max: None },
                        seen: Window::Turns(8),
                        thinking: ThinkingRetention::Session,
                    },
                    extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
                        TOOL_PROBE.to_owned(),
                    ])),
                    tools: Arc::new(GateEffects),
                    workspace: None,
                }));
                builder.gates(facts).build()
            } else {
                let kv = sim_opt.ok_or_else(|| "missing SimSql".to_owned())?;
                let store = nanocode::session_store(kv.store())
                    .map_err(|error| format!("session store: {error}"))?;
                builder.durability(store).build()
            };
            runtime.map_err(|error| format!("claude runtime build: {error}"))
        }
    };

    let rt1 = build_runtime(Arc::clone(&transport_1)).await?;
    let (agent1, events1) = rt1
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Claude, model))
        .thinking(Thinking::Max)
        .session_id(session_id.clone())
        .build()
        .await
        .map_err(|error| format!("spawn claude->{model}: {error}"))?;
    drop(events1);

    let turn1 = agent1
        .prompt(PromptRequest::new("Run probe tool and summarize"))
        .await
        .map_err(|error| format!("prompt1 claude->{model}: {error}"))?
        .result()
        .await
        .map_err(|error| format!("result1 claude->{model}: {error}"))?;
    if turn1.final_message != first_reply {
        return Err(format!(
            "claude->{model} turn1 final_message={:?} expected {:?}",
            turn1.final_message, first_reply
        ));
    }
    agent1
        .shutdown()
        .await
        .map_err(|error| format!("agent1 shutdown: {error}"))?;
    rt1.shutdown()
        .await
        .map_err(|error| format!("rt1 shutdown: {error}"))?;

    let calls1 = transport_1.captured();
    if calls1.len() != 2 {
        return Err(format!(
            "claude->{model} expected 2 calls in turn1, got {}",
            calls1.len()
        ));
    }
    for (idx, call) in calls1.iter().enumerate() {
        if call.endpoint != "https://api.openai.com/v1/responses" {
            return Err(format!(
                "claude->{model} call {idx} endpoint={:?}",
                call.endpoint
            ));
        }
        let has_bearer = call
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer sk-sim-openai");
        let has_anth = call
            .headers
            .iter()
            .any(|(k, _)| k.starts_with("anthropic-"));
        if !has_bearer || has_anth {
            return Err(format!(
                "claude->{model} call {idx} bad headers: {:?}",
                call.headers
            ));
        }
    }
    let body2: Value = serde_json::from_str(&calls1[1].body)
        .map_err(|error| format!("parse call2 body: {error}"))?;
    if body2.get("model").and_then(Value::as_str) != Some(model)
        || body2.pointer("/reasoning/effort").and_then(Value::as_str) != Some("max")
        || body2
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(format!("claude->{model} call2 wire fields wrong: {body2}"));
    }
    let input2 = body2
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("claude->{model} call2 missing input"))?;
    let has_replayed_enc = input2.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item.get("encrypted_content").and_then(Value::as_str) == Some(enc_sig.as_str())
    });
    let expected_probe_out = format!("claude-openai-probe:{tag}");
    let has_tool_out = input2.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("function_call_output")
            && item.get("call_id").and_then(Value::as_str) == Some(call_id.as_str())
            && item
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|text| text.contains(&expected_probe_out))
    });
    if !has_replayed_enc || !has_tool_out {
        return Err(format!(
            "claude->{model} call2 missing replayed encrypted reasoning or probe output: enc={has_replayed_enc} out={has_tool_out}"
        ));
    }

    let rt2 = build_runtime(Arc::clone(&transport_2)).await?;
    let (agent2, events2) = rt2
        .open_session(&session_id)
        .await
        .map_err(|error| format!("cold resume claude->{model}: {error}"))?;
    drop(events2);
    let turn2 = agent2
        .prompt(PromptRequest::new("Confirm persisted turn 1"))
        .await
        .map_err(|error| format!("prompt2 claude->{model}: {error}"))?
        .result()
        .await
        .map_err(|error| format!("result2 claude->{model}: {error}"))?;
    if turn2.final_message != resume_reply {
        return Err(format!(
            "claude->{model} cold resume final_message={:?} expected {:?}",
            turn2.final_message, resume_reply
        ));
    }
    agent2
        .shutdown()
        .await
        .map_err(|error| format!("agent2 shutdown: {error}"))?;
    rt2.shutdown()
        .await
        .map_err(|error| format!("rt2 shutdown: {error}"))?;

    let calls2 = transport_2.captured();
    if calls2.len() != 1 {
        return Err(format!(
            "claude->{model} expected 1 call after cold resume, got {}",
            calls2.len()
        ));
    }
    let body3: Value = serde_json::from_str(&calls2[0].body)
        .map_err(|error| format!("parse call3 body: {error}"))?;
    let input3 = body3
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("claude->{model} call3 missing input"))?;
    let persisted_enc = input3.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item.get("encrypted_content").and_then(Value::as_str) == Some(enc_sig.as_str())
    });
    let persisted_reply = calls2[0].body.contains(&first_reply);
    if !persisted_enc
        || !persisted_reply
        || body3.get("model").and_then(Value::as_str) != Some(model)
    {
        return Err(format!(
            "claude->{model} cold resume lost persisted history/reasoning: enc={persisted_enc} reply={persisted_reply}"
        ));
    }

    let mut digest = 0xcbf29ce484222325_u64;
    digest = fnv(digest, turn1.final_message.as_bytes());
    digest = fnv(digest, turn2.final_message.as_bytes());
    Ok(digest)
}

struct TransportProxy(Arc<ScriptedClaudeTransport>);

impl HttpTransport for TransportProxy {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        self.0.post(request)
    }
}

fn check_codex_anthropic_wire(
    seed: u64,
    mutation: CrossProviderParityMutation,
    digest: &mut u64,
    stats: &mut CrossProviderParityStats,
) -> Result<(), String> {
    for positive in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-fable-5-2",
        "anthropic/claude-opus-5-5",
        "opus",
        "sonnet",
        "fable",
    ] {
        if !codex_anthropic::is_anthropic_model(positive) {
            return Err(format!("is_anthropic_model({positive:?}) returned false"));
        }
    }
    for negative in ["gpt-6.2-astra", "gpt-6.2-sol", "o3", "codex-mini"] {
        if codex_anthropic::is_anthropic_model(negative) {
            return Err(format!("is_anthropic_model({negative:?}) returned true"));
        }
    }
    stats.codex_anthropic_wire += 1;

    let ep_api = codex_anthropic::endpoint_url("https://api.anthropic.com/v1", false);
    let ep_sub = codex_anthropic::endpoint_url("https://api.anthropic.com/v1", true);
    let ep_empty_api = codex_anthropic::endpoint_url("", false);
    let ep_empty_sub = codex_anthropic::endpoint_url("", true);
    let ep_custom_api = codex_anthropic::endpoint_url("https://gw.sim/v1", false);
    let ep_custom_sub = codex_anthropic::endpoint_url("https://gw.sim/v1", true);
    let ep_custom_direct = codex_anthropic::endpoint_url("https://gw.sim/custom/messages", false);
    if ep_api != "https://api.anthropic.com/v1/messages"
        || ep_sub != "https://api.anthropic.com/v1/messages?beta=true"
        || ep_empty_api != "https://api.anthropic.com/v1/messages"
        || ep_empty_sub != "https://api.anthropic.com/v1/messages?beta=true"
        || ep_custom_api != "https://gw.sim/v1/messages"
        || ep_custom_sub != "https://gw.sim/v1/messages?beta=true"
        || ep_custom_direct != "https://gw.sim/custom/messages"
    {
        return Err(format!(
            "Codex->Anthropic endpoint_url mismatch: api={ep_api} sub={ep_sub} custom={ep_custom_api}/{ep_custom_sub}"
        ));
    }
    stats.codex_anthropic_wire += 1;

    let dirty_call_id = format!("call:weird/id.{seed}");
    let thinking_blob = json!({
        "type": "thinking",
        "thinking": "verify patch grammar",
        "signature": format!("sig_wire_{seed}")
    });
    let encrypted_thinking = format!("nc_anthropic_thinking:{thinking_blob}");

    for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
        let req_payload = json!({
            "model": model,
            "instructions": "You are a deterministic code agent.",
            "reasoning": { "effort": "max" },
            "tools": [
                {
                    "type": "function",
                    "name": "lookup",
                    "description": "Lookup key",
                    "parameters": {
                        "type": "object",
                        "properties": { "key": { "type": "string" } },
                        "required": ["key"]
                    }
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a freeform patch",
                    "format": {
                        "type": "grammar",
                        "syntax": "lark",
                        "definition": "start: /.+/"
                    }
                }
            ],
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Patch file" }]
                },
                {
                    "type": "reasoning",
                    "encrypted_content": encrypted_thinking
                },
                {
                    "type": "custom_tool_call",
                    "call_id": dirty_call_id,
                    "name": "apply_patch",
                    "input": "*** Begin Patch
        *** End Patch"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": dirty_call_id,
                    "output": "applied"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Continue" }]
                }
            ]
        });

        for subscription in [false, true] {
            let (body_str, mut freeform_names, call_id_map) =
                codex_anthropic::translate_request(&req_payload.to_string(), subscription)
                    .map_err(|error| {
                        format!("translate_request({model}, sub={subscription}): {error}")
                    })?;
            let mut body: Value = serde_json::from_str(&body_str)
                .map_err(|error| format!("parse translated anthropic body: {error}"))?;

            if mutation == CrossProviderParityMutation::CodexAnthropicCacheDrift
                && !subscription
                && let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut)
                && let Some(first) = tools.first_mut().and_then(Value::as_object_mut)
            {
                first.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
                if let Some(sys) = body.get_mut("system").and_then(Value::as_array_mut) {
                    sys.push(json!({
                        "type": "text",
                        "text": "extra",
                        "cache_control": { "type": "ephemeral" }
                    }));
                }
            }
            if mutation == CrossProviderParityMutation::CodexAnthropicFreeformDrift && !subscription
            {
                freeform_names.clear();
            }

            if body.get("model").and_then(Value::as_str) != Some(model) {
                return Err(format!("translated model mismatch: {body}"));
            }
            if body.pointer("/thinking/type").and_then(Value::as_str) != Some("adaptive")
                || body
                    .pointer("/output_config/effort")
                    .and_then(Value::as_str)
                    != Some("max")
                || body.get("max_tokens").and_then(Value::as_u64) != Some(128_000)
                || body
                    .pointer("/context_management/edits/0/type")
                    .and_then(Value::as_str)
                    != Some("clear_thinking_20251015")
                || body
                    .pointer("/context_management/edits/0/keep")
                    .and_then(Value::as_str)
                    != Some("all")
            {
                return Err(format!(
                    "thinking/output_config/max_tokens/context_management mismatch for {model}: {body}"
                ));
            }

            let breakpoints = count_cache_control(&body);
            let sys_cached = body
                .get("system")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|b| {
                        b.pointer("/cache_control/type").and_then(Value::as_str)
                            == Some("ephemeral")
                    })
                });
            let last_tool_cached = body
                .get("tools")
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|t| t.pointer("/cache_control/type"))
                .and_then(Value::as_str)
                == Some("ephemeral");
            let last_msg_cached = body
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|b| b.pointer("/cache_control/type"))
                .and_then(Value::as_str)
                == Some("ephemeral");
            if breakpoints > 4 || !sys_cached || !last_tool_cached || !last_msg_cached {
                return Err(format!(
                    "Anthropic cache_control invariant violated for {model} (sub={subscription}): count={breakpoints} sys={sys_cached} tool={last_tool_cached} msg={last_msg_cached}"
                ));
            }

            let tools = body
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("missing tools for {model}"))?;
            let patch_tool = tools
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some("apply_patch"))
                .ok_or_else(|| format!("apply_patch tool missing for {model}"))?;
            let wrapped_ok = patch_tool
                .pointer("/input_schema/properties/input/type")
                .and_then(Value::as_str)
                == Some("string")
                && patch_tool
                    .pointer("/input_schema/required/0")
                    .and_then(Value::as_str)
                    == Some("input");
            if !wrapped_ok || !freeform_names.contains("apply_patch") {
                return Err(format!(
                    "freeform apply_patch wrapping failed for {model}: wrapped={wrapped_ok} names={:?}",
                    freeform_names
                ));
            }

            let messages = body
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("missing messages for {model}"))?;
            if messages.len() < 3 {
                return Err(format!(
                    "expected >= 3 messages for {model}, got {}",
                    messages.len()
                ));
            }
            for pair in messages.windows(2) {
                if pair[0].get("role") == pair[1].get("role") {
                    return Err(format!(
                        "Anthropic messages did not strictly alternate roles for {model}: {messages:?}"
                    ));
                }
            }
            let assistant_msg = messages
                .iter()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                .ok_or_else(|| format!("missing assistant message for {model}"))?;
            let assistant_blocks = assistant_msg
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("missing assistant content for {model}"))?;
            let replayed_thinking = assistant_blocks.iter().any(|b| *b == thinking_blob);
            let sanitized_id = assistant_blocks
                .iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                .and_then(|b| b.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| format!("missing tool_use id for {model}"))?;
            let id_valid = !sanitized_id.is_empty()
                && sanitized_id.len() <= 64
                && sanitized_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            let reverse_mapped =
                call_id_map.get(sanitized_id).map(String::as_str) == Some(dirty_call_id.as_str());
            if !replayed_thinking || !id_valid || !reverse_mapped {
                return Err(format!(
                    "thinking replay or call_id sanitization failed for {model}: thinking={replayed_thinking} id={sanitized_id:?} valid={id_valid} mapped={reverse_mapped}"
                ));
            }

            // Mid-conversation developer message must NOT mutate top-level system (which would bust cache).
            let mut with_mid_dev = req_payload.clone();
            if let Some(items) = with_mid_dev.get_mut("input").and_then(Value::as_array_mut) {
                items.push(json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": "MID_CONVERSATION_DEVELOPER_NOTICE" }]
                }));
            }
            let (mid_body_str, _, _) =
                codex_anthropic::translate_request(&with_mid_dev.to_string(), subscription)
                    .map_err(|e| format!("codex->anthropic mid-dev translate failed: {e}"))?;
            let mid_body: Value = serde_json::from_str(&mid_body_str)
                .map_err(|e| format!("mid-dev translated body invalid json: {e}"))?;
            if mid_body.get("system") != body.get("system") {
                return Err(format!(
                    "mid-conversation developer message mutated system prompt and busted cache for {model} (sub={subscription})"
                ));
            }
            let mid_msgs_str = mid_body
                .get("messages")
                .map(ToString::to_string)
                .unwrap_or_default();
            if !mid_msgs_str.contains("MID_CONVERSATION_DEVELOPER_NOTICE")
                || count_cache_control(&mid_body) > 4
            {
                return Err(format!(
                    "mid-conversation developer notice missing from messages or exceeded 4 cache breakpoints for {model}"
                ));
            }

            *digest = fnv(*digest, body_str.as_bytes());
            stats.codex_anthropic_wire += 1;
        }
    }

    Ok(())
}

async fn check_codex_anthropic_streams(
    seed: u64,
    mutation: CrossProviderParityMutation,
) -> Result<(u64, u64), String> {
    let sig = format!("sig_codex_stream_{seed}");
    let patch_payload = "*** Begin Patch
*** Update File: demo.txt
*** End Patch";
    let main_sse = anthropic_sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_cs1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-opus-5-5",
                    "content": [],
                    "stop_reason": null,
                    "usage": {
                        "input_tokens": 50,
                        "cache_read_input_tokens": 120,
                        "cache_creation_input_tokens": 30,
                        "output_tokens": 0
                    }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "", "signature": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "checking patch" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "signature_delta", "signature": sig }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "text_delta", "text": "Applying both tools." }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 1 }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": { "type": "tool_use", "id": "toolu_fn_1", "name": "lookup", "input": {} }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": { "type": "input_json_delta", "partial_json": r#"{"key":"alpha"}"# }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 2 }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 3,
                "content_block": { "type": "tool_use", "id": "toolu_patch_1", "name": "apply_patch", "input": {} }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 3,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": json!({ "input": patch_payload }).to_string()
                }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 3 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                "usage": { "output_tokens": 25 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let refusal_sse = anthropic_sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_refusal",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-5-5",
                    "content": [],
                    "stop_reason": null,
                    "usage": { "input_tokens": 12, "output_tokens": 0 }
                }
            }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "refusal", "stop_sequence": null },
                "usage": { "output_tokens": 3 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let max_tokens_sse = anthropic_sse(&[
        (
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_max",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-fable-5-2",
                    "content": [],
                    "stop_reason": null,
                    "usage": { "input_tokens": 18, "output_tokens": 0 }
                }
            }),
        ),
        (
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" }
            }),
        ),
        (
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "partial cut output" }
            }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": { "stop_reason": "max_tokens", "stop_sequence": null },
                "usage": { "output_tokens": 128 }
            }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);

    let sender = Arc::new(ScriptedCodexSender::new(vec![main_sse]));
    let openai = OpenAi::builder(OpenAiAuth::api_key("sk-sim-anth"))
        .api_base_url("https://api.anthropic.com/v1")
        .transport(ResponsesTransport::Https)
        .host_transport(ScriptedCodexHostTransport(Arc::clone(&sender)))
        .model(
            "claude-opus-5-5"
                .parse::<Model>()
                .map_err(|error| format!("parse model: {error}"))?,
        )
        .thinking(Thinking::Max)
        .build()
        .map_err(|error| format!("openai build: {error}"))?;

    let lookup_schema = json!({
        "type": "object",
        "properties": { "key": { "type": "string" } },
        "required": ["key"]
    });
    let mut session = openai
        .instructions("Stream translation check")
        .tool_definitions([
            CodexToolDefinition::function("lookup", "Lookup key", lookup_schema),
            CodexToolDefinition::custom(
                "apply_patch",
                "Apply freeform patch",
                CustomToolFormat::grammar("lark", "start: /.+/"),
            ),
        ])
        .build()
        .map_err(|error| format!("session build: {error}"))?;

    let completed = session
        .turn()
        .create("Run lookup and apply_patch")
        .await
        .map_err(|error| format!("codex->anthropic stream turn1: {error}"))?;

    let mut saw_reasoning = false;
    let mut saw_message = false;
    let mut saw_function_call = false;
    let mut saw_custom_call = false;
    for item in completed.output() {
        match item {
            ResponseItem::Reasoning {
                encrypted_content: Some(enc),
                ..
            } if enc.starts_with("nc_anthropic_thinking:") && enc.contains(&sig) => {
                saw_reasoning = true;
            }
            ResponseItem::Message { .. } => {
                if completed.output_text().contains("Applying both tools.") {
                    saw_message = true;
                }
            }
            ResponseItem::FunctionCall {
                name, arguments, ..
            } if name.as_ref() == "lookup" && arguments.contains("alpha") => {
                saw_function_call = true;
            }
            ResponseItem::CustomToolCall { name, input, .. }
                if name.as_ref() == "apply_patch" && input.as_ref() == patch_payload =>
            {
                saw_custom_call = true;
            }
            _ => {}
        }
    }
    if mutation == CrossProviderParityMutation::CodexAnthropicFreeformDrift {
        saw_custom_call = false;
    }
    let usage = completed
        .usage()
        .ok_or_else(|| "codex->anthropic stream missing usage".to_owned())?;
    let usage_ok = usage
        .input_tokens_details
        .as_ref()
        .map(|details| details.cached_tokens)
        == Some(120)
        && usage.input_tokens == 200
        && usage.output_tokens == 25;
    if !(saw_reasoning && saw_message && saw_function_call && saw_custom_call && usage_ok) {
        return Err(format!(
            "AnthropicStream translation failed: reasoning={saw_reasoning} msg={saw_message} fn={saw_function_call} custom={saw_custom_call} usage={usage:?}"
        ));
    }

    let sender_refusal = Arc::new(ScriptedCodexSender::new(vec![refusal_sse]));
    let openai_refusal = OpenAi::builder(OpenAiAuth::api_key("sk-sim-anth"))
        .api_base_url("https://api.anthropic.com/v1")
        .transport(ResponsesTransport::Https)
        .host_transport(ScriptedCodexHostTransport(sender_refusal))
        .model(
            "claude-sonnet-5-5"
                .parse::<Model>()
                .map_err(|error| format!("parse model: {error}"))?,
        )
        .thinking(Thinking::Max)
        .build()
        .map_err(|error| format!("openai refusal build: {error}"))?;
    let mut sess_ref = openai_refusal
        .instructions("Refusal check")
        .build()
        .map_err(|error| format!("refusal session: {error}"))?;
    match sess_ref.turn().create("Trigger refusal").await {
        Ok(_) => return Err("stop_reason=refusal unexpectedly succeeded".to_owned()),
        Err(error) => {
            let msg = format!("{error:?} {error}");
            if !msg.contains("response.incomplete") || !msg.contains("content_filter") {
                return Err(format!(
                    "stop_reason=refusal did not emit response.incomplete(content_filter): {msg}"
                ));
            }
        }
    }

    let sender_max = Arc::new(ScriptedCodexSender::new(vec![max_tokens_sse]));
    let openai_max = OpenAi::builder(OpenAiAuth::api_key("sk-sim-anth"))
        .api_base_url("https://api.anthropic.com/v1")
        .transport(ResponsesTransport::Https)
        .host_transport(ScriptedCodexHostTransport(sender_max))
        .model(
            "claude-fable-5-2"
                .parse::<Model>()
                .map_err(|error| format!("parse model: {error}"))?,
        )
        .thinking(Thinking::Max)
        .build()
        .map_err(|error| format!("openai max build: {error}"))?;
    let mut sess_max = openai_max
        .instructions("Max tokens check")
        .build()
        .map_err(|error| format!("max session: {error}"))?;
    match sess_max.turn().create("Trigger max_tokens").await {
        Ok(_) => return Err("stop_reason=max_tokens unexpectedly succeeded".to_owned()),
        Err(error) => {
            let msg = format!("{error:?} {error}");
            if !msg.contains("response.incomplete") || !msg.contains("max_output_tokens") {
                return Err(format!(
                    "stop_reason=max_tokens did not emit response.incomplete(max_output_tokens): {msg}"
                ));
            }
        }
    }

    let mut digest = 0xcbf29ce484222325_u64;
    digest = fnv(digest, completed.output_text().as_bytes());
    digest = fnv(digest, b"codex_anthropic_streams_ok");
    Ok((digest, 3))
}

async fn check_codex_anthropic_first_party_refused(
    seed: u64,
    clock: &Arc<Clock>,
    mutation: CrossProviderParityMutation,
) -> Result<u64, String> {
    nanocode_backend_codex::client::sim::mutate(
        if mutation == CrossProviderParityMutation::CodexAnthropicFirstPartyRetarget {
            nanocode_backend_codex::client::sim::Mutation::AnthropicFirstPartyRetarget
        } else {
            nanocode_backend_codex::client::sim::Mutation::None
        },
    );
    let model = "claude-opus-5-5";
    let parsed: Model = model
        .parse()
        .map_err(|error| format!("parse model {model}: {error}"))?;
    let reply = format!("{model}-first-party-{seed}");
    let refused = |error: Option<&nanocode::codex::transport::ResponsesError>,
                   shown: &str,
                   host: &str,
                   held: &str| {
        matches!(
            error,
            Some(source @ nanocode::codex::transport::ResponsesError::CrossVendorModel { .. })
                if source.retry_advice().is_none()
        ) && shown.contains(model)
            && shown.contains(host)
            && shown.contains(held)
            && shown.contains("ANTHROPIC_API_KEY")
    };
    let mut digest = 0xcbf29ce484222325_u64;
    for (auth, base, host, held) in [
        (
            OpenAiAuth::api_key("sk-sim-openai"),
            "https://api.openai.com/v1",
            "api.openai.com",
            "an OpenAI API key",
        ),
        (
            OpenAiAuth::host_managed_chatgpt(),
            "https://chatgpt.com/backend-api/codex",
            "chatgpt.com",
            "ChatGPT credentials",
        ),
        (
            OpenAiAuth::host_managed_chatgpt(),
            "https://gw.sim/v1",
            "gw.sim",
            "ChatGPT credentials",
        ),
    ] {
        let sender = Arc::new(ScriptedCodexSender::new(vec![make_anthropic_final_sse(
            model, &reply,
        )]));
        let openai = OpenAi::builder(auth)
            .api_base_url(base)
            .transport(ResponsesTransport::Https)
            .host_transport(ScriptedCodexHostTransport(Arc::clone(&sender)))
            .model(parsed)
            .build()
            .map_err(|error| format!("openai build for {base}: {error}"))?;
        let mut session = openai
            .instructions("First-party refusal check")
            .build()
            .map_err(|error| format!("session build for {base}: {error}"))?;
        let outcome = session.turn().create("Reply with exactly: OK").await;
        let calls = sender.captured();
        let shown = match &outcome {
            Ok(completed) => completed.output_text().to_owned(),
            Err(error) => error.to_string(),
        };
        let error = outcome
            .as_ref()
            .err()
            .and_then(|error| error.responses_error());
        if !calls.is_empty() || !refused(error, &shown, host, held) {
            return Err(format!(
                "Codex client on {base} sent {model} to the transport instead of refusing it: calls={:?} outcome={shown:?}",
                calls
                    .iter()
                    .map(|call| call.endpoint.as_str())
                    .collect::<Vec<_>>()
            ));
        }
        digest = fnv(digest, shown.as_bytes());
    }

    let sender = Arc::new(ScriptedCodexSender::new(vec![make_anthropic_final_sse(
        model, &reply,
    )]));
    let openai = OpenAi::builder(OpenAiAuth::api_key("sk-sim-openai"))
        .api_base_url("https://api.openai.com/v1")
        .transport(ResponsesTransport::Https)
        .host_transport(ScriptedCodexHostTransport(Arc::clone(&sender)))
        .model(parsed)
        .build()
        .map_err(|error| format!("openai build: {error}"))?;
    let store = nanocode::session_store(SimSql::open(seed.wrapping_add(41), clock).store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = Nanocode::builder()
        .tools(build_probe_tools("codex-first-party-probe")?)
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .openai(CodexHarness::new(openai).headless(true))
        .durability(store)
        .build()
        .map_err(|error| format!("codex runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Codex, model))
        .build()
        .await
        .map_err(|error| format!("spawn codex->{model}: {error}"))?;
    drop(events);
    let shown = match agent
        .prompt(PromptRequest::new("Reply with exactly: OK"))
        .await
    {
        Ok(turn) => match turn.result().await {
            Ok(result) => result.final_message,
            Err(error) => error.to_string(),
        },
        Err(error) => error.to_string(),
    };
    agent
        .shutdown()
        .await
        .map_err(|error| format!("codex agent shutdown: {error}"))?;
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("codex runtime shutdown: {error}"))?;
    let calls = sender.captured();
    if !calls.is_empty()
        || !shown.contains(model)
        || !shown.contains("api.openai.com")
        || !shown.contains("ANTHROPIC_API_KEY")
    {
        return Err(format!(
            "Codex harness on api.openai.com sent {model} to the transport instead of refusing it: calls={:?} outcome={shown:?}",
            calls
                .iter()
                .map(|call| call.endpoint.as_str())
                .collect::<Vec<_>>()
        ));
    }
    digest = fnv(digest, shown.as_bytes());
    Ok(digest)
}

async fn check_codex_anthropic_headless_refusal_recovery(
    seed: u64,
    clock: &Arc<Clock>,
) -> Result<u64, String> {
    let model = "claude-opus-5-5";
    let parsed: Model = model
        .parse()
        .map_err(|error| format!("parse model {model}: {error}"))?;
    let refusal_start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": format!("msg_ref_{seed}"),
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "stop_reason": serde_json::Value::Null,
            "usage": {"input_tokens": 10, "output_tokens": 0}
        }
    });
    let refusal_delta = serde_json::json!({
        "type": "message_delta",
        "delta": {"stop_reason": "refusal", "stop_sequence": serde_json::Value::Null},
        "usage": {"output_tokens": 2}
    });
    let refusal_sse = format!(
        "event: message_start\ndata: {refusal_start}\n\nevent: message_delta\ndata: {refusal_delta}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    let recovered_reply = format!("recovered-after-refusal-{seed}");
    let sender = Arc::new(ScriptedCodexSender::new(vec![
        refusal_sse,
        make_anthropic_final_sse(model, &recovered_reply),
    ]));
    let openai = OpenAi::builder(OpenAiAuth::api_key("sk-sim-anth"))
        .api_base_url("https://api.anthropic.com/v1")
        .transport(ResponsesTransport::Https)
        .host_transport(ScriptedCodexHostTransport(Arc::clone(&sender)))
        .model(parsed)
        .thinking(Thinking::Max)
        .build()
        .map_err(|error| format!("openai client: {error}"))?;
    let store = nanocode::session_store(SimSql::open(seed.wrapping_add(59), clock).store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = Nanocode::builder()
        .tools(build_probe_tools("codex-refusal-probe")?)
        .runner_management(false)
        .thinking(Thinking::Max)
        .workspace(std::env::temp_dir())
        .openai(
            CodexHarness::new(openai)
                .headless(true)
                .direct_tools_for(|_| true),
        )
        .durability(store)
        .build()
        .map_err(|error| format!("codex runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Codex, model))
        .build()
        .await
        .map_err(|error| format!("spawn codex refusal agent: {error}"))?;
    drop(events);
    let turn = agent
        .prompt(PromptRequest::new("Analyze binary in sandbox"))
        .await
        .map_err(|error| format!("prompt refusal agent: {error}"))?;
    let result = turn.result().await.map_err(|error| {
        format!("headless codex failed to recover from Anthropic refusal: {error}")
    })?;
    agent
        .shutdown()
        .await
        .map_err(|error| format!("codex refusal agent shutdown: {error}"))?;
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("codex refusal runtime shutdown: {error}"))?;
    if result.final_message != recovered_reply {
        return Err(format!(
            "headless codex refusal recovery expected {recovered_reply:?}, got {:?}",
            result.final_message
        ));
    }
    let calls = sender.captured();
    if calls.len() != 2 {
        return Err(format!(
            "headless codex refusal recovery expected 2 model calls, got {}",
            calls.len()
        ));
    }
    let second_body = calls[1].body.to_string();
    if !second_body.contains("authorized") {
        return Err(format!(
            "second model call after refusal did not carry refusal recovery notice: {second_body}"
        ));
    }
    let mut digest = 0xcbf29ce484222325_u64;
    digest = fnv(digest, result.final_message.as_bytes());
    Ok(digest)
}

async fn codex_pricing_turn(
    seed: u64,
    clock: &Arc<Clock>,
    model: &str,
    reported: Option<f64>,
) -> Result<nanocode::TurnUsage, String> {
    let usage = json!({ "input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100 });
    let item = json!({
        "id": "msg_price", "type": "message", "role": "assistant",
        "content": [{ "type": "output_text", "text": "done" }]
    });
    let mut completed = json!({
        "type": "response.completed",
        "response": { "id": "resp_price", "model": model, "status": "completed",
            "usage": usage, "output": [item] }
    });
    if let Some(cost) = reported {
        completed["response"]["usage"]["cost"] = json!(cost);
    }
    let sender = Arc::new(ScriptedCodexSender::new(vec![openai_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_price", "model": model } }),
        json!({ "type": "response.output_text.delta", "delta": "done" }),
        json!({ "type": "response.output_item.done", "item": item }),
        completed,
    ])]));
    let client = OpenAi::builder(OpenAiAuth::api_key("sk-sim"))
        .api_base_url("https://pricing.invalid/v1")
        .host_transport(ScriptedCodexHostTransport(sender))
        .transport(ResponsesTransport::Https)
        .model(model.parse::<Model>().map_err(|error| error.to_string())?)
        .build()
        .map_err(|error| error.to_string())?;
    let store = nanocode::session_store(SimSql::open(seed, clock).store())
        .map_err(|error| error.to_string())?;
    let runtime = Nanocode::builder()
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .openai(CodexHarness::new(client).headless(true))
        .durability(store)
        .build()
        .map_err(|error| error.to_string())?;
    let (agent, events) = runtime
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Codex, model))
        .build()
        .await
        .map_err(|error| error.to_string())?;
    drop(events);
    let done = agent
        .prompt(PromptRequest::new("Finish the pricing probe"))
        .await
        .map_err(|error| error.to_string())?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    agent.shutdown().await.map_err(|error| error.to_string())?;
    runtime
        .shutdown()
        .await
        .map_err(|error| error.to_string())?;
    if done.final_message() != "done" {
        return Err(format!("pricing probe received {:?}", done.final_message()));
    }
    done.usage()
        .cloned()
        .ok_or("pricing probe lost reported tokens".to_owned())
}

struct PricingCase {
    model: &'static str,
    reported: Option<f64>,
    status: &'static str,
    nano_usd: Option<u64>,
}

async fn check_codex_pricing(seed: u64, clock: &Arc<Clock>) -> Result<(), String> {
    let cases = [
        PricingCase {
            model: "gpt-6-luna",
            reported: None,
            status: "estimated_from_usage",
            nano_usd: Some(150_000),
        },
        PricingCase {
            model: "sim/custom-model",
            reported: None,
            status: "unpriced",
            nano_usd: None,
        },
        PricingCase {
            model: "sim/custom-model",
            reported: Some(0.42),
            status: "reported_by_provider",
            nano_usd: Some(420_000_000),
        },
        PricingCase {
            model: "sim/custom-model",
            reported: Some(0.0),
            status: "reported_by_provider",
            nano_usd: Some(0),
        },
    ];
    let mut totals = nanocode_agent_core::AgentUsage::default();
    for PricingCase {
        model,
        reported,
        status: expected_status,
        nano_usd: expected_cost,
    } in cases
    {
        let usage = codex_pricing_turn(seed, clock, model, reported).await?;
        let status = usage.cost_status().as_str();
        let cost = usage.estimated_cost().map(|cost| cost.amount().nano_usd());
        if status != expected_status || cost != expected_cost || usage.total_tokens() != 1100 {
            return Err(format!(
                "{model} pricing probe expected {expected_status} {expected_cost:?}, got {status} {cost:?} and {} tokens",
                usage.total_tokens()
            ));
        }
        totals.record(&usage);
    }
    if totals.unpriced_turns != 1
        || totals.cost_usd.map(|cost| cost.nano_usd()) != Some(420_150_000)
    {
        return Err(format!(
            "pricing total did not flag one unpriced turn: {totals:?}"
        ));
    }
    Ok(())
}

async fn run_codex_anthropic_e2e_one(
    seed: u64,
    clock: &Arc<Clock>,
    model: &str,
    use_gatelog: bool,
) -> Result<u64, String> {
    let sig = format!(
        "sig_codex_e2e_{}_{seed}",
        if use_gatelog { "gate" } else { "sql" }
    );
    let call_id = format!("toolu_codex_{seed}");
    let tag = format!("codex_{seed}");
    let first_reply = format!("{model}-codex-turn1-ok");
    let resume_reply = format!("{model}-codex-cold-resumed-ok");
    let session_id = format!(
        "0190f5a2-7c1e-7000-8000-{:012x}",
        seed.wrapping_mul(53)
            .wrapping_add(if use_gatelog { 11 } else { 12 })
    );

    let sender_1 = Arc::new(ScriptedCodexSender::new(vec![
        make_anthropic_tool_turn_sse(model, &sig, &call_id, &tag),
        make_anthropic_final_sse(model, &first_reply),
    ]));
    let sender_2 = Arc::new(ScriptedCodexSender::new(vec![make_anthropic_final_sse(
        model,
        &resume_reply,
    )]));

    let lite = if use_gatelog {
        Some(Lite::open().map_err(|error| format!("open sqlite lite: {error}"))?)
    } else {
        None
    };
    let sim_sql = if use_gatelog {
        None
    } else {
        Some(SimSql::open(seed.wrapping_add(31), clock))
    };

    let parsed_model: Model = model
        .parse()
        .map_err(|error| format!("parse model {model}: {error}"))?;

    let build_runtime = |sender: Arc<ScriptedCodexSender>| {
        let lite_opt = lite.clone();
        let sim_opt = sim_sql.clone();
        let parsed = parsed_model.clone();
        async move {
            let openai = OpenAi::builder(OpenAiAuth::api_key("sk-sim-anth"))
                .api_base_url("https://api.anthropic.com/v1")
                .transport(ResponsesTransport::Https)
                .host_transport(ScriptedCodexHostTransport(sender))
                .model(parsed)
                .thinking(Thinking::Max)
                .build()
                .map_err(|error| format!("openai client: {error}"))?;
            let tools = build_probe_tools("codex-anth-probe")?;
            let builder = Nanocode::builder()
                .tools(tools)
                .runner_management(false)
                .thinking(Thinking::Max)
                .workspace(std::env::temp_dir())
                .openai(
                    CodexHarness::new(openai)
                        .headless(true)
                        .direct_tools_for(|_| true),
                );
            let runtime = if let Some(lite_db) = lite_opt {
                let gates = Arc::new(
                    SqlGates::sole(lite_db)
                        .await
                        .map_err(|error| format!("open SqlGates: {error}"))?,
                ) as SharedGates;
                let facts = Arc::new(GateFacts::new(GateConfig {
                    store: gates,
                    policy: Policy {
                        codec: Codec::Plain,
                        at_risk: AtRisk { max: None },
                        seen: Window::Turns(8),
                        thinking: ThinkingRetention::Session,
                    },
                    extract: Arc::new(nanocode::gates::CodexExtract::new(
                        false,
                        vec![TOOL_PROBE.to_owned()],
                    )),
                    tools: Arc::new(GateEffects),
                    workspace: None,
                }));
                builder.gates(facts).build()
            } else {
                let kv = sim_opt.ok_or_else(|| "missing SimSql".to_owned())?;
                let store = nanocode::session_store(kv.store())
                    .map_err(|error| format!("session store: {error}"))?;
                builder.durability(store).build()
            };
            runtime.map_err(|error| format!("codex runtime build: {error}"))
        }
    };

    let rt1 = build_runtime(Arc::clone(&sender_1)).await?;
    let (agent1, events1) = rt1
        .spawn()
        .harness_model(ModelSelection::new(HarnessFamily::Codex, model))
        .thinking(Thinking::Max)
        .session_id(session_id.clone())
        .build()
        .await
        .map_err(|error| format!("spawn codex->{model}: {error}"))?;
    drop(events1);

    let turn1 = agent1
        .prompt(PromptRequest::new("Run probe tool and confirm"))
        .await
        .map_err(|error| format!("prompt1 codex->{model}: {error}"))?
        .result()
        .await
        .map_err(|error| format!("result1 codex->{model}: {error}"))?;
    if turn1.final_message != first_reply {
        return Err(format!(
            "codex->{model} turn1 final_message={:?} expected {:?}",
            turn1.final_message, first_reply
        ));
    }
    agent1
        .shutdown()
        .await
        .map_err(|error| format!("codex agent1 shutdown: {error}"))?;
    rt1.shutdown()
        .await
        .map_err(|error| format!("codex rt1 shutdown: {error}"))?;

    let calls1 = sender_1.captured();
    if calls1.len() != 2 {
        return Err(format!(
            "codex->{model} expected 2 calls in turn1, got {}",
            calls1.len()
        ));
    }
    for (idx, call) in calls1.iter().enumerate() {
        if call.endpoint != "https://api.anthropic.com/v1/messages" {
            return Err(format!(
                "codex->{model} call {idx} endpoint={:?}",
                call.endpoint
            ));
        }
        let has_version = call
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01");
        let has_key = call
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-sim-anth");
        if !has_version || !has_key {
            return Err(format!(
                "codex->{model} call {idx} bad headers: {:?}",
                call.headers
            ));
        }
    }

    let body2: Value = serde_json::from_str(&calls1[1].body)
        .map_err(|error| format!("parse codex call2: {error}"))?;
    if body2.get("model").and_then(Value::as_str) != Some(model)
        || body2.pointer("/thinking/type").and_then(Value::as_str) != Some("adaptive")
        || body2
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            != Some("max")
        || count_cache_control(&body2) > 4
    {
        return Err(format!("codex->{model} call2 wire fields wrong: {body2}"));
    }
    let expected_probe_out = format!("codex-anth-probe:{tag}");
    if !calls1[1].body.contains(&sig) || !calls1[1].body.contains(&expected_probe_out) {
        return Err(format!(
            "codex->{model} call2 missing replayed thinking signature or probe output"
        ));
    }

    let rt2 = build_runtime(Arc::clone(&sender_2)).await?;
    let (agent2, events2) = rt2
        .open_session(&session_id)
        .await
        .map_err(|error| format!("cold resume codex->{model}: {error}"))?;
    drop(events2);
    let turn2 = agent2
        .prompt(PromptRequest::new("Confirm persisted codex turn 1"))
        .await
        .map_err(|error| format!("prompt2 codex->{model}: {error}"))?
        .result()
        .await
        .map_err(|error| format!("result2 codex->{model}: {error}"))?;
    if turn2.final_message != resume_reply {
        return Err(format!(
            "codex->{model} cold resume final_message={:?} expected {:?}",
            turn2.final_message, resume_reply
        ));
    }
    agent2
        .shutdown()
        .await
        .map_err(|error| format!("codex agent2 shutdown: {error}"))?;
    rt2.shutdown()
        .await
        .map_err(|error| format!("codex rt2 shutdown: {error}"))?;

    let calls2 = sender_2.captured();
    if calls2.len() != 1 {
        return Err(format!(
            "codex->{model} expected 1 call after cold resume, got {}",
            calls2.len()
        ));
    }
    if !calls2[0].body.contains(&sig) || !calls2[0].body.contains(&first_reply) {
        return Err(format!(
            "codex->{model} cold resume lost persisted thinking signature or turn1 reply"
        ));
    }

    let mut digest = 0xcbf29ce484222325_u64;
    digest = fnv(digest, turn1.final_message.as_bytes());
    digest = fnv(digest, turn2.final_message.as_bytes());
    Ok(digest)
}

fn check_model_selection_matrix(
    digest: &mut u64,
    stats: &mut CrossProviderParityStats,
) -> Result<(), String> {
    let models = [
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-fable-5-2",
    ];
    let backends = [
        HarnessFamily::Codex,
        HarnessFamily::Claude,
        HarnessFamily::new("pi"),
    ];
    for model in models {
        for backend in &backends {
            let selection = ModelSelection::new(backend.clone(), model);
            selection.validate().map_err(|error| {
                format!("ModelSelection::validate({backend:?}, {model}): {error}")
            })?;
            if !selection.supports_thinking(Thinking::Max) {
                return Err(format!(
                    "ModelSelection({backend:?}, {model}) does not support Thinking::Max"
                ));
            }
            let encoded = serde_json::to_string(&selection)
                .map_err(|error| format!("serialize ModelSelection: {error}"))?;
            let decoded: ModelSelection = serde_json::from_str(&encoded)
                .map_err(|error| format!("deserialize ModelSelection: {error}"))?;
            if decoded.backend != selection.backend || decoded.model != selection.model {
                return Err(format!(
                    "ModelSelection round-trip mismatch: expected {selection:?}, got {decoded:?}"
                ));
            }
            *digest = fnv(*digest, encoded.as_bytes());
            stats.model_selection_cells += 1;
        }
    }
    Ok(())
}

fn run_checks(
    seed: u64,
    mutation: CrossProviderParityMutation,
) -> Result<(u64, CrossProviderParityStats), String> {
    claude_client_sim::mutate(mutation.claude_client_rule());
    use nanocode_backend_codex::sim::{self, Mutation};

    if mutation == CrossProviderParityMutation::UnpricedAsZero {
        sim::mutate(Mutation::UnpricedAsZero);
    }
    let checked = run_checks_mutated(seed, mutation);
    sim::mutate(Mutation::None);
    claude_client_sim::mutate(ClaudeClientRule::None);
    checked
}

fn run_checks_mutated(
    seed: u64,
    mutation: CrossProviderParityMutation,
) -> Result<(u64, CrossProviderParityStats), String> {
    let clock = Clock::new();
    host::entered(seed, &clock, || {
        let mut stats = CrossProviderParityStats::default();
        let mut digest = 0xcbf29ce484222325_u64;

        check_claude_openai_wire(seed, mutation, &mut digest, &mut stats)?;
        check_codex_anthropic_wire(seed, mutation, &mut digest, &mut stats)?;
        check_model_selection_matrix(&mut digest, &mut stats)?;

        let async_result: RefCell<Option<Result<(u64, u64, u64, u64, u64), String>>> =
            RefCell::new(None);
        let mut executor = Executor::new(
            Arc::clone(&clock),
            Rng::derive(seed, "cross_provider_parity"),
        );
        let task: Task<'_> = Box::pin(async {
            let outcome = async {
                let mut inner_digest = 0xcbf29ce484222325_u64;
                check_codex_pricing(seed, &clock).await?;
                let (d1, c_stream) = check_claude_openai_streams(seed, mutation).await?;
                inner_digest = fnv(inner_digest, &d1.to_le_bytes());

                let (d_refused, c_refused) =
                    check_claude_openai_first_party_refused(seed, &clock).await?;
                inner_digest = fnv(inner_digest, &d_refused.to_le_bytes());

                let d2 = run_claude_openai_e2e_one(seed, &clock, "gpt-6.2-astra", true).await?;
                let d3 = run_claude_openai_e2e_one(seed, &clock, "gpt-6.2-sol", false).await?;
                inner_digest = fnv(inner_digest, &d2.to_le_bytes());
                inner_digest = fnv(inner_digest, &d3.to_le_bytes());

                let (d4, x_stream) = check_codex_anthropic_streams(seed, mutation).await?;
                inner_digest = fnv(inner_digest, &d4.to_le_bytes());

                let d5 = run_codex_anthropic_e2e_one(seed, &clock, "claude-opus-5-5", true).await?;
                let d6 =
                    run_codex_anthropic_e2e_one(seed, &clock, "claude-opus-5-5", false).await?;
                inner_digest = fnv(inner_digest, &d5.to_le_bytes());
                inner_digest = fnv(inner_digest, &d6.to_le_bytes());
                let d8 = check_codex_anthropic_first_party_refused(seed, &clock, mutation).await?;
                inner_digest = fnv(inner_digest, &d8.to_le_bytes());
                let d9 = check_codex_anthropic_headless_refusal_recovery(seed, &clock).await?;
                inner_digest = fnv(inner_digest, &d9.to_le_bytes());

                let d7 = check_pi_pinned_hand_adapter_and_breaker(seed, &clock).await?;
                inner_digest = fnv(inner_digest, &d7.to_le_bytes());

                Ok::<_, String>((inner_digest, c_stream, c_refused, x_stream, 2))
            }
            .await;
            async_result.replace(Some(outcome));
        });
        let ended = executor.run(vec![task], Some(clock.now_ns() + RUN_LIMIT_NS));
        while !host::spawned().is_empty() {}
        let (async_digest, c_stream, c_refused, x_stream, x_e2e) =
            async_result.into_inner().ok_or_else(|| {
                format!("cross_provider_parity async task did not finish: ended={ended:?}")
            })??;
        if ended != Ended::Finished {
            return Err(format!(
                "cross_provider_parity executor ended with {ended:?}"
            ));
        }

        stats.claude_openai_stream += c_stream;
        stats.claude_openai_e2e += 2;
        stats.claude_openai_refused += c_refused;
        stats.codex_anthropic_stream += x_stream;
        stats.codex_anthropic_e2e += x_e2e;
        digest = fnv(digest, &async_digest.to_le_bytes());

        Ok((digest, stats))
    })
}

pub fn judge(
    seed: u64,
    mutation: CrossProviderParityMutation,
    twice: bool,
    verbose: bool,
    totals: &mut CrossProviderParityStats,
) -> Option<String> {
    match run_checks(seed, mutation) {
        Ok((digest, stats)) => {
            totals.add(&stats);
            if verbose {
                println!("seed {seed} digest {digest:016x} cross_provider_parity stats={stats:?}");
            }
            if !twice {
                return None;
            }
            match run_checks(seed, mutation) {
                Ok((second_digest, _)) if second_digest == digest => None,
                Ok((second_digest, _)) => Some(format!(
                    "cross_provider_parity :: nondeterminism: digest {digest:016x} then {second_digest:016x}"
                )),
                Err(error) => Some(format!("cross_provider_parity :: {error}")),
            }
        }
        Err(error) => Some(format!("cross_provider_parity :: {error}")),
    }
}

pub fn replay(seed: u64, mutation: CrossProviderParityMutation) -> String {
    if mutation == CrossProviderParityMutation::None {
        format!("--seed {seed} --scenario cross_provider_parity")
    } else {
        format!(
            "--seed {seed} --scenario cross_provider_parity --mutation {}",
            mutation.name()
        )
    }
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: CrossProviderParityMutation,
    totals: &CrossProviderParityStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=cross_provider_parity mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        CrossProviderParityMutation::None if failed == 0 => ExitCode::SUCCESS,
        CrossProviderParityMutation::None => ExitCode::FAILURE,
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

async fn check_pi_pinned_hand_adapter_and_breaker(
    seed: u64,
    clock: &Arc<Clock>,
) -> Result<u64, String> {
    use nanocode::pi::{OpenAiEndpoint, PiBuilder, PiHarness};
    use nanocode_http::{
        StatusCode,
        header::{CONTENT_TYPE, HeaderMap, HeaderValue},
        layer::{BoxFuture as HttpBoxFuture, Error as HttpError, Request, Response, Sender},
    };
    use nanocode_tool_host::{
        Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, contract::ToolError,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubUpperTool {
        name: &'static str,
        seen: Arc<nanocode_sync::Atom<Vec<String>>>,
    }

    impl Tool for StubUpperTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(
                self.name,
                format!("stub {}", self.name),
                json!({ "type": "object", "properties": {}, "additionalProperties": true }),
            )
        }

        fn execute<'life0, 'life1, 'async_trait>(
            &'life0 self,
            input: ToolInput,
            _context: ToolContext<'life1>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<ToolOutput, ToolError>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            let raw = match input {
                ToolInput::Function(raw) => raw.get().to_owned(),
                _ => String::new(),
            };
            let entry = format!("{}:{raw}", self.name);
            let mut next = (*self.seen.get()).clone();
            next.push(entry.clone());
            self.seen.set(next);
            Box::pin(async move { Ok(ToolOutput::text(format!("ok:{entry}"))) })
        }
    }

    struct ScriptedPiSender {
        turn: AtomicUsize,
        seen_tools: Arc<nanocode_sync::Atom<Vec<Vec<String>>>>,
        loop_mode: bool,
    }

    impl Sender for ScriptedPiSender {
        fn send(&self, request: Request) -> HttpBoxFuture<'_, Result<Response, HttpError>> {
            let step = self.turn.fetch_add(1, Ordering::Relaxed);
            let bytes = request.body.as_bytes().map_or(&[][..], |v| v.as_ref());
            let tool_names: Vec<String> = serde_json::from_slice::<Value>(bytes)
                .ok()
                .and_then(|v| v.get("tools").and_then(Value::as_array).cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect();
            let mut next = (*self.seen_tools.get()).clone();
            next.push(tool_names);
            self.seen_tools.set(next);
            let loop_mode = self.loop_mode;
            Box::pin(async move {
                let sse = if loop_mode {
                    format!(
                        "data: {}\n\ndata: {}\n\n",
                        json!({
                            "type": "response.output_item.done",
                            "item": {
                                "type": "function_call",
                                "id": format!("fc_{step}"),
                                "call_id": format!("call_{step}"),
                                "name": "nonexistent_tool",
                                "arguments": "{}"
                            }
                        }),
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": format!("resp_{step}"),
                                "model": "gpt-6.2-sol",
                                "status": "completed",
                                "usage": { "input_tokens": 20, "output_tokens": 14 }
                            }
                        })
                    )
                } else if step == 0 {
                    format!(
                        "data: {}\n\ndata: {}\n\n",
                        json!({
                            "type": "response.output_item.done",
                            "item": {
                                "type": "function_call",
                                "id": "fc_0",
                                "call_id": "call_0",
                                "name": "bash",
                                "arguments": r#"{"command":"echo hi","timeout":5}"#
                            }
                        }),
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_0",
                                "model": "gpt-6.2-sol",
                                "status": "completed",
                                "usage": { "input_tokens": 30, "output_tokens": 18 }
                            }
                        })
                    )
                } else {
                    format!(
                        "data: {}\n\ndata: {}\n\n",
                        json!({
                            "type": "response.output_item.done",
                            "item": {
                                "type": "message",
                                "role": "assistant",
                                "content": [{ "type": "output_text", "text": "done-via-adapter" }]
                            }
                        }),
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": "resp_1",
                                "model": "gpt-6.2-sol",
                                "status": "completed",
                                "usage": { "input_tokens": 40, "output_tokens": 10 }
                            }
                        })
                    )
                };
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
                let body = nanocode_sync::stream::iter(vec![Ok(sse.into_bytes())]);
                Ok(Response::new(StatusCode::OK, headers, Box::pin(body)))
            })
        }
    }

    let seen_calls = Arc::new(nanocode_sync::Atom::new(Vec::<String>::new()));
    let seen_tools = Arc::new(nanocode_sync::Atom::new(Vec::<Vec<String>>::new()));
    let tools = nanocode::Tools::builder()
        .without_defaults()
        .tool(StubUpperTool {
            name: "hands",
            seen: Arc::clone(&seen_calls),
        })
        .tool(StubUpperTool {
            name: "Bash",
            seen: Arc::clone(&seen_calls),
        })
        .tool(StubUpperTool {
            name: "Read",
            seen: Arc::clone(&seen_calls),
        })
        .tool(StubUpperTool {
            name: "Write",
            seen: Arc::clone(&seen_calls),
        })
        .tool(StubUpperTool {
            name: "Edit",
            seen: Arc::clone(&seen_calls),
        })
        .build()
        .map_err(|e| format!("build tools: {e}"))?;

    let sender = Arc::new(ScriptedPiSender {
        turn: AtomicUsize::new(0),
        seen_tools: Arc::clone(&seen_tools),
        loop_mode: false,
    });
    let harness = PiHarness::new()
        .openai(OpenAiEndpoint {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some("test-key".to_owned()),
            subscription: false,
            model_prefix: None,
        })
        .sender(sender)
        .tools(tools);
    let kv1 = SimSql::open(seed ^ 0x1111, clock);
    let store1 = nanocode::session_store(kv1.store()).map_err(|e| format!("store1: {e}"))?;
    let nc = nanocode::Nanocode::builder()
        .runner_management(false)
        .durability(store1)
        .pi(harness)
        .for_backend::<nanocode::pi::Pi>()
        .model("gpt-6.2-sol".to_owned())
        .workspace("/workspace")
        .build()
        .map_err(|e| format!("build nc: {e}"))?;
    let (agent, events) = nc
        .spawn()
        .thinking(Thinking::Max)
        .build()
        .await
        .map_err(|e| format!("open pi adapter session: {e}"))?;
    drop(events);
    let turn = agent
        .prompt("run echo hi")
        .await
        .map_err(|e| format!("prompt pi adapter turn: {e}"))?
        .result()
        .await
        .map_err(|e| format!("run pi adapter turn: {e}"))?;
    if turn.final_message != "done-via-adapter" {
        return Err(format!(
            "unexpected pi adapter final message: {}",
            turn.final_message
        ));
    }
    let advertised = seen_tools.get();
    let first_tools = advertised
        .first()
        .ok_or_else(|| "pi adapter sent no tool specs".to_owned())?;
    if first_tools
        .iter()
        .any(|name| name == "hands" || name == "Bash")
    {
        return Err(format!("pi adapter leaked hands/Bash: {first_tools:?}"));
    }
    for expected in ["read", "bash", "edit", "write"] {
        if !first_tools.iter().any(|name| name == expected) {
            return Err(format!("pi adapter missing {expected}: {first_tools:?}"));
        }
    }
    let calls = seen_calls.get();
    if !calls
        .iter()
        .any(|c| c.starts_with("Bash:") && c.contains("echo hi") && c.contains("5000"))
    {
        return Err(format!(
            "pi bash call did not translate to Bash(timeout=5000): {calls:?}"
        ));
    }

    let empty_tools = nanocode::Tools::builder()
        .without_defaults()
        .build()
        .map_err(|e| format!("empty tools: {e}"))?;
    let breaker_seen = Arc::new(nanocode_sync::Atom::new(Vec::<Vec<String>>::new()));
    let breaker_sender = Arc::new(ScriptedPiSender {
        turn: AtomicUsize::new(0),
        seen_tools: Arc::clone(&breaker_seen),
        loop_mode: true,
    });
    let breaker_harness = PiHarness::new()
        .openai(OpenAiEndpoint {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some("test-key".to_owned()),
            subscription: false,
            model_prefix: None,
        })
        .sender(Arc::clone(&breaker_sender) as Arc<dyn Sender>)
        .tools(empty_tools);
    let kv2 = SimSql::open(seed ^ 0x2222, clock);
    let store2 = nanocode::session_store(kv2.store()).map_err(|e| format!("store2: {e}"))?;
    let nc2 = nanocode::Nanocode::builder()
        .runner_management(false)
        .durability(store2)
        .pi(breaker_harness)
        .for_backend::<nanocode::pi::Pi>()
        .model("gpt-6.2-sol".to_owned())
        .workspace("/workspace")
        .build()
        .map_err(|e| format!("build nc2: {e}"))?;
    let (agent2, events2) = nc2
        .spawn()
        .thinking(Thinking::Max)
        .build()
        .await
        .map_err(|e| format!("open pi breaker session: {e}"))?;
    drop(events2);
    let breaker_res = agent2
        .prompt("trigger breaker")
        .await
        .map_err(|e| format!("prompt pi breaker turn: {e}"))?
        .result()
        .await;
    if breaker_res.is_ok() {
        return Err("pi circuit breaker must abort consecutive identical tool errors".to_owned());
    }
    let rounds = breaker_sender.turn.load(Ordering::Relaxed);
    if rounds != 8 {
        return Err(format!(
            "pi circuit breaker must stop at 8 rounds, ran {rounds}"
        ));
    }
    if breaker_seen
        .get()
        .first()
        .is_some_and(|list| !list.is_empty())
    {
        return Err("pi with empty ToolRuntime must not advertise fake builtin tools".to_owned());
    }

    Ok(fnv(
        seed ^ 0x5069_6164,
        b"pi_pinned_hand_adapter_and_breaker_ok",
    ))
}
