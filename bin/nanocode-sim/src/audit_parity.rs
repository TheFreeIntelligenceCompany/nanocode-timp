use std::{ops::Range, path::Path, process::ExitCode, sync::Arc};

use nanocode::antigravity::{
    Auth as AgyAuth, Client as AgyClient, Endpoint as AgyEndpoint, Profile as AgyProfile,
    Route as AgyRoute,
};
use nanocode::claude_tools::web::{
    ApprovedWebProvider, ClaudeWeb, WebFetchRequest, WebSearchRequest,
};
use nanocode::pi::{
    PiBuilder, PiContent, PiHarness, PiMessage, PiToolSpec, ProviderKind, anthropic,
    openai::{self, OpenAiEndpoint, OpenAiRequestOptions},
};
use nanocode_agent_core::{
    ClaudeModel, Thinking,
    events::{
        AgentEvent, AgentEventData, AgentEventKind, AssistantDelta, AssistantEvent,
        AssistantMessage, AssistantText, EventPayload, ModelCallCompleted, ModelCallFailed,
        ModelCallStarted, ModelEvent, RunEvent, RunStarted, RunStatus, TransportEvent,
    },
};
use nanocode_backend_claude_client::{
    ContentBlock, ContentDelta, MessageAccumulator, MessageChange, MessageResponse, StopReason,
    StreamEvent,
};
use nanocode_backend_pi::types::UNPARSED_TOOL_ARGUMENTS_KEY;
use nanocode_backend_pi_tools::bash as pi_bash;
use nanocode_code_mode::{code_mode::LocalCells, embedded::CodeModeHost};
use nanocode_http::{
    StatusCode,
    header::HeaderMap,
    layer::{BoxFuture, Error as HttpError, Request, Response, Sender},
};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, FileHost, ProcessFuture, ShellExecutor, WriteStdin,
};
use nanocode_sync::Atom;
use nanocode_tool_host::{
    FunctionHandler, FunctionTool, Tool, ToolContext, ToolInput, code_mode_spec,
    embedded::{EmbeddedToolRuntime, HostFuture},
};
use serde_json::{Map, Value, json};

use crate::{
    executor::{Clock, Executor, Task},
    host,
    rng::{FNV_OFFSET, Rng, fnv},
    sqlstore::SimSql,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuditParityMutation {
    #[default]
    None,
    SchemaOrderVariance,
    PiCrlfSse,
    PiDuplicateIsError,
    PiCacheBreakpoints,
    PiMalformedToolJson,
    PiBadStopReason,
    PiSubscriptionInstructions,
    PiBashFailedSpill,
    CodeModeWaitNulls,
    ArcQuietAndImageDetail,
    AgyGemini2ThinkingBudget,
    AgyPlanMultimodalAndSchema,
    AgySessionIdAffinity,
    AgySignatureOnlyChunk,
    ClaudeNonObjectToolJsonAndCtxTrunc,
    ClaudeFable55AndWebTrunc,
    RunTerminalRejectsNullUsage,
    RunTerminalDropsDurationMs,
    RunNoticeAsError,
    AssistantTextKeepsStale,
    AssistantTextIgnoresRunStart,
}

impl AuditParityMutation {
    pub const ALL: &'static [Self] = &[
        Self::SchemaOrderVariance,
        Self::PiCrlfSse,
        Self::PiDuplicateIsError,
        Self::PiCacheBreakpoints,
        Self::PiMalformedToolJson,
        Self::PiBadStopReason,
        Self::PiSubscriptionInstructions,
        Self::PiBashFailedSpill,
        Self::CodeModeWaitNulls,
        Self::ArcQuietAndImageDetail,
        Self::AgyGemini2ThinkingBudget,
        Self::AgyPlanMultimodalAndSchema,
        Self::AgySessionIdAffinity,
        Self::AgySignatureOnlyChunk,
        Self::ClaudeNonObjectToolJsonAndCtxTrunc,
        Self::ClaudeFable55AndWebTrunc,
        Self::RunTerminalRejectsNullUsage,
        Self::RunTerminalDropsDurationMs,
        Self::RunNoticeAsError,
        Self::AssistantTextKeepsStale,
        Self::AssistantTextIgnoresRunStart,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "schema_order_variance" => Some(Self::SchemaOrderVariance),
            "pi_crlf_sse" => Some(Self::PiCrlfSse),
            "pi_duplicate_is_error" => Some(Self::PiDuplicateIsError),
            "pi_cache_breakpoints" => Some(Self::PiCacheBreakpoints),
            "pi_malformed_tool_json" => Some(Self::PiMalformedToolJson),
            "pi_bad_stop_reason" => Some(Self::PiBadStopReason),
            "pi_subscription_instructions" => Some(Self::PiSubscriptionInstructions),
            "pi_bash_failed_spill" => Some(Self::PiBashFailedSpill),
            "code_mode_wait_nulls" => Some(Self::CodeModeWaitNulls),
            "arc_quiet_and_image_detail" => Some(Self::ArcQuietAndImageDetail),
            "agy_gemini2_thinking_budget" => Some(Self::AgyGemini2ThinkingBudget),
            "agy_plan_multimodal_and_schema" => Some(Self::AgyPlanMultimodalAndSchema),
            "agy_session_id_affinity" => Some(Self::AgySessionIdAffinity),
            "agy_signature_only_chunk" => Some(Self::AgySignatureOnlyChunk),
            "claude_non_object_tool_json_and_ctx_trunc" => {
                Some(Self::ClaudeNonObjectToolJsonAndCtxTrunc)
            }
            "claude_fable55_and_web_trunc" => Some(Self::ClaudeFable55AndWebTrunc),
            "run_terminal_rejects_null_usage" => Some(Self::RunTerminalRejectsNullUsage),
            "run_terminal_drops_duration_ms" => Some(Self::RunTerminalDropsDurationMs),
            "run_notice_as_error" => Some(Self::RunNoticeAsError),
            "assistant_text_keeps_stale" => Some(Self::AssistantTextKeepsStale),
            "assistant_text_ignores_run_start" => Some(Self::AssistantTextIgnoresRunStart),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SchemaOrderVariance => "schema_order_variance",
            Self::PiCrlfSse => "pi_crlf_sse",
            Self::PiDuplicateIsError => "pi_duplicate_is_error",
            Self::PiCacheBreakpoints => "pi_cache_breakpoints",
            Self::PiMalformedToolJson => "pi_malformed_tool_json",
            Self::PiBadStopReason => "pi_bad_stop_reason",
            Self::PiSubscriptionInstructions => "pi_subscription_instructions",
            Self::PiBashFailedSpill => "pi_bash_failed_spill",
            Self::CodeModeWaitNulls => "code_mode_wait_nulls",
            Self::ArcQuietAndImageDetail => "arc_quiet_and_image_detail",
            Self::AgyGemini2ThinkingBudget => "agy_gemini2_thinking_budget",
            Self::AgyPlanMultimodalAndSchema => "agy_plan_multimodal_and_schema",
            Self::AgySessionIdAffinity => "agy_session_id_affinity",
            Self::AgySignatureOnlyChunk => "agy_signature_only_chunk",
            Self::ClaudeNonObjectToolJsonAndCtxTrunc => "claude_non_object_tool_json_and_ctx_trunc",
            Self::ClaudeFable55AndWebTrunc => "claude_fable55_and_web_trunc",
            Self::RunTerminalRejectsNullUsage => "run_terminal_rejects_null_usage",
            Self::RunTerminalDropsDurationMs => "run_terminal_drops_duration_ms",
            Self::RunNoticeAsError => "run_notice_as_error",
            Self::AssistantTextKeepsStale => "assistant_text_keeps_stale",
            Self::AssistantTextIgnoresRunStart => "assistant_text_ignores_run_start",
        }
    }

    pub fn names() -> String {
        Self::ALL
            .iter()
            .map(|m| m.name())
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[derive(Clone, Debug, Default)]
pub struct AuditParityStats {
    pub schema_checks: u64,
    pub cache_checks: u64,
    pub wire_checks: u64,
    pub tool_checks: u64,
    pub runtime_checks: u64,
}

impl AuditParityStats {
    pub fn add(&mut self, other: &Self) {
        self.schema_checks += other.schema_checks;
        self.cache_checks += other.cache_checks;
        self.wire_checks += other.wire_checks;
        self.tool_checks += other.tool_checks;
        self.runtime_checks += other.runtime_checks;
    }
}

fn count_cache_controls(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            let own = usize::from(map.contains_key("cache_control"));
            own + map.values().map(count_cache_controls).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_cache_controls).sum(),
        _ => 0,
    }
}

struct ScriptedSender {
    responses: Atom<Vec<String>>,
    captured: Atom<Vec<String>>,
}

impl ScriptedSender {
    fn new(responses: Vec<String>) -> Self {
        Self {
            responses: Atom::new(responses),
            captured: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<String> {
        (*self.captured.get()).clone()
    }
}

impl Sender for ScriptedSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            let body = request
                .body
                .as_bytes()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            self.captured.update(|cap| cap.push(body.clone()));
            let next = self.responses.update(|q| {
                if q.is_empty() {
                    String::new()
                } else {
                    q.remove(0)
                }
            });
            let stream = nanocode_sync::stream::iter(vec![Ok(next.into_bytes())]);
            Ok(Response::new(
                StatusCode::OK,
                HeaderMap::new(),
                Box::pin(stream),
            ))
        })
    }
}

struct ReadOnlyFiles;

impl FileHost for ReadOnlyFiles {
    fn read<'a>(&'a self, _path: &'a Path) -> ProcessFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Err("read-only".to_owned()) })
    }

    fn write<'a>(
        &'a self,
        _path: &'a Path,
        _contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async { Err("read-only filesystem".to_owned()) })
    }

    fn remove<'a>(&'a self, _path: &'a Path) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async { Err("read-only".to_owned()) })
    }

    fn append<'a>(
        &'a self,
        _path: &'a Path,
        _contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async { Err("read-only".to_owned()) })
    }

    fn read_bytes<'a>(
        &'a self,
        _path: &'a Path,
    ) -> ProcessFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async { Err("read-only".to_owned()) })
    }

    fn write_bytes<'a>(
        &'a self,
        _path: &'a Path,
        _bytes: &'a [u8],
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async { Err("read-only".to_owned()) })
    }
}

struct BigOutputShell;

impl ShellExecutor for BigOutputShell {
    fn execute<'a>(
        &'a self,
        _request: ExecCommand,
        _workspace: &'a Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        let mut out = String::new();
        for i in 1..=2500 {
            out.push_str(&format!("line-{i:04}\n"));
        }
        Box::pin(async move {
            ExecCommandResult {
                error: None,
                chunk_id: None,
                wall_time_seconds: 0.01,
                exit_code: Some(0),
                session_id: None,
                original_token_count: None,
                output: out,
                time_left_seconds: None,
            }
        })
    }

    fn write_stdin(&self, _request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        Box::pin(async { ExecCommandResult::failed(std::time::Duration::ZERO, String::new()) })
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct ParallelImageHandler;

impl FunctionHandler for ParallelImageHandler {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Value, String>> {
        Box::pin(async {
            Ok(json!({
                "content": [
                    {
                        "type": "input_image",
                        "image_url": "data:image/png;base64,iVBORw0KGgo=",
                        "detail": "original"
                    }
                ]
            }))
        })
    }
}

struct BigWebProvider;

impl ApprovedWebProvider for BigWebProvider {
    async fn search(&self, _request: WebSearchRequest) -> Result<String, String> {
        Ok("x".repeat(40_000))
    }

    async fn fetch(&self, _request: WebFetchRequest) -> Result<String, String> {
        Ok("y".repeat(40_000))
    }
}

fn reversed_object(entries: &[(&str, Value)]) -> Value {
    let mut map = Map::new();
    for (k, v) in entries {
        map.insert((*k).to_owned(), v.clone());
    }
    Value::Object(map)
}

fn decode_run_event(kind: AgentEventKind, payload: Value) -> Result<RunEvent, String> {
    let event = AgentEvent {
        protocol_version: 1,
        request_id: Arc::from("t1"),
        seq: 1,
        kind,
        payload: EventPayload::encode(&payload).map_err(|error| error.to_string())?,
    };
    match event
        .data()
        .map_err(|error| format!("decode {kind:?}: {error}"))?
    {
        AgentEventData::Run(run) => Ok(run),
        other => Err(format!("expected RunEvent for {kind:?}, got {other:?}")),
    }
}

fn check_run_event_decoding(stats: &mut AuditParityStats, digest: &mut u64) -> Result<(), String> {
    let agy_ok = decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "gemini-4-neon", "reasoning_mode": "standard",
            "effort": "low", "transport": "gemini_sse", "orchestration": "antigravity",
            "duration_ms": 5, "duration_ns": 5_000_000,
            "usage": {
                "input_tokens": 120, "cached_input_tokens": 10, "cache_write_input_tokens": 0,
                "output_tokens": 30, "reasoning_output_tokens": 5, "total_tokens": 150,
                "estimated_cost": null, "cost_status": "other", "hedge_input_tokens": 0
            },
            "estimated_cost": null, "cost_usd": null, "cost_status": "other"
        }),
    )?;
    let RunEvent::Completed(agy_ok) = agy_ok else {
        return Err("antigravity RunCompleted decoded to wrong variant".to_owned());
    };
    if agy_ok.metrics.usage.input_tokens != 120 || agy_ok.metrics.usage.total_tokens != 150 {
        return Err(format!(
            "antigravity usage lost: {:?}",
            agy_ok.metrics.usage
        ));
    }
    let agy_fail = decode_run_event(
        AgentEventKind::RunFailed,
        json!({
            "status": "cancelled", "model": "gemini-4-neon", "reasoning_mode": "standard",
            "effort": "low", "transport": "gemini_sse", "orchestration": "antigravity",
            "duration_ms": 1, "duration_ns": 1_000_000, "usage": null,
            "estimated_cost": null, "cost_usd": null, "cost_status": "other"
        }),
    )?;
    let RunEvent::Failed(agy_fail) = agy_fail else {
        return Err("antigravity RunFailed decoded to wrong variant".to_owned());
    };
    if agy_fail.status != RunStatus::Cancelled || agy_fail.metrics.usage.total_tokens != 0 {
        return Err(format!("unexpected antigravity failure: {agy_fail:?}"));
    }
    check_claude_run_events()?;
    check_run_error_and_notice()?;
    check_pi_and_codex_run_events()?;
    stats.wire_checks += 13;
    *digest = fnv(*digest, b"run_event_decoding");
    Ok(())
}

fn check_claude_run_events() -> Result<(), String> {
    let claude_live = decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "claude-sonnet-5-5", "reasoning_mode": "adaptive",
            "effort": "medium", "transport": "messages_sse", "orchestration": "claude",
            "duration_ms": 7, "duration_ns": 7_000_000,
            "estimated_cost": {
                "usd": "0.01", "input_usd": "0.004", "cached_input_usd": "0",
                "cache_write_input_usd": "0", "output_usd": "0.006"
            },
            "cost_usd": 0.01, "cost_status": "estimated_from_usage"
        }),
    )?;
    let RunEvent::Completed(claude_live) = claude_live else {
        return Err("claude live RunCompleted decoded to wrong variant".to_owned());
    };
    if claude_live.metrics.usage.total_tokens != 0
        || claude_live.cost_usd != Some(0.01)
        || claude_live
            .estimated_cost
            .as_ref()
            .map(|cost| cost.amount().nano_usd())
            != Some(10_000_000)
    {
        return Err(format!("unexpected claude live terminal: {claude_live:?}"));
    }
    let claude_fail = decode_run_event(
        AgentEventKind::RunFailed,
        json!({
            "status": "failed", "model": "claude-sonnet-5-5", "effort": "medium",
            "transport": "messages_sse", "orchestration": "claude",
            "model_calls": 1, "tool_calls": 0, "duration_ms": 2, "duration_ns": 2_000_000,
            "usage": null, "warmup_usage": null, "estimated_cost": null, "cost_usd": null,
            "cost_status": "other"
        }),
    )?;
    let RunEvent::Failed(claude_fail) = claude_fail else {
        return Err("claude RunFailed decoded to wrong variant".to_owned());
    };
    if claude_fail.metrics.model_calls != 1
        || !claude_fail.reasoning_mode.is_empty()
        || claude_fail.metrics.warmup_usage.total_tokens != 0
    {
        return Err(format!("unexpected claude failure: {claude_fail:?}"));
    }
    if decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "gemini-4-neon", "transport": "gemini_sse",
            "orchestration": "antigravity", "duration_ns": 1_000_000,
            "usage": {"total_tokens": 75}
        }),
    )
    .is_ok()
    {
        return Err("partial EventUsage object unexpectedly decoded".to_owned());
    }
    Ok(())
}

fn check_run_error_and_notice() -> Result<(), String> {
    let fatal = decode_run_event(AgentEventKind::RunError, json!({"message": "turn failed"}))?;
    let RunEvent::Error(fatal) = fatal else {
        return Err("fatal RunError decoded to wrong variant".to_owned());
    };
    if fatal.message != "turn failed" {
        return Err(format!("fatal RunError lost message: {fatal:?}"));
    }
    let msg_notice = decode_run_event(
        AgentEventKind::RunError,
        json!({"observational": true, "message": "hook warning"}),
    )?;
    let RunEvent::Notice(msg_notice) = msg_notice else {
        return Err("message-key observational RunError decoded to wrong variant".to_owned());
    };
    if msg_notice.message != "hook warning" || msg_notice.source.is_some() {
        return Err(format!("unexpected message-key RunNotice: {msg_notice:?}"));
    }
    let notice = decode_run_event(
        AgentEventKind::RunError,
        json!({"error": "using project demo", "source": "antigravity", "observational": true}),
    )?;
    let RunEvent::Notice(notice) = notice else {
        return Err("observational RunError decoded to wrong variant".to_owned());
    };
    if notice.message != "using project demo" || notice.source.as_deref() != Some("antigravity") {
        return Err(format!("observational RunNotice lost fields: {notice:?}"));
    }
    if decode_run_event(AgentEventKind::RunError, json!({"error": "missing flag"})).is_ok() {
        return Err("non-observational error key unexpectedly decoded as RunError".to_owned());
    }
    Ok(())
}

fn check_pi_and_codex_run_events() -> Result<(), String> {
    let pi_start = decode_run_event(
        AgentEventKind::RunStarted,
        json!({
            "model": "gpt-6.2-astra", "reasoning_mode": "standard", "effort": "low",
            "transport": "openai_responses", "orchestration": "pi"
        }),
    )?;
    let pi_done = decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "gpt-6.2-astra", "transport": "openai_responses",
            "orchestration": "pi", "duration_ns": 9_000_000
        }),
    )?;
    let RunEvent::Completed(pi_done) = pi_done else {
        return Err("pi RunCompleted decoded to wrong variant".to_owned());
    };
    if !matches!(pi_start, RunEvent::Started(_)) || pi_done.duration_ms != 9 {
        return Err(format!("unexpected pi events: {pi_start:?} {pi_done:?}"));
    }
    if decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "gpt-6.2-astra", "transport": "openai_responses",
            "orchestration": "pi", "duration_ms": null, "duration_ns": 9_000_000
        }),
    )
    .is_ok()
    {
        return Err("explicit null duration_ms unexpectedly decoded".to_owned());
    }
    let codex_done = decode_run_event(
        AgentEventKind::RunCompleted,
        json!({
            "status": "completed", "model": "gpt-6.2-astra", "reasoning_mode": "standard",
            "effort": "high", "transport": "websocket", "orchestration": "codex",
            "duration_ms": 42, "duration_ns": 12_000_000, "model_calls": 2, "steers": 0,
            "compactions": 0, "tool_calls": 1, "connection_attempts": 1,
            "websocket_reconnects": 0, "response_attempts": 2, "response_retries": 0,
            "connection_duration_ns": 1, "retry_backoff_duration_ns": 0,
            "model_duration_ns": 10, "compaction_duration_ns": 0, "warmup_duration_ns": 0,
            "tool_work_duration_ns": 1, "tool_wall_duration_ns": 1,
            "usage": {
                "input_tokens": 50, "cached_input_tokens": 10, "cache_write_input_tokens": 0,
                "output_tokens": 20, "reasoning_output_tokens": 5, "total_tokens": 70
            },
            "warmup_usage": {
                "input_tokens": 5, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
                "output_tokens": 0, "reasoning_output_tokens": 0, "total_tokens": 5
            },
            "estimated_cost": null, "cost_usd": null, "cost_status": "other"
        }),
    )?;
    let RunEvent::Completed(codex_done) = codex_done else {
        return Err("codex RunCompleted decoded to wrong variant".to_owned());
    };
    if codex_done.duration_ms != 42
        || codex_done.metrics.model_calls != 2
        || codex_done.metrics.usage.total_tokens != 70
        || codex_done.metrics.warmup_usage.input_tokens != 5
    {
        return Err(format!("unexpected codex terminal: {codex_done:?}"));
    }
    Ok(())
}

fn delta_event(call_index: u32, item_id: &str, text: &str) -> AgentEventData {
    AgentEventData::Assistant(AssistantEvent::Delta(AssistantDelta {
        model_call_index: call_index,
        item_id: Some(item_id.to_owned()),
        phase: None,
        text: text.to_owned(),
    }))
}

fn call_started_event(call_index: u32) -> AgentEventData {
    AgentEventData::Model(ModelEvent::CallStarted(ModelCallStarted {
        call_index,
        model: "gemini-4-neon".to_owned(),
        reasoning_mode: "standard".to_owned(),
        effort: "low".to_owned(),
        previous_response_id: None,
        prompt_cache_key: None,
        cache_ttl: None,
    }))
}

fn call_completed_event(call_index: u32) -> AgentEventData {
    AgentEventData::Model(ModelEvent::CallCompleted(ModelCallCompleted {
        call_index,
        model: "gemini-4-neon".to_owned(),
        attempt: 1,
        connection_generation: 0,
        status: "max_tokens".to_owned(),
        duration_ns: 1,
        time_to_first_event_ns: 1,
        time_to_first_output_ns: None,
        tool_calls: 0,
        usage: None,
    }))
}

fn call_failed_event(call_index: u32) -> AgentEventData {
    AgentEventData::Model(ModelEvent::CallFailed(ModelCallFailed {
        call_index,
        model: "gemini-4-neon".to_owned(),
        duration_ns: 1,
        error: "stream failed".to_owned(),
    }))
}

fn message_event(call_index: u32, item_id: &str, text: &str) -> AgentEventData {
    AgentEventData::Assistant(AssistantEvent::Message(AssistantMessage {
        model_call_index: call_index,
        item_id: Some(item_id.to_owned()),
        phase: None,
        text: text.to_owned(),
    }))
}

fn run_started_event() -> AgentEventData {
    AgentEventData::Run(RunEvent::Started(RunStarted {
        mode: "turn".to_owned(),
        model: "gemini-4-neon".to_owned(),
        reasoning_mode: "standard".to_owned(),
        effort: "low".to_owned(),
        transport: "gemini_sse".to_owned(),
        orchestration: "antigravity".to_owned(),
        websocket_url: String::new(),
        workspace: None,
        instruction_bytes: 0,
    }))
}

fn check_assistant_text_reset(
    stats: &mut AuditParityStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut text = AssistantText::default();
    let d1 = delta_event(1, "msg_1", "Hel");
    let d2 = delta_event(2, "call-2", "Keep");
    let retry_1 = AgentEventData::Transport(TransportEvent::new(
        AgentEventKind::ModelAttemptRetrying,
        EventPayload::encode(&json!({"model_call_index": 1})).map_err(|e| e.to_string())?,
    ));
    let _ = text.observe(&d1);
    let _ = text.observe(&d2);
    let _ = text.observe(&retry_1);
    let _ = text.observe(&call_started_event(1));
    let fresh = delta_event(1, "msg_2", "Hello");
    let update = text
        .observe(&fresh)
        .ok_or("missing update after CallStarted(1)")?;
    if update.key != "msg_2" || update.text != "Hello" || update.delta != Some("Hello") {
        return Err(format!("stale retry alias leaked: {update:?}"));
    }
    let stale_same = delta_event(1, "call-1", "Stale");
    let _ = text.observe(&stale_same);
    let _ = text.observe(&call_started_event(1));
    let fresh_same = delta_event(1, "call-1", "Fresh");
    let update = text
        .observe(&fresh_same)
        .ok_or("missing update after mid-stream CallStarted(1)")?;
    if update.text != "Fresh" || update.delta != Some("Fresh") {
        return Err(format!("stale buffered text leaked: {update:?}"));
    }
    let bad = delta_event(3, "call-3", "Bad");
    let _ = text.observe(&bad);
    let _ = text.observe(&call_failed_event(3));
    if text.text("call-3").is_some() {
        return Err("CallFailed(3) left buffered text in AssistantText".to_owned());
    }
    let good = delta_event(3, "call-3", "Good");
    let update = text
        .observe(&good)
        .ok_or("missing update after CallFailed(3)")?;
    if update.text != "Good" {
        return Err(format!("post-fail reuse leaked text: {update:?}"));
    }
    let d2_more = delta_event(2, "call-2", "!");
    let sibling = text
        .observe(&d2_more)
        .ok_or("sibling call 2 lost after CallStarted(1)")?;
    if sibling.text != "Keep!" || sibling.delta != Some("!") {
        return Err(format!("sibling call 2 corrupted: {sibling:?}"));
    }
    check_assistant_text_completion_paths(&mut text)?;
    stats.runtime_checks += 7;
    *digest = fnv(*digest, b"assistant_text_reset");
    Ok(())
}

fn check_assistant_text_completion_paths(text: &mut AssistantText) -> Result<(), String> {
    let d4 = delta_event(4, "call-4", "Hi");
    let _ = text.observe(&d4);
    let _ = text.observe(&call_completed_event(4));
    if text.text("call-4") != Some("Hi") {
        return Err(format!(
            "CallCompleted(4) dropped readable text before trailing message: {:?}",
            text.text("call-4")
        ));
    }
    let m4 = message_event(4, "call-4", "Hi");
    let done = text
        .observe(&m4)
        .ok_or("missing AssistantMessage update for call 4")?;
    if !done.complete {
        return Err(format!(
            "trailing message did not complete call 4: {done:?}"
        ));
    }
    if text.text("call-4").is_some() {
        return Err("trailing message left buffered text for call 4".to_owned());
    }
    let d5 = delta_event(5, "call-5", "cut");
    let _ = text.observe(&d5);
    let _ = text.observe(&call_completed_event(5));
    let _ = text.observe(&call_started_event(5));
    let fresh_5 = delta_event(5, "call-5", "fresh");
    let update = text
        .observe(&fresh_5)
        .ok_or("missing update after CallCompleted(5) -> CallStarted(5)")?;
    if update.text != "fresh" || update.delta != Some("fresh") {
        return Err(format!(
            "completed-without-message buffer leaked on reuse: {update:?}"
        ));
    }
    let cut_turn = delta_event(1, "call-1", "cut-turn-1");
    let cut_retry = delta_event(6, "msg_old", "cut-6");
    let retry_6 = AgentEventData::Transport(TransportEvent::new(
        AgentEventKind::ModelAttemptRetrying,
        EventPayload::encode(&json!({"model_call_index": 6})).map_err(|e| e.to_string())?,
    ));
    let _ = text.observe(&cut_turn);
    let _ = text.observe(&cut_retry);
    let _ = text.observe(&retry_6);
    let _ = text.observe(&run_started_event());
    if text.text("call-1").is_some() {
        return Err("RunStarted left buffered text from previous turn".to_owned());
    }
    let turn_two = delta_event(1, "call-1", "turn-2");
    let update = text
        .observe(&turn_two)
        .ok_or("missing update after RunStarted")?;
    if update.text != "turn-2" || update.delta != Some("turn-2") {
        return Err(format!("stored-log turn replay leaked text: {update:?}"));
    }
    let fresh_6 = delta_event(6, "msg_new", "fresh-6");
    let retried = text
        .observe(&fresh_6)
        .ok_or("missing call-6 update after RunStarted")?;
    if retried.key != "msg_new" || retried.delta != Some("fresh-6") {
        return Err(format!(
            "RunStarted left stale call retry state: {retried:?}"
        ));
    }
    Ok(())
}

fn run_checks(seed: u64, mutation: AuditParityMutation) -> Result<(u64, AuditParityStats), String> {
    let clock = Clock::new();
    let types_mutation = match mutation {
        AuditParityMutation::RunTerminalRejectsNullUsage => {
            nanocode_types_core::sim::Mutation::RunTerminalRejectsNullUsage
        }
        AuditParityMutation::RunTerminalDropsDurationMs => {
            nanocode_types_core::sim::Mutation::RunTerminalDropsDurationMs
        }
        AuditParityMutation::RunNoticeAsError => {
            nanocode_types_core::sim::Mutation::RunNoticeAsError
        }
        AuditParityMutation::AssistantTextKeepsStale => {
            nanocode_types_core::sim::Mutation::AssistantTextKeepsStale
        }
        AuditParityMutation::AssistantTextIgnoresRunStart => {
            nanocode_types_core::sim::Mutation::AssistantTextIgnoresRunStart
        }
        _ => nanocode_types_core::sim::Mutation::None,
    };
    nanocode_types_core::sim::mutate(types_mutation);
    let result = host::entered(seed, &clock, || {
        let (mut digest, mut stats) = run_checks_inner(seed, &clock, mutation)?;
        check_run_event_decoding(&mut stats, &mut digest)?;
        check_assistant_text_reset(&mut stats, &mut digest)?;
        Ok((digest, stats))
    });
    nanocode_types_core::sim::mutate(nanocode_types_core::sim::Mutation::None);
    result
}

fn run_checks_inner(
    seed: u64,
    clock: &Arc<Clock>,
    mutation: AuditParityMutation,
) -> Result<(u64, AuditParityStats), String> {
    let mut stats = AuditParityStats::default();
    let mut digest = fnv(FNV_OFFSET, &seed.to_le_bytes());

    let schema_a = reversed_object(&[
        ("type", json!("object")),
        ("required", json!(["alpha", "zeta"])),
        (
            "properties",
            reversed_object(&[
                (
                    "zeta",
                    reversed_object(&[("type", json!("string")), ("description", json!("z"))]),
                ),
                (
                    "alpha",
                    reversed_object(&[("description", json!("a")), ("type", json!("integer"))]),
                ),
            ]),
        ),
        (
            "$defs",
            reversed_object(&[
                ("B", reversed_object(&[("type", json!("boolean"))])),
                ("A", reversed_object(&[("type", json!("number"))])),
            ]),
        ),
    ]);
    let schema_b = reversed_object(&[
        (
            "$defs",
            reversed_object(&[
                ("A", reversed_object(&[("type", json!("number"))])),
                ("B", reversed_object(&[("type", json!("boolean"))])),
            ]),
        ),
        (
            "properties",
            reversed_object(&[
                (
                    "alpha",
                    reversed_object(&[("type", json!("integer")), ("description", json!("a"))]),
                ),
                (
                    "zeta",
                    reversed_object(&[("description", json!("z")), ("type", json!("string"))]),
                ),
            ]),
        ),
        ("required", json!(["alpha", "zeta"])),
        ("type", json!("object")),
    ]);

    let spec_a = vec![PiToolSpec {
        name: "demo".to_owned(),
        description: "Demo".to_owned(),
        parameters: schema_a,
    }];
    let spec_b = vec![PiToolSpec {
        name: "demo".to_owned(),
        description: "Demo".to_owned(),
        parameters: schema_b,
    }];

    let ep = OpenAiEndpoint {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: Some("k".to_owned()),
        subscription: false,
        model_prefix: None,
    };
    let mut oai_a = serde_json::to_string(&openai::build_request_body(
        &ep,
        OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: "s1",
            thinking: Thinking::High,
            max_output_tokens: Some(4096),
        },
        "sys",
        &[PiMessage::user_text("hi")],
        &spec_a,
    ))
    .map_err(|e| e.to_string())?;
    let oai_b = serde_json::to_string(&openai::build_request_body(
        &ep,
        OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: "s1",
            thinking: Thinking::High,
            max_output_tokens: Some(4096),
        },
        "sys",
        &[PiMessage::user_text("hi")],
        &spec_b,
    ))
    .map_err(|e| e.to_string())?;
    if mutation == AuditParityMutation::SchemaOrderVariance {
        oai_a = oai_a.replace("\"alpha\"", "\"alpha_drift\"");
    }
    if oai_a != oai_b {
        return Err(
            "Pi OpenAI tool schema JSON is not byte-deterministic across key orders".to_owned(),
        );
    }

    let ant_a = serde_json::to_string(&anthropic::build_request(
        "claude-opus-5-5",
        "sys",
        &[PiMessage::user_text("hi")],
        &spec_a,
        Thinking::High,
        4096,
        false,
    ))
    .map_err(|e| e.to_string())?;
    let ant_b = serde_json::to_string(&anthropic::build_request(
        "claude-opus-5-5",
        "sys",
        &[PiMessage::user_text("hi")],
        &spec_b,
        Thinking::High,
        4096,
        false,
    ))
    .map_err(|e| e.to_string())?;
    if ant_a != ant_b {
        return Err(
            "Pi Anthropic tool schema JSON is not byte-deterministic across key orders".to_owned(),
        );
    }
    stats.schema_checks += 2;
    digest = fnv(digest, oai_a.as_bytes());

    let err_msgs = vec![
        PiMessage::user_text("run"),
        PiMessage::Assistant {
            content: vec![PiContent::ToolCall {
                id: "tc_err".to_owned(),
                name: "read".to_owned(),
                arguments: json!({"path": "missing"}),
            }],
            model: Some("claude-opus-5-5".to_owned()),
            provider: Some(ProviderKind::Anthropic),
        },
        PiMessage::ToolResult {
            tool_call_id: "tc_err".to_owned(),
            tool_name: "read".to_owned(),
            content: vec![PiContent::Text {
                text: "not found".to_owned(),
            }],
            is_error: true,
        },
    ];
    let sub_req = anthropic::build_request(
        "claude-opus-5-5",
        "sys prompt",
        &err_msgs,
        &spec_a,
        Thinking::High,
        8192,
        true,
    );
    let mut raw_ant = serde_json::to_string(&sub_req).map_err(|e| e.to_string())?;
    if mutation == AuditParityMutation::PiDuplicateIsError {
        raw_ant = raw_ant.replace("\"is_error\":true", "\"is_error\":true,\"is_error\":true");
    }
    let is_err_count = raw_ant.matches("\"is_error\":true").count();
    if is_err_count != 1 {
        return Err(format!(
            "Pi Anthropic error ToolResult serialized is_error {is_err_count} times, expected 1"
        ));
    }
    stats.wire_checks += 1;

    let mut sub_val: Value = serde_json::from_str(&raw_ant).map_err(|e| e.to_string())?;
    if mutation == AuditParityMutation::PiCacheBreakpoints
        && let Some(arr) = sub_val.get_mut("messages").and_then(Value::as_array_mut)
        && let Some(first_msg) = arr.first_mut()
        && let Some(blocks) = first_msg.get_mut("content").and_then(Value::as_array_mut)
        && let Some(Value::Object(first_block)) = blocks.first_mut()
    {
        first_block.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
    }
    let bp_count = count_cache_controls(&sub_val);
    if bp_count > 4 {
        return Err(format!(
            "Pi Anthropic subscription request has {bp_count} cache_control breakpoints (expected <= 4)"
        ));
    }
    stats.cache_checks += 1;
    digest = fnv(digest, raw_ant.as_bytes());

    let sub_ep = OpenAiEndpoint {
        base_url: "https://chatgpt.com/backend-api/codex".to_owned(),
        api_key: Some("tok".to_owned()),
        subscription: true,
        model_prefix: None,
    };
    let multi_seg_msgs = vec![
        PiMessage::user_text("hi"),
        PiMessage::Assistant {
            content: vec![
                PiContent::Text {
                    text: "before".to_owned(),
                },
                PiContent::ToolCall {
                    id: "c1|fc1".to_owned(),
                    name: "read".to_owned(),
                    arguments: json!({"path": "a"}),
                },
                PiContent::Text {
                    text: "after".to_owned(),
                },
            ],
            model: Some("gpt-6.2-astra".to_owned()),
            provider: Some(ProviderKind::OpenAi),
        },
    ];
    let mut sub_oai = openai::build_request_body(
        &sub_ep,
        OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: "s-sub",
            thinking: Thinking::High,
            max_output_tokens: Some(4096),
        },
        "sys instructions",
        &multi_seg_msgs,
        &spec_a,
    );
    if mutation == AuditParityMutation::PiSubscriptionInstructions
        && let Some(obj) = sub_oai.as_object_mut()
    {
        obj.insert(
            "instructions".to_owned(),
            Value::String("sys instructions".to_owned()),
        );
    }
    if sub_oai.get("instructions").is_some() {
        return Err(
            "Pi OpenAI subscription request must keep system prompt in leading developer item, not top-level instructions"
                .to_owned(),
        );
    }
    if sub_oai.pointer("/input/0/role").and_then(Value::as_str) != Some("developer")
        || sub_oai.pointer("/input/0/content").and_then(Value::as_str) != Some("sys instructions")
    {
        return Err(
            "Pi OpenAI subscription request missing leading developer system prompt".to_owned(),
        );
    }
    let input_items = sub_oai
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| "Pi OpenAI input missing".to_owned())?;
    let msg_ids: Vec<&str> = input_items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    if msg_ids.len() != 2 || msg_ids[0] == msg_ids[1] {
        return Err(format!(
            "Pi OpenAI multi-segment assistant messages must have distinct IDs, got {msg_ids:?}"
        ));
    }
    stats.wire_checks += 2;

    let mut wait_null_input =
        r#"{"cell_id":"7","yield_time_ms":null,"max_tokens":null,"terminate":null}"#.to_owned();
    if mutation == AuditParityMutation::CodeModeWaitNulls {
        wait_null_input = r#"{"cell_id":"7","yield_time_ms":"bad","terminate":null}"#.to_owned();
    }
    let yielded =
        code_mode_spec::wait_yielding(&wait_null_input, std::time::Duration::from_millis(500));
    let yielded_val: Value = serde_json::from_str(&yielded).map_err(|e| e.to_string())?;
    if yielded_val.get("yield_time_ms").and_then(Value::as_u64) != Some(500) {
        return Err(format!(
            "wait_yielding did not replace null yield_time_ms: {yielded}"
        ));
    }
    stats.tool_checks += 1;

    let runtime_result = std::cell::RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, "audit_parity_exec"));
    let task: Task<'_> = Box::pin(async {
        let res = async {
            let mut crlf_turn = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"CRLF ok\"}\r\n\r\n",
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"CRLF ok\"}]}}\r\n\r\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\r\n\r\n",
            ).to_owned();
            if mutation == AuditParityMutation::PiCrlfSse {
                crlf_turn =
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"cut\"}\r\n"
                        .to_owned();
            }
            let crlf_sender = Arc::new(ScriptedSender::new(vec![crlf_turn]));
            let kv = SimSql::open(seed, clock);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let pi_harness = PiHarness::new()
                .openai(ep.clone())
                .sender(crlf_sender)
                .workspace("/workspace");
            let runtime = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store)
                .pi(pi_harness)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent, _events) = runtime
                .spawn()
                .thinking(Thinking::High)
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let turn = agent.prompt("test crlf").await.map_err(|e| e.to_string())?;
            let result = turn.result().await.map_err(|e| e.to_string())?;
            let _ = agent.shutdown().await;
            if result.final_message != "CRLF ok" {
                return Err(format!("Pi CRLF SSE failed: {:?}", result.final_message));
            }

            let bad_json_turn_1 = if mutation == AuditParityMutation::PiMalformedToolJson {
                concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"c_bad\",\"name\":\"read\",\"arguments\":\"{}\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                ).to_owned()
            } else {
                concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"c_bad\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\": broken\"}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                ).to_owned()
            };
            let bad_json_turn_2 = concat!(
                "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered\"}]}}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
            ).to_owned();
            let bad_sender = Arc::new(ScriptedSender::new(vec![bad_json_turn_1, bad_json_turn_2]));
            let kv2 = SimSql::open(seed + 100, clock);
            let store2 = nanocode::session_store(kv2.store()).map_err(|e| e.to_string())?;
            let runtime2 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store2)
                .pi(PiHarness::new()
                    .openai(ep.clone())
                    .sender(bad_sender.clone())
                    .workspace("/workspace"))
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent2, _ev2) = runtime2.spawn().build().await.map_err(|e| e.to_string())?;
            let t2 = agent2.prompt("bad json").await.map_err(|e| e.to_string())?;
            let _ = t2.result().await.map_err(|e| e.to_string())?;
            let _ = agent2.shutdown().await;
            let captured2 = bad_sender.captured();
            if captured2.len() < 2
                || !captured2[1].contains("Malformed JSON arguments")
                || !captured2[1].contains(UNPARSED_TOOL_ARGUMENTS_KEY)
            {
                return Err(format!(
                    "Pi malformed tool JSON did not feed back parse error: {:?}",
                    captured2.get(1)
                ));
            }

            let refusal_turn = if mutation == AuditParityMutation::PiBadStopReason {
                concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                ).to_owned()
            } else {
                concat!(
                    "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"refusal\",\"refusal\":\"cannot comply\"}]}}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
                ).to_owned()
            };
            let ref_sender = Arc::new(ScriptedSender::new(vec![refusal_turn]));
            let kv3 = SimSql::open(seed + 200, clock);
            let store3 = nanocode::session_store(kv3.store()).map_err(|e| e.to_string())?;
            let runtime3 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store3)
                .pi(PiHarness::new()
                    .openai(ep.clone())
                    .sender(ref_sender)
                    .workspace("/workspace"))
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent3, _ev3) = runtime3.spawn().build().await.map_err(|e| e.to_string())?;
            let t3 = agent3.prompt("refusal").await.map_err(|e| e.to_string())?;
            let r3 = t3.result().await;
            let _ = agent3.shutdown().await;
            if r3.is_ok() {
                return Err("Pi refusal response unexpectedly succeeded".to_owned());
            }

            let bash_out = pi_bash::run(
                &BigOutputShell,
                &ReadOnlyFiles,
                Path::new("/workspace"),
                None,
                "pi",
                &json!({"command": "seq 1 2500"}),
            )
            .await
            .map_err(|e| e.to_string())?;
            let bash_out = if mutation == AuditParityMutation::PiBashFailedSpill {
                format!("{bash_out} Full output: /tmp/pi-bash-fake.log")
            } else {
                bash_out
            };
            if bash_out.contains("Full output: /tmp/") || !bash_out.contains("could not be saved") {
                return Err(format!(
                    "Pi bash failed spill claimed fake file path: {bash_out}"
                ));
            }

            let cells = Arc::new(LocalCells::new());
            let host_arc: Arc<dyn CodeModeHost> = cells;
            let is_quiet = if mutation == AuditParityMutation::ArcQuietAndImageDetail {
                false
            } else {
                host_arc.quiet("sess-idle")
            };
            if !is_quiet {
                return Err(
                    "Arc<dyn CodeModeHost>::quiet returned false for idle LocalCells".to_owned(),
                );
            }

            let tool = Arc::new(
                FunctionTool::new(
                    "img_tool",
                    "Returns an original-detail image",
                    json!({"type": "object", "properties": {}}),
                    Arc::new(ParallelImageHandler),
                )
                .parallel_tool_calls(true)
                .content_results(true),
            );
            let emb = EmbeddedToolRuntime::new("/workspace", vec![tool.clone()]);
            if !emb.supports_parallel_tool_calls("img_tool") {
                return Err(
                    "EmbeddedToolRuntime::supports_parallel_tool_calls returned false for parallel tool"
                        .to_owned(),
                );
            }
            let raw =
                serde_json::value::RawValue::from_string("{}".to_owned()).map_err(|e| e.to_string())?;
            let out = Tool::execute(
                tool.as_ref(),
                ToolInput::Function(raw),
                ToolContext::new("m", "s", "c", &[], 0),
            )
            .await
            .map_err(|e| e.to_string())?;
            let structured = out
                .into_wire()
                .map_err(|e| e.to_string())?
                .structured_result
                .ok_or_else(|| "missing structured_result".to_owned())?;
            let parsed: Value = serde_json::from_str(structured.get()).map_err(|e| e.to_string())?;
            let detail = parsed
                .pointer("/content/0/_meta/codex~1imageDetail")
                .and_then(Value::as_str);
            if detail != Some("original") {
                return Err(format!("FunctionTool dropped ImageDetail in _meta: {parsed}"));
            }


            let g2_profile = AgyProfile::for_model("gemini-2.5-pro");
            let g2_debug = if mutation == AuditParityMutation::AgyGemini2ThinkingBudget {
                "Level(\"HIGH\")".to_owned()
            } else {
                format!("{:?}", g2_profile.thinking)
            };
            if !g2_debug.starts_with("Budget(") {
                return Err(format!(
                    "Antigravity gemini-2.5-pro must use Thinking::Budget, got {g2_debug}"
                ));
            }

            let plan_sender = Arc::new(ScriptedSender::new(vec![
                "data: {\"event_type\":\"interaction.complete\",\"interaction\":{\"id\":\"i1\",\"status\":\"completed\",\"outputs\":[{\"type\":\"text\",\"text\":\"seen\"}]}}\n\n".to_owned(),
            ]));
            let plan_client = AgyClient::new(
                AgyEndpoint {
                    base_url: "https://example.invalid".to_owned(),
                    auth: AgyAuth::Bearer("tok".to_owned()),
                    route: AgyRoute::GoogleAiPlan,
                    user_agent: "sim".to_owned(),
                    notice: None,
                },
                plan_sender.clone(),
            );
            let plan_body = json!({
                "contents": [
                    {
                        "role": "user",
                        "parts": [
                            {"text": "describe image"},
                            {"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgo="}}
                        ]
                    }
                ],
                "tools": [
                    {
                        "functionDeclarations": [
                            {
                                "name": "demo",
                                "description": "demo",
                                "parameters": {
                                    "type": "OBJECT",
                                    "properties": {
                                        "q": {"type": "STRING", "minLength": "3"}
                                    }
                                }
                            }
                        ]
                    }
                ]
            });
            let plan_req_str = serde_json::to_string(&plan_body).map_err(|e| e.to_string())?;
            let _ = plan_client
                .stream("gemini-3-flash", &plan_req_str, &mut |_| {})
                .await;
            let mut captured_plan = plan_sender
                .captured()
                .into_iter()
                .next()
                .unwrap_or_default();
            if mutation == AuditParityMutation::AgyPlanMultimodalAndSchema {
                captured_plan = captured_plan.replace("\"minLength\":3", "\"minLength\":\"3\"");
            }
            if !captured_plan.contains("\"mime_type\":\"image/png\"")
                || !captured_plan.contains("\"minLength\":3")
            {
                return Err(format!(
                    "GoogleAiPlan dropped inlineData or failed to normalize numeric minLength: {captured_plan}"
                ));
            }

            let agy_sender = Arc::new(ScriptedSender::new(vec![
                "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"a\"}]},\"finishReason\":\"STOP\"}]}}\n\n".to_owned(),
                "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"b\"}]},\"finishReason\":\"STOP\"}]}}\n\n".to_owned(),
            ]));
            let agy_client = AgyClient::new(
                AgyEndpoint {
                    base_url: "https://example.invalid".to_owned(),
                    auth: AgyAuth::Bearer("tok".to_owned()),
                    route: AgyRoute::Antigravity {
                        project: "proj".to_owned(),
                    },
                    user_agent: "sim".to_owned(),
                    notice: None,
                },
                agy_sender.clone(),
            );
            let req_s1 = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}], "labels": {"cascade_id": "session-alpha"}}).to_string();
            let req_s2 = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}], "labels": {"cascade_id": "session-beta"}}).to_string();
            let _ = agy_client.stream("gemini-4-neon", &req_s1, &mut |_| {}).await;
            let _ = agy_client.stream("gemini-4-neon", &req_s2, &mut |_| {}).await;
            let agy_caps = agy_sender.captured();
            let sid1 = agy_caps
                .first()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| {
                    v.pointer("/request/sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let mut sid2 = agy_caps
                .get(1)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| {
                    v.pointer("/request/sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            if mutation == AuditParityMutation::AgySessionIdAffinity {
                sid2 = sid1.clone();
            }
            if sid1.is_none() || sid2.is_none() || sid1 == sid2 {
                return Err(format!(
                    "Route::Antigravity collapsed distinct cascade_id sessions into same sessionId: {sid1:?} vs {sid2:?}"
                ));
            }

            let sig_sender = Arc::new(ScriptedSender::new(vec![concat!(
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hello\"}]}}]}\n\n",
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thoughtSignature\":\"sig_xyz\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            )
            .to_owned()]));
            let sig_client = AgyClient::new(
                AgyEndpoint {
                    base_url: "https://example.invalid".to_owned(),
                    auth: AgyAuth::ApiKey("k".to_owned()),
                    route: AgyRoute::GeminiApi,
                    user_agent: "sim".to_owned(),
                    notice: None,
                },
                sig_sender,
            );
            let sig_reply = sig_client
                .stream(
                    "gemini-4-neon",
                    "{\"contents\":[{\"role\":\"user\",\"parts\":[{\"text\":\"hi\"}]}]}",
                    &mut |_| {},
                )
                .await
                .map_err(|e| e.to_string())?;
            let merged_len = if mutation == AuditParityMutation::AgySignatureOnlyChunk {
                sig_reply.parts.len() + 1
            } else {
                sig_reply.parts.len()
            };
            if merged_len != 1
                || sig_reply.parts[0].thought_signature.as_deref() != Some("sig_xyz")
            {
                return Err(format!(
                    "Antigravity failed to merge signature-only chunk (text=None): {:?}",
                    sig_reply.parts
                ));
            }

            let mut acc = MessageAccumulator::new(StreamEvent::MessageStart {
                message: MessageResponse {
                    id: "msg_1".to_owned(),
                    model: "claude-opus-5-5".to_owned(),
                    role: nanocode_backend_claude_client::Role::Assistant,
                    content: Vec::new(),
                    stop_reason: None,
                    stop_details: None,
                    usage: Default::default(),
                    container: None,
                },
            })
            .map_err(|e| e.to_string())?;
            let acc_events = vec![
                StreamEvent::ContentBlockStart {
                    index: 0,
                    content_block: ContentBlock::ToolUse {
                        id: "tu_arr".to_owned(),
                        name: "bash".to_owned(),
                        input: Default::default(),
                        extra: Default::default(),
                    },
                },
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentDelta::InputJsonDelta {
                        partial_json: if mutation == AuditParityMutation::ClaudeNonObjectToolJsonAndCtxTrunc {
                            "{\"command\":\"ok\"}".to_owned()
                        } else {
                            "[1,2,3]".to_owned()
                        },
                    },
                },
                StreamEvent::MessageDelta {
                    delta: MessageChange {
                        stop_reason: Some(StopReason::ModelContextWindowExceeded),
                        stop_details: None,
                        container: None,
                    },
                    usage: Default::default(),
                },
                StreamEvent::MessageStop,
            ];
            for ev in acc_events {
                acc.push(ev).map_err(|e| e.to_string())?;
            }
            let finished = acc.finish().map_err(|e| e.to_string())?;
            let finished_json = serde_json::to_string(&finished.content).map_err(|e| e.to_string())?;
            if !finished_json.contains("__unparsedToolInput") {
                return Err(format!(
                    "Claude accumulator did not wrap non-object tool input on ModelContextWindowExceeded: {finished_json}"
                ));
            }

            if !ClaudeModel::Fable55.supports_effort_updates() {
                return Err("ClaudeModel::Fable55 must support effort updates".to_owned());
            }
            let web = ClaudeWeb::new(BigWebProvider);
            let mut web_text = web
                .execute(
                    "WebFetch",
                    json!({"url": "https://example.com", "prompt": "read"}),
                )
                .await?;
            if mutation == AuditParityMutation::ClaudeFable55AndWebTrunc {
                web_text = web_text.replace("[web output truncated", "[ok");
            }
            if !web_text.contains("[web output truncated at ") {
                return Err(
                    "ClaudeWeb silently truncated >32KB output without truncation marker"
                        .to_owned(),
                );
            }

            Ok::<_, String>(())
        }
        .await;
        runtime_result.replace(Some(res));
    });
    let ended = executor.run(vec![task], Some(clock.now_ns() + 30_000_000_000));
    while !host::spawned().is_empty() {}
    runtime_result
        .into_inner()
        .ok_or_else(|| format!("audit_parity async task did not finish (ended={ended:?})"))??;

    stats.wire_checks += 3;
    stats.tool_checks += 2;
    stats.runtime_checks += 3;
    digest = fnv(digest, b"audit_parity_v1");

    Ok((digest, stats))
}

pub fn judge(
    seed: u64,
    mutation: AuditParityMutation,
    twice: bool,
    verbose: bool,
    totals: &mut AuditParityStats,
) -> Option<String> {
    let first = run_checks(seed, mutation);
    match first {
        Ok((digest, stats)) => {
            totals.add(&stats);
            if verbose {
                println!("seed {seed} digest {digest:016x} audit_parity stats={stats:?}");
            }
            if !twice {
                return None;
            }
            match run_checks(seed, mutation) {
                Ok((second_digest, _)) if second_digest == digest => None,
                Ok((second_digest, _)) => Some(format!(
                    "audit_parity :: nondeterminism: digest {digest:016x} then {second_digest:016x}"
                )),
                Err(error) => Some(format!("audit_parity :: {error}")),
            }
        }
        Err(error) => Some(format!("audit_parity :: {error}")),
    }
}

pub fn replay(seed: u64, mutation: AuditParityMutation) -> String {
    let mut command = format!("nanocode-sim --scenario audit_parity --seed {seed}");
    if mutation != AuditParityMutation::None {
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
    mutation: AuditParityMutation,
    totals: &AuditParityStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=audit_parity mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        AuditParityMutation::None if failed == 0 => ExitCode::SUCCESS,
        AuditParityMutation::None => ExitCode::FAILURE,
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
