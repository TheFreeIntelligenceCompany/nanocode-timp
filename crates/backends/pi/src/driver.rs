use crate::anthropic::{self, AnthropicEndpoint};
use crate::durability::{FAMILY, PiCheckpointPayload, decode_messages, prompt_messages};
use crate::fold::{PiCompacted, PiDecision, PiFold, PiPinnedTemplate};
use crate::google::{self, GoogleEndpoint};
use crate::openai::{self, OpenAiEndpoint};
use crate::prompts::{
    ContextFile, DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_RESERVE_TOKENS, SUMMARIZATION_PROMPT,
    SUMMARIZATION_SYSTEM_PROMPT, SystemPromptOptions, TURN_PREFIX_SUMMARIZATION_PROMPT,
    UPDATE_SUMMARIZATION_PROMPT, build_system_prompt,
};
use crate::tools::tool_output_to_pi_content;
use crate::types::{
    CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolSpec, PiUsage, ProviderKind,
    default_context_window, default_max_output_tokens, estimate_messages_tokens,
    has_preservable_reasoning,
};
use nanocode_agent_core::{
    Agent, AgentHandle, AgentSessionContext, Capabilities, ForkRequest, HarnessFamily, Lineage,
    ModelSelection, Mutability, NanocodeError, Persistence, Result, SessionCheckpoint, SideAnswer,
    SpawnOptions, Thinking, TurnResult,
    backend::{
        BackendFuture, BackendPrompt, BackendPromptRoute, BackendTurn, BackendTurnKey,
        LifecycleBackend,
    },
    events::{AgentEventKind, AgentEventPublisher, AgentEvents},
    input::{Prompt, PromptInput, PromptMessage, UserInput},
};
use nanocode_durability::{
    DurableOwner, EncodedPayload, StoreError, agent_error,
    facts::{
        BlockRef, Decision, EffectResult, Fact, FactLog, Folded, Intent, IntentTarget, ModelOut,
        OwnedFact, commit_fact, fold_facts,
    },
};
use nanocode_http::layer::Sender;
use nanocode_sync::future::{Either, select};
use nanocode_sync::{Atom, Signal, join_in_order};
use nanocode_tool_contracts::{ToolContext, ToolDefinition, ToolInput};
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_types::events::EventPayload;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

const OPEN: u8 = 0;
const CLOSING: u8 = 1;
const STOPPED: u8 = 2;

const MAX_ROUNDS_PER_TURN: usize = 256;
const MAX_OUTPUT_CONTINUATIONS: u32 = 3;
const MAX_OVERFLOW_COMPACTION_RECOVERIES: u32 = 2;
const MAX_COMPACTION_TRANSCRIPT_BYTES: usize = 400_000;
pub const COMPACTION_TOOL_RESULT_MAX_CHARS: usize = 2_000;
const MAX_CONSECUTIVE_IDENTICAL_TOOL_ERRORS: usize = 8;

fn is_context_window_exceeded_error(error: &NanocodeError) -> bool {
    let lower = error.to_string().to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("prompt is too long")
        || lower.contains("maximum context length")
        || lower.contains("exceed context limit")
        || lower.contains("exceeds the context window")
        || lower.contains("exceeds the maximum number of tokens")
        || (lower.contains("input token count") && lower.contains("exceed"))
        || (lower.contains("input length")
            && lower.contains("max_tokens")
            && lower.contains("exceed"))
}

pub fn find_compaction_split_index(
    messages: &[PiMessage],
    keep_recent_tokens: u64,
) -> Option<usize> {
    if messages.len() < 4 {
        return None;
    }
    let mut keep_tokens = 0u64;
    let mut split_idx = None;
    for idx in (1..messages.len()).rev() {
        let est = estimate_messages_tokens(&messages[idx..=idx]);
        if keep_tokens + est > keep_recent_tokens && split_idx.is_some() {
            break;
        }
        keep_tokens = keep_tokens.saturating_add(est);
        if matches!(
            messages[idx],
            PiMessage::User { .. } | PiMessage::Assistant { .. }
        ) {
            split_idx = Some(idx);
        }
    }
    split_idx.filter(|&idx| idx > 0 && idx < messages.len())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionPlan {
    pub split_idx: usize,
    pub history_start: usize,
    pub turn_start_idx: Option<usize>,
    pub previous_summary: Option<String>,
}

pub fn extract_previous_summary(message: &PiMessage) -> Option<String> {
    let PiMessage::User { content } = message else {
        return None;
    };
    let text = content
        .iter()
        .filter_map(|block| match block {
            PiContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let start_tag = "<summary>\n";
    let end_tag = "\n</summary>";
    let start = text.find(start_tag)? + start_tag.len();
    let end = text[start..].rfind(end_tag)? + start;
    let inner = text[start..end].trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

pub fn plan_compaction_split(
    messages: &[PiMessage],
    keep_recent_tokens: u64,
) -> Option<CompactionPlan> {
    let split_idx = find_compaction_split_index(messages, keep_recent_tokens)?;
    let previous_summary = messages.first().and_then(extract_previous_summary);
    let history_start = usize::from(previous_summary.is_some());
    let is_turn_start = matches!(messages[split_idx], PiMessage::User { .. });
    let turn_start_idx = if is_turn_start {
        None
    } else {
        (history_start..split_idx)
            .rev()
            .find(|&idx| matches!(messages[idx], PiMessage::User { .. }))
    };
    Some(CompactionPlan {
        split_idx,
        history_start,
        turn_start_idx,
        previous_summary,
    })
}

pub fn truncate_tool_result_for_summary(text: &str) -> String {
    let total_chars = text.chars().count();
    if total_chars <= COMPACTION_TOOL_RESULT_MAX_CHARS {
        return text.to_owned();
    }
    let head: String = text
        .chars()
        .take(COMPACTION_TOOL_RESULT_MAX_CHARS)
        .collect();
    let omitted = total_chars - COMPACTION_TOOL_RESULT_MAX_CHARS;
    format!("{head}\n\n[... {omitted} more characters truncated]")
}

fn truncate_compaction_transcript(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let head_budget = max_bytes / 3;
    let tail_budget = max_bytes.saturating_sub(head_budget);
    let head_end = text.floor_char_boundary(head_budget);
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail_budget));
    let omitted = text
        .len()
        .saturating_sub(head_end + (text.len() - tail_start));
    format!(
        "{}...[{} bytes truncated]...{}",
        &text[..head_end],
        omitted,
        &text[tail_start..]
    )
}

pub fn serialize_messages_for_summary(messages: &[PiMessage]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for msg in messages {
        match msg {
            PiMessage::User { content } => {
                let text = content
                    .iter()
                    .filter_map(|block| match block {
                        PiContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    parts.push(format!("[User]: {text}"));
                }
            }
            PiMessage::Assistant { content, .. } => {
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();
                for block in content {
                    match block {
                        PiContent::Text { text } if !text.is_empty() => {
                            text_parts.push(text.as_str());
                        }
                        PiContent::ToolCall {
                            name, arguments, ..
                        } => {
                            let args_str = arguments
                                .as_object()
                                .map(|obj| {
                                    obj.iter()
                                        .map(|(k, v)| {
                                            let rendered = v
                                                .as_str()
                                                .map_or_else(|| v.to_string(), ToOwned::to_owned);
                                            format!("{k}={rendered}")
                                        })
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                                .unwrap_or_else(|| arguments.to_string());
                            tool_calls.push(format!("{name}({args_str})"));
                        }
                        _ => {}
                    }
                }
                if !text_parts.is_empty() {
                    parts.push(format!("[Assistant]: {}", text_parts.join("\n")));
                }
                if !tool_calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", tool_calls.join("; ")));
                }
            }
            PiMessage::ToolResult { content, .. } => {
                let text = content
                    .iter()
                    .filter_map(|c| match c {
                        PiContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !text.is_empty() {
                    parts.push(format!(
                        "[Tool result]: {}",
                        truncate_tool_result_for_summary(&text)
                    ));
                }
            }
        }
    }
    truncate_compaction_transcript(&parts.join("\n\n"), MAX_COMPACTION_TRANSCRIPT_BYTES)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileOps {
    pub read: std::collections::BTreeSet<String>,
    pub written: std::collections::BTreeSet<String>,
    pub edited: std::collections::BTreeSet<String>,
}

fn extract_tag_lines(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = text.find(&open) else {
        return Vec::new();
    };
    let rest = &text[start + open.len()..];
    let Some(end) = rest.find(&close) else {
        return Vec::new();
    };
    rest[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn extract_file_ops(messages: &[PiMessage], previous_summary: Option<&str>) -> FileOps {
    let mut ops = FileOps::default();
    if let Some(prev) = previous_summary {
        for path in extract_tag_lines(prev, "read-files") {
            ops.read.insert(path);
        }
        for path in extract_tag_lines(prev, "modified-files") {
            ops.edited.insert(path);
        }
    }
    for msg in messages {
        let PiMessage::Assistant { content, .. } = msg else {
            continue;
        };
        for block in content {
            let PiContent::ToolCall {
                name, arguments, ..
            } = block
            else {
                continue;
            };
            let Some(path) = arguments.get("path").and_then(Value::as_str) else {
                continue;
            };
            match name.as_str() {
                "read" => {
                    ops.read.insert(path.to_owned());
                }
                "write" => {
                    ops.written.insert(path.to_owned());
                }
                "edit" => {
                    ops.edited.insert(path.to_owned());
                }
                _ => {}
            }
        }
    }
    ops
}

pub fn format_file_ops_xml(ops: &FileOps) -> String {
    let mut modified: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for path in &ops.edited {
        modified.insert(path.as_str());
    }
    for path in &ops.written {
        modified.insert(path.as_str());
    }
    let read_only: Vec<&str> = ops
        .read
        .iter()
        .map(String::as_str)
        .filter(|path| !modified.contains(path))
        .collect();
    let modified_list: Vec<&str> = modified.into_iter().collect();
    let mut out = String::new();
    if !read_only.is_empty() {
        out.push_str(&format!(
            "\n\n<read-files>\n{}\n</read-files>",
            read_only.join("\n")
        ));
    }
    if !modified_list.is_empty() {
        out.push_str(&format!(
            "\n\n<modified-files>\n{}\n</modified-files>",
            modified_list.join("\n")
        ));
    }
    out
}

pub fn build_compaction_prompt(transcript: &str, previous_summary: Option<&str>) -> String {
    let mut prompt = format!("<conversation>\n{transcript}\n</conversation>\n\n");
    if let Some(prev) = previous_summary {
        prompt.push_str(&format!(
            "<previous-summary>\n{prev}\n</previous-summary>\n\n{UPDATE_SUMMARIZATION_PROMPT}"
        ));
    } else {
        prompt.push_str(SUMMARIZATION_PROMPT);
    }
    prompt
}

pub fn build_turn_prefix_prompt(transcript: &str) -> String {
    format!("<conversation>\n{transcript}\n</conversation>\n\n{TURN_PREFIX_SUMMARIZATION_PROMPT}")
}

pub fn validate_compaction_response(response: &PiModelResponse, label: &str) -> Result<String> {
    if let Some(stop) = response.stop_reason.as_deref() {
        let lower = stop.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "max_tokens" | "maxtokens" | "incomplete" | "length"
        ) {
            return Err(NanocodeError::InvalidRequest(format!(
                "{label} failed: generation hit the token cap and the summary is incomplete"
            )));
        }
        if lower == "error" {
            return Err(NanocodeError::InvalidRequest(format!("{label} failed")));
        }
    }
    if !response.tool_calls().is_empty() {
        return Err(NanocodeError::InvalidRequest(format!(
            "{label} failed: model attempted a tool call during summarization"
        )));
    }
    let text = response.text();
    if text.trim().is_empty() {
        return Err(NanocodeError::InvalidRequest(format!(
            "{label} failed: empty summary response"
        )));
    }
    Ok(text)
}
const EMPTY_TURN_RECOVERY_PROMPT: &str = "Your previous response contained no output or tool calls. Continue working on the task or provide your final verified summary.";
const INCOMPLETE_TURN_NUDGE_PROMPT: &str = "You indicated work is still unfinished or unverified. Diagnose the blocker and complete and verify the remaining work before finishing.";
const OUTPUT_CONTINUATION_PROMPT: &str =
    "Output token limit hit. Resume directly — no apology, no recap of what you already wrote.";

#[cfg(test)]
const fn usage_input_tokens(usage: &PiUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cached_input_tokens)
        .saturating_add(usage.cache_write_input_tokens)
}

const fn calibrated_tokens(est_now: u64, last_input_tokens: u64, last_est_tokens: u64) -> u64 {
    if last_input_tokens > 0 {
        last_input_tokens.saturating_add(est_now.saturating_sub(last_est_tokens))
    } else {
        est_now
    }
}

const fn effective_auto_compact_window(
    auto_compact_window: Option<u64>,
    configured_context_window: Option<u64>,
    default_window: u64,
    _provider: ProviderKind,
) -> u64 {
    if let Some(explicit) = auto_compact_window {
        return explicit;
    }
    match configured_context_window {
        Some(configured) => configured,
        None => default_window,
    }
}

fn turn_recovery_prompt(
    text: &str,
    empty_recovered: &mut bool,
    incomplete_nudged: &mut bool,
) -> Option<&'static str> {
    if text.trim().is_empty() && !*empty_recovered {
        *empty_recovered = true;
        return Some(EMPTY_TURN_RECOVERY_PROMPT);
    }
    if !*incomplete_nudged && nanocode_tool_host::deadline::admits_incomplete(text) {
        *incomplete_nudged = true;
        return Some(INCOMPLETE_TURN_NUDGE_PROMPT);
    }
    None
}

fn run_started_payload(model: &str, provider: ProviderKind, thinking: Thinking) -> Value {
    let reasoning_mode = if thinking == Thinking::None {
        "disabled"
    } else {
        match provider {
            ProviderKind::Anthropic => {
                if anthropic::supports_adaptive_thinking(model) {
                    "adaptive"
                } else {
                    "budget"
                }
            }
            ProviderKind::OpenAi => "standard",
            ProviderKind::Google => {
                if google::uses_google_thinking_level(model) {
                    "level"
                } else {
                    "budget"
                }
            }
        }
    };
    json!({
        "model": model,
        "reasoning_mode": reasoning_mode,
        "effort": thinking.as_str(),
        "transport": provider.transport_label(),
        "orchestration": FAMILY,
    })
}

pub struct DriverConfig {
    pub session_id: String,
    pub lineage: Lineage,
    pub workspace: PathBuf,
    pub model: ModelSelection,
    pub thinking: Thinking,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub auto_compact_window: Option<u64>,
    pub headless: bool,
    pub deadline: Option<nanocode_tool_host::deadline::Deadline>,
    pub append_system_prompt: Option<String>,
    pub context_files: Vec<ContextFile>,
    pub anthropic: Option<AnthropicEndpoint>,
    pub anthropic_sender: Option<Arc<dyn Sender>>,
    pub openai: Option<OpenAiEndpoint>,
    pub google: Option<GoogleEndpoint>,
    pub google_sender: Option<Arc<dyn Sender>>,
    pub sender: Option<Arc<dyn Sender>>,
    pub runtime: ToolRuntime,
    pub handle: AgentHandle,
    pub durable: Option<Arc<DurableOwner>>,
    pub fact_log: Option<Arc<dyn FactLog>>,
    pub initial_fold: Option<Folded<PiFold>>,
    pub initial_messages: Vec<PiMessage>,
    pub initial_template: Option<PiPinnedTemplate>,
    pub cache_retention: CacheRetention,
    pub initial_last_request_unix_ms: u64,
    pub initial_last_input_tokens: u64,
    pub initial_last_est_tokens: u64,
}

#[derive(Clone)]
struct PendingSteer {
    id: Option<String>,
    prompt: Prompt,
}

#[derive(Clone)]
struct ActiveTurn {
    key: u64,
    cancel: Arc<Signal>,
}

pub struct Inner {
    config: DriverConfig,
    life: AtomicU8,
    busy: AtomicBool,
    thinking: Atom<Thinking>,
    auto_compact: Atom<Option<u64>>,
    messages: Atom<Vec<PiMessage>>,
    folded: Atom<Option<Folded<PiFold>>>,
    active: Atom<Option<ActiveTurn>>,
    steers: Atom<Vec<PendingSteer>>,
    turn_counter: AtomicU64,
    model_calls: AtomicU32,
    last_input_tokens: AtomicU64,
    last_est_tokens: AtomicU64,
    last_request_unix_ms: AtomicU64,
    cache_retention: CacheRetention,
    pinned_template: Atom<Option<PiPinnedTemplate>>,
    last_announced_date: Atom<Option<String>>,
    template_drift_checked: AtomicBool,
    google_round_seq: AtomicU64,
    deadline: Option<nanocode_tool_host::deadline::Reminders>,
}

#[derive(Clone)]
pub struct Driver {
    inner: Arc<Inner>,
}

impl Driver {
    #[must_use]
    pub fn new(mut config: DriverConfig) -> Self {
        let thinking = config.thinking;
        let auto_compact = config.auto_compact_window;
        let messages = config.initial_messages.clone();
        let initial_round = u64::try_from(messages.len()).unwrap_or(0);
        let folded = config.initial_fold.take();
        let initial_template = config.initial_template.take();
        let initial_date = initial_template
            .as_ref()
            .and_then(|template| template.date.clone());
        let drift_checked = initial_template.is_none();
        let initial_input_tokens = config.initial_last_input_tokens;
        let initial_est_tokens = config.initial_last_est_tokens;
        let initial_last_request_ms = config.initial_last_request_unix_ms;
        let cache_retention = config.cache_retention;
        let deadline = config
            .deadline
            .map(nanocode_tool_host::deadline::Reminders::new);
        Self {
            inner: Arc::new(Inner {
                config,
                life: AtomicU8::new(OPEN),
                busy: AtomicBool::new(false),
                thinking: Atom::new(thinking),
                auto_compact: Atom::new(auto_compact),
                messages: Atom::new(messages),
                folded: Atom::new(folded),
                active: Atom::new(None),
                steers: Atom::new(Vec::new()),
                turn_counter: AtomicU64::new(0),
                model_calls: AtomicU32::new(0),
                last_input_tokens: AtomicU64::new(initial_input_tokens),
                last_est_tokens: AtomicU64::new(initial_est_tokens),
                last_request_unix_ms: AtomicU64::new(initial_last_request_ms),
                cache_retention,
                pinned_template: Atom::new(initial_template),
                last_announced_date: Atom::new(initial_date),
                template_drift_checked: AtomicBool::new(drift_checked),
                google_round_seq: AtomicU64::new(initial_round),
                deadline,
            }),
        }
    }
}

fn prompt_to_contents(prompt: &Prompt) -> Vec<PiContent> {
    let mut blocks = Vec::new();
    match &prompt.instruction {
        PromptInput::Text(text) => {
            if !text.is_empty() {
                blocks.push(PiContent::Text { text: text.clone() });
            }
        }
        PromptInput::Content(items) => {
            for item in items {
                match item {
                    UserInput::Text { text } => {
                        if !text.is_empty() {
                            blocks.push(PiContent::Text { text: text.clone() });
                        }
                    }
                    UserInput::Image { image_url, .. } => {
                        if let Some(rest) = image_url.strip_prefix("data:")
                            && let Some((mime, data)) = rest.split_once(";base64,")
                        {
                            blocks.push(PiContent::Image {
                                mime_type: mime.to_owned(),
                                data: data.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if blocks.is_empty() {
        blocks.push(PiContent::Text {
            text: String::new(),
        });
    }
    blocks
}

#[derive(Clone, Copy)]
enum ToolRoute {
    Direct,
    ClaudeBash,
    ClaudeRead,
    ClaudeWrite,
    ClaudeEdit,
    CodexExecCommand,
}

fn tool_supports_parallel(
    runtime: &ToolRuntime,
    route: ToolRoute,
    call: &crate::types::PiToolCall,
) -> bool {
    if call
        .arguments
        .get(crate::types::UNPARSED_TOOL_ARGUMENTS_KEY)
        .is_some()
    {
        return true;
    }
    match route {
        ToolRoute::ClaudeRead => runtime.supports_parallel_tool_calls("Read"),
        ToolRoute::Direct => runtime.supports_parallel_tool_calls(&call.name),
        ToolRoute::ClaudeBash
        | ToolRoute::ClaudeWrite
        | ToolRoute::ClaudeEdit
        | ToolRoute::CodexExecCommand => false,
    }
}

fn tool_call_batches(
    tool_calls: &[crate::types::PiToolCall],
    tool_routes: &std::collections::HashMap<String, ToolRoute>,
    runtime: &ToolRuntime,
) -> Vec<std::ops::Range<usize>> {
    let mut batches = Vec::new();
    let mut index = 0;
    while index < tool_calls.len() {
        let route = tool_routes
            .get(&tool_calls[index].name)
            .copied()
            .unwrap_or(ToolRoute::Direct);
        if !tool_supports_parallel(runtime, route, &tool_calls[index]) {
            batches.push(index..index + 1);
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < tool_calls.len() {
            let next_route = tool_routes
                .get(&tool_calls[index].name)
                .copied()
                .unwrap_or(ToolRoute::Direct);
            if !tool_supports_parallel(runtime, next_route, &tool_calls[index]) {
                break;
            }
            index += 1;
        }
        batches.push(start..index);
    }
    batches
}

fn pi_spec(name: &str) -> Option<PiToolSpec> {
    Some(PiToolSpec {
        name: name.to_owned(),
        description: nanocode_backend_pi_tools::description(name)?.to_owned(),
        parameters: nanocode_backend_pi_tools::parameters(name)?,
    })
}

fn collect_tool_specs(
    runtime: &ToolRuntime,
    session_id: &str,
) -> Result<(
    Vec<PiToolSpec>,
    std::collections::HashMap<String, ToolRoute>,
)> {
    let mut raw = Vec::new();
    let mut names = std::collections::HashSet::new();
    let defs = runtime
        .try_model_specs(session_id)
        .map_err(NanocodeError::InvalidRequest)?;
    for def in defs {
        if let ToolDefinition::Function {
            name,
            description,
            parameters,
            ..
        } = def
        {
            let name_str = name.to_string();
            if name_str == "hands" {
                continue;
            }
            let schema = serde_json::to_value(&parameters)
                .unwrap_or_else(|_| json!({ "type": "object", "properties": {} }));
            names.insert(name_str.clone());
            raw.push(PiToolSpec {
                name: name_str,
                description: description.to_string(),
                parameters: schema,
            });
        }
    }

    let mut specs = Vec::new();
    let mut routes = std::collections::HashMap::new();
    let mut hidden_aliases = std::collections::HashSet::new();

    let has_native_pi = crate::tools::HAND_TOOLS
        .iter()
        .any(|name| names.contains(*name));

    if has_native_pi {
        for upper in ["Bash", "Read", "Edit", "Write", "exec_command"] {
            hidden_aliases.insert(upper);
        }
    } else {
        let mappings: [(&str, &str, ToolRoute); 4] = [
            ("read", "Read", ToolRoute::ClaudeRead),
            ("bash", "Bash", ToolRoute::ClaudeBash),
            ("edit", "Edit", ToolRoute::ClaudeEdit),
            ("write", "Write", ToolRoute::ClaudeWrite),
        ];
        for (pi_name, hand_name, route) in mappings {
            if names.contains(hand_name) {
                if let Some(spec) = pi_spec(pi_name) {
                    specs.push(spec);
                    routes.insert(pi_name.to_owned(), route);
                    hidden_aliases.insert(hand_name);
                }
            } else if pi_name == "bash"
                && names.contains("exec_command")
                && let Some(spec) = pi_spec("bash")
            {
                specs.push(spec);
                routes.insert("bash".to_owned(), ToolRoute::CodexExecCommand);
                hidden_aliases.insert("exec_command");
            }
        }
        if routes.contains_key("bash") {
            hidden_aliases.insert("exec_command");
        }
    }

    let mut native_hand_specs: Vec<PiToolSpec> = Vec::new();
    let mut extra_specs: Vec<PiToolSpec> = Vec::new();
    let shuffled = crate::sim::mutated(crate::sim::Mutation::ToolOrderShuffled);
    for spec in raw {
        if hidden_aliases.contains(spec.name.as_str()) || routes.contains_key(&spec.name) {
            continue;
        }
        routes.insert(spec.name.clone(), ToolRoute::Direct);
        if shuffled {
            specs.push(spec);
        } else if has_native_pi && crate::tools::HAND_TOOLS.contains(&spec.name.as_str()) {
            native_hand_specs.push(spec);
        } else {
            extra_specs.push(spec);
        }
    }
    if !shuffled {
        native_hand_specs.sort_by_key(|spec| {
            crate::tools::HAND_TOOLS
                .iter()
                .position(|name| *name == spec.name)
                .unwrap_or(usize::MAX)
        });
        extra_specs.sort_by(|left, right| left.name.cmp(&right.name));
        specs.extend(native_hand_specs);
        specs.extend(extra_specs);
    }

    Ok((specs, routes))
}

async fn run_one_tool(
    runtime: &ToolRuntime,
    target: &str,
    args: &Value,
    call_ctx: ToolContext<'_>,
) -> std::result::Result<(Vec<PiContent>, bool), String> {
    let raw_args = serde_json::value::to_raw_value(args).unwrap_or_else(|_| {
        serde_json::value::RawValue::from_string("{}".to_owned()).unwrap_or_else(|_| unreachable!())
    });
    match runtime
        .execute_tool(target, ToolInput::Function(raw_args), call_ctx)
        .await
    {
        Ok(output) => Ok(tool_output_to_pi_content(&output)),
        Err(error) => Ok((
            vec![PiContent::Text {
                text: error.to_string(),
            }],
            true,
        )),
    }
}

async fn execute_routed_tool(
    runtime: &ToolRuntime,
    route: ToolRoute,
    name: &str,
    arguments: &Value,
    ctx: ToolContext<'_>,
) -> std::result::Result<(Vec<PiContent>, bool), String> {
    match route {
        ToolRoute::Direct => run_one_tool(runtime, name, arguments, ctx).await,
        ToolRoute::ClaudeBash => {
            let mut mapped = serde_json::Map::new();
            if let Some(cmd) = arguments.get("command").and_then(Value::as_str) {
                mapped.insert("command".to_owned(), Value::String(cmd.to_owned()));
            }
            if let Some(secs) = arguments.get("timeout").and_then(Value::as_f64)
                && secs.is_finite()
                && secs > 0.0
            {
                let ms = (secs * 1000.0).clamp(1000.0, 600_000.0) as u64;
                mapped.insert("timeout".to_owned(), Value::Number(ms.into()));
            }
            run_one_tool(runtime, "Bash", &Value::Object(mapped), ctx).await
        }
        ToolRoute::CodexExecCommand => {
            let mut mapped = serde_json::Map::new();
            if let Some(cmd) = arguments.get("command").and_then(Value::as_str) {
                mapped.insert("cmd".to_owned(), Value::String(cmd.to_owned()));
            }
            if let Some(secs) = arguments.get("timeout").and_then(Value::as_f64)
                && secs.is_finite()
                && secs > 0.0
            {
                let ms = (secs * 1000.0).clamp(1000.0, 30_000.0) as u64;
                mapped.insert("yield_time_ms".to_owned(), Value::Number(ms.into()));
            }
            run_one_tool(runtime, "exec_command", &Value::Object(mapped), ctx).await
        }
        ToolRoute::ClaudeRead => {
            let mut mapped = serde_json::Map::new();
            if let Some(path) = arguments.get("path").and_then(Value::as_str) {
                mapped.insert("file_path".to_owned(), Value::String(path.to_owned()));
            }
            if let Some(offset) = arguments.get("offset") {
                mapped.insert("offset".to_owned(), offset.clone());
            }
            if let Some(limit) = arguments.get("limit") {
                mapped.insert("limit".to_owned(), limit.clone());
            }
            run_one_tool(runtime, "Read", &Value::Object(mapped), ctx).await
        }
        ToolRoute::ClaudeWrite => {
            let mut mapped = serde_json::Map::new();
            if let Some(path) = arguments.get("path").and_then(Value::as_str) {
                mapped.insert("file_path".to_owned(), Value::String(path.to_owned()));
            }
            if let Some(content) = arguments.get("content").and_then(Value::as_str) {
                mapped.insert("content".to_owned(), Value::String(content.to_owned()));
            }
            run_one_tool(runtime, "Write", &Value::Object(mapped), ctx).await
        }
        ToolRoute::ClaudeEdit => {
            let path = arguments
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut pairs: Vec<(String, String)> = Vec::new();
            if let Some(edits) = arguments.get("edits").and_then(Value::as_array) {
                for entry in edits {
                    let old_text = entry
                        .get("oldText")
                        .or_else(|| entry.get("old_string"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let new_text = entry
                        .get("newText")
                        .or_else(|| entry.get("new_string"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    pairs.push((old_text, new_text));
                }
            } else if let Some(old_text) = arguments
                .get("oldText")
                .or_else(|| arguments.get("old_string"))
                .and_then(Value::as_str)
            {
                let new_text = arguments
                    .get("newText")
                    .or_else(|| arguments.get("new_string"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                pairs.push((old_text.to_owned(), new_text.to_owned()));
            }
            if pairs.is_empty() {
                return Ok((
                    vec![PiContent::Text {
                        text: "edit requires non-empty edits array".to_owned(),
                    }],
                    true,
                ));
            }
            let mut combined = Vec::new();
            for (old_text, new_text) in pairs {
                let mapped = json!({
                    "file_path": path,
                    "old_string": old_text,
                    "new_string": new_text,
                });
                let (content, is_err) = run_one_tool(runtime, "Edit", &mapped, ctx).await?;
                combined.extend(content);
                if is_err {
                    return Ok((combined, true));
                }
            }
            Ok((combined, false))
        }
    }
}

fn emit_event(events: &AgentEventPublisher, kind: AgentEventKind, payload: Value) {
    if let Ok(encoded) = EventPayload::encode(&payload) {
        let _ = events.publish_next(kind, encoded);
    }
}

impl Inner {
    fn life(&self) -> u8 {
        self.life.load(Ordering::Acquire)
    }

    fn model_name(&self) -> &str {
        self.config.model.as_str()
    }

    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::for_model(self.model_name())
    }

    fn steer_accepted(
        &self,
        events: &AgentEventPublisher,
        turn_id: &str,
        steer_index: u64,
        id: Option<&str>,
        steer: &Prompt,
    ) {
        let item = id.map_or_else(|| steer_index.to_string(), str::to_owned);
        emit_event(
            events,
            AgentEventKind::InputAccepted,
            json!({
                "session_id": self.config.session_id,
                "turn_id": turn_id,
                "item_id": format!("{turn_id}:steer:{item}"),
                "kind": "steer",
                "request_id": id,
                "input": steer.instruction,
            }),
        );
        emit_event(
            events,
            AgentEventKind::RunSteered,
            json!({ "steer_index": steer_index, "message_id": id }),
        );
    }

    fn thinking(&self) -> Thinking {
        *self.thinking.get()
    }

    fn build_checkpoint_payload(&self) -> PiCheckpointPayload {
        let mut payload = PiCheckpointPayload::new(
            self.model_name().to_owned(),
            self.thinking(),
            (*self.messages.get()).clone(),
        );
        payload.template = (*self.pinned_template.get()).clone();
        payload.cache_one_hour = self.cache_retention == CacheRetention::Long;
        payload.cache_retention = Some(self.cache_retention);
        payload.last_request_unix_ms = self.last_request_unix_ms.load(Ordering::Acquire);
        payload.last_input_tokens = self.last_input_tokens.load(Ordering::Acquire);
        payload.last_est_tokens = self.last_est_tokens.load(Ordering::Acquire);
        payload
    }

    fn checkpoint(&self) -> SessionCheckpoint {
        let payload = self.build_checkpoint_payload();
        SessionCheckpoint::native(
            self.config.session_id.clone(),
            self.config.model.clone(),
            self.thinking(),
            self.config.lineage.clone(),
            self.config.session_id.clone(),
            None,
            true,
            payload.to_value(),
        )
    }

    fn system_prompt(&self, specs: &[PiToolSpec]) -> String {
        let selected_tools = specs.iter().map(|spec| spec.name.clone()).collect();
        let extra_tools = specs
            .iter()
            .filter(|spec| nanocode_backend_pi_tools::prompt_snippet(&spec.name).is_none())
            .map(|spec| crate::prompts::ExtraToolPrompt {
                name: spec.name.clone(),
                snippet: spec
                    .description
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                guidelines: Vec::new(),
            })
            .collect();
        build_system_prompt(&SystemPromptOptions {
            cwd: self.config.workspace.to_string_lossy().into_owned(),
            selected_tools,
            extra_tools,
            append_system_prompt: self.config.append_system_prompt.clone(),
            context_files: self.config.context_files.clone(),
            custom_prompt: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_model(
        &self,
        system_prompt: &str,
        messages: &[PiMessage],
        specs: &[PiToolSpec],
        thinking: Thinking,
        session_id_override: Option<&str>,
        cache_retention: CacheRetention,
        events: &AgentEventPublisher,
    ) -> Result<PiModelResponse> {
        let model_call_index = self.model_calls.fetch_add(1, Ordering::AcqRel);
        let model = self.model_name();
        let max_tokens = self
            .config
            .max_output_tokens
            .unwrap_or_else(|| default_max_output_tokens(model));
        match self.provider_kind() {
            ProviderKind::Anthropic => {
                let sender = self
                    .config
                    .anthropic_sender
                    .as_ref()
                    .or(self.config.sender.as_ref())
                    .ok_or_else(|| {
                        NanocodeError::InvalidRequest(
                            "Pi backend requires an HTTP sender for Anthropic models".into(),
                        )
                    })?;
                let endpoint = self.config.anthropic.as_ref().ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "Pi backend requires an Anthropic endpoint for Claude models (set ANTHROPIC_API_KEY or configure providers.claude)".into(),
                    )
                })?;
                let opts = anthropic::AnthropicRequestOptions {
                    headless: self.config.headless,
                    cache_retention,
                };
                let request = if cache_retention == CacheRetention::None {
                    anthropic::build_request_uncached(
                        model,
                        system_prompt,
                        messages,
                        specs,
                        thinking,
                        max_tokens,
                        endpoint.subscription,
                        opts,
                    )
                } else {
                    anthropic::build_request_with_options(
                        model,
                        system_prompt,
                        messages,
                        specs,
                        thinking,
                        max_tokens,
                        endpoint.subscription,
                        opts,
                    )
                };
                let res = anthropic::run_stream_call(
                    sender.as_ref(),
                    endpoint,
                    &request,
                    specs,
                    model_call_index,
                    events,
                )
                .await;
                if cache_retention != CacheRetention::None {
                    let now_ms = nanocode_platform::unix_millis();
                    self.last_request_unix_ms.store(now_ms, Ordering::Release);
                    let _ = self
                        .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::CacheState {
                            cache_one_hour: cache_retention == CacheRetention::Long,
                            cache_retention: Some(cache_retention),
                            last_request_unix_ms: now_ms,
                        })))
                        .await;
                }
                res
            }
            ProviderKind::OpenAi => {
                let sender = self.config.sender.as_ref().ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "Pi backend requires an HTTP sender for OpenAI models".into(),
                    )
                })?;
                let endpoint = self.config.openai.as_ref().ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "Pi backend requires an OpenAI endpoint for GPT models (set OPENAI_API_KEY or configure providers.codex)".into(),
                    )
                })?;
                let wire_session_id = if cache_retention == CacheRetention::None {
                    ""
                } else {
                    session_id_override.unwrap_or(&self.config.session_id)
                };
                let body = openai::build_request_body_with_retention(
                    endpoint,
                    openai::OpenAiRequestOptions {
                        model,
                        session_id: wire_session_id,
                        thinking,
                        max_output_tokens: Some(max_tokens),
                    },
                    system_prompt,
                    messages,
                    specs,
                    cache_retention,
                );
                let res = openai::run_stream_call(
                    sender.as_ref(),
                    endpoint,
                    wire_session_id,
                    &body,
                    model_call_index,
                    events,
                )
                .await;
                if cache_retention != CacheRetention::None {
                    let now_ms = nanocode_platform::unix_millis();
                    self.last_request_unix_ms.store(now_ms, Ordering::Release);
                    let _ = self
                        .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::CacheState {
                            cache_one_hour: cache_retention == CacheRetention::Long,
                            cache_retention: Some(cache_retention),
                            last_request_unix_ms: now_ms,
                        })))
                        .await;
                }
                res
            }
            ProviderKind::Google => {
                let sender = self
                    .config
                    .google_sender
                    .as_ref()
                    .or(self.config.sender.as_ref())
                    .ok_or_else(|| {
                        NanocodeError::InvalidRequest(
                            "Pi backend requires an HTTP sender for Google models".into(),
                        )
                    })?;
                let endpoint = self.config.google.as_ref().ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "Pi backend requires a Google endpoint for Gemini models (set GEMINI_API_KEY or configure google)".into(),
                    )
                })?;
                let mut body = google::build_request_body(
                    google::GoogleRequestOptions {
                        model,
                        thinking,
                        max_output_tokens: max_tokens,
                    },
                    system_prompt,
                    messages,
                    specs,
                );
                google::attach_session_id(&mut body, endpoint, &self.config.session_id);
                let round = usize::try_from(self.google_round_seq.fetch_add(1, Ordering::AcqRel))
                    .unwrap_or(0)
                    .max(messages.len())
                    + 1;
                google::run_stream_round_call(
                    sender.as_ref(),
                    endpoint,
                    model,
                    &body,
                    round,
                    model_call_index,
                    events,
                )
                .await
            }
        }
    }

    async fn compact_messages(
        &self,
        messages: &mut Vec<PiMessage>,
        events: &AgentEventPublisher,
    ) -> Result<()> {
        let Some(plan) = plan_compaction_split(messages, DEFAULT_KEEP_RECENT_TOKENS) else {
            return Ok(());
        };
        let split_idx = plan.split_idx;
        let history_end = plan.turn_start_idx.unwrap_or(split_idx);
        let history_msgs = &messages[plan.history_start..history_end];
        let turn_prefix_msgs = plan
            .turn_start_idx
            .map(|start| &messages[start..split_idx])
            .unwrap_or(&[]);

        let summary_body = if let Some(turn_start) = plan.turn_start_idx {
            let history_text = if history_msgs.is_empty() {
                plan.previous_summary
                    .clone()
                    .unwrap_or_else(|| "No prior history.".to_owned())
            } else {
                let transcript = serialize_messages_for_summary(history_msgs);
                let prompt = build_compaction_prompt(&transcript, plan.previous_summary.as_deref());
                let resp = self
                    .call_model(
                        SUMMARIZATION_SYSTEM_PROMPT,
                        &[PiMessage::user_text(prompt)],
                        &[],
                        Thinking::Low,
                        None,
                        CacheRetention::None,
                        events,
                    )
                    .await?;
                validate_compaction_response(&resp, "Summarization")?
            };
            let prefix_transcript =
                serialize_messages_for_summary(&messages[turn_start..split_idx]);
            let prefix_prompt = build_turn_prefix_prompt(&prefix_transcript);
            let prefix_resp = self
                .call_model(
                    SUMMARIZATION_SYSTEM_PROMPT,
                    &[PiMessage::user_text(prefix_prompt)],
                    &[],
                    Thinking::Low,
                    None,
                    CacheRetention::None,
                    events,
                )
                .await?;
            let prefix_text =
                validate_compaction_response(&prefix_resp, "Turn prefix summarization")?;
            format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{prefix_text}")
        } else {
            let transcript = serialize_messages_for_summary(history_msgs);
            let prompt = build_compaction_prompt(&transcript, plan.previous_summary.as_deref());
            let resp = self
                .call_model(
                    SUMMARIZATION_SYSTEM_PROMPT,
                    &[PiMessage::user_text(prompt)],
                    &[],
                    Thinking::Low,
                    None,
                    CacheRetention::None,
                    events,
                )
                .await?;
            validate_compaction_response(&resp, "Summarization")?
        };

        let mut summarized_msgs = Vec::with_capacity(history_msgs.len() + turn_prefix_msgs.len());
        summarized_msgs.extend_from_slice(history_msgs);
        summarized_msgs.extend_from_slice(turn_prefix_msgs);
        let file_ops = extract_file_ops(&summarized_msgs, plan.previous_summary.as_deref());
        let summary_text = format!("{summary_body}{}", format_file_ops_xml(&file_ops));

        let mut compacted = Vec::with_capacity(messages.len() - split_idx + 1);
        compacted.push(PiMessage::user_text(format!(
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n{summary_text}\n</summary>"
        )));
        compacted.extend_from_slice(&messages[split_idx..]);
        *messages = compacted;
        Ok(())
    }

    async fn persist_checkpoint(&self) -> Result<()> {
        let Some(durable) = &self.config.durable else {
            return Ok(());
        };
        let payload = self.build_checkpoint_payload();
        let encoded = EncodedPayload::encode(&payload.to_value()).map_err(agent_error)?;
        durable
            .commit_checkpoint(encoded)
            .await
            .map_err(agent_error)
    }

    async fn commit_pi_fact(&self, fact: OwnedFact<PiDecision>) -> Option<u64> {
        let log = self.config.fact_log.as_ref()?;
        let current = self.folded.update(|opt| opt.take()).unwrap_or_default();
        match commit_fact(log.as_ref(), current, fact.clone()).await {
            Ok((updated, seq)) => {
                self.folded.set(Some(updated));
                Some(seq)
            }
            Err(StoreError::NotCommitted(_)) => {
                let refolded = fold_facts::<PiFold>(log.as_ref()).await.ok()?;
                match commit_fact(log.as_ref(), refolded, fact).await {
                    Ok((updated, seq)) => {
                        self.folded.set(Some(updated));
                        Some(seq)
                    }
                    Err(_) => None,
                }
            }
            Err(_) => None,
        }
    }

    async fn commit_standalone_pi_decision(&self, decision: PiDecision) {
        if self.busy.load(Ordering::Acquire) {
            let _ = self
                .commit_pi_fact(Fact::Decision(Decision::Backend(decision)))
                .await;
            return;
        }
        let Ok(null_input) = serde_json::value::RawValue::from_string("null".to_owned()) else {
            return;
        };
        let Ok(null_meta) = serde_json::value::RawValue::from_string("null".to_owned()) else {
            return;
        };
        let Ok(null_result) = serde_json::value::RawValue::from_string("null".to_owned()) else {
            return;
        };
        let turn = format!("idle-{}", nanocode_platform::uuid_v7());
        let _ = self
            .commit_pi_fact(Fact::Input(nanocode_durability::facts::Input {
                turn: turn.clone(),
                kind: nanocode_durability::facts::InputKind::Harness,
                value: null_input,
                metadata: null_meta,
                hand: None,
                first: None,
                session_id: None,
                item_id: None,
            }))
            .await;
        let Some(seq) = self
            .commit_pi_fact(Fact::Decision(Decision::Backend(decision)))
            .await
        else {
            return;
        };
        let _ = self
            .commit_pi_fact(Fact::Marker(nanocode_durability::facts::Marker::Status {
                turn,
                status: nanocode_durability::facts::TurnStatus::Finished {
                    last: seq,
                    outcome: nanocode_durability::facts::Outcome::Completed,
                    result: null_result,
                    cost_usd: None,
                },
            }))
            .await;
    }

    async fn commit_compaction(
        &self,
        turn: &str,
        active_turn: Option<String>,
        messages: &[PiMessage],
    ) {
        if self.config.fact_log.is_none() {
            return;
        }
        let has_template = self
            .folded
            .read(|opt| opt.as_ref().map(|folded| folded.state().has_template()))
            .unwrap_or(false);
        if !has_template {
            let pinned = (*self.pinned_template.get()).clone().unwrap_or_default();
            let _ = self
                .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::Template(
                    pinned,
                ))))
                .await;
        }
        let Ok(raw) = serde_json::value::to_raw_value(&PiCompacted {
            messages: messages.to_vec(),
        }) else {
            return;
        };
        let _ = self
            .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::Compacting {
                active_turn,
            })))
            .await;
        let _ = self
            .commit_pi_fact(Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: raw,
                content: None,
                duration_ns: None,
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            }))
            .await;
    }

    async fn refold_for_turn(
        &self,
        request_id: Option<&str>,
    ) -> (bool, Vec<crate::types::PiToolCall>, Option<String>) {
        let Some(log) = self.config.fact_log.as_ref() else {
            return (false, Vec::new(), None);
        };
        if let Ok(folded) = fold_facts::<PiFold>(log.as_ref()).await {
            self.folded.set(Some(folded));
        }
        self.folded.read(|opt| {
            let Some(folded) = opt.as_ref() else {
                return (false, Vec::new(), None);
            };
            if !folded.state().messages.is_empty() {
                self.messages.set(folded.state().messages.clone());
            }
            if let Some(req_id) = request_id
                && folded.state().active_turn.as_deref() == Some(req_id)
            {
                let pending = folded.state().pending_tool_calls();
                let tail = if pending.is_empty() {
                    folded.state().completed_tail_text()
                } else {
                    None
                };
                return (true, pending, tail);
            }
            (false, Vec::new(), None)
        })
    }

    async fn close_cancelled_calls(
        &self,
        messages: &mut Vec<PiMessage>,
        calls: &[crate::types::PiToolCall],
        durable: bool,
    ) {
        let content = vec![PiContent::Text {
            text: "Tool call cancelled before completion.".to_owned(),
        }];
        for call in calls {
            if durable
                && let Ok(output_raw) = serde_json::value::to_raw_value(&json!({
                    "tool_name": call.name,
                    "content": content,
                    "is_error": true,
                    "success": false,
                }))
            {
                let _ = self
                    .commit_pi_fact(Fact::EffectResult(EffectResult {
                        call_id: call.id.clone(),
                        output: output_raw,
                        duration_ns: Some(0),
                        status: Some("failed".to_owned()),
                        tool: Some(call.name.clone()),
                        structured_result: None,
                    }))
                    .await;
            }
            messages.push(PiMessage::ToolResult {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: content.clone(),
                is_error: true,
            });
        }
        self.messages.set(messages.clone());
    }

    async fn run_turn(
        self: Arc<Self>,
        prompt: BackendPrompt,
        cancel: Arc<Signal>,
    ) -> Result<TurnResult> {
        let turn_num = self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let turn_id = format!("pi-turn-{turn_num}");
        self.model_calls.store(0, Ordering::Release);
        let started = nanocode_platform::now();
        let events = prompt.events.clone();
        let provider = self.provider_kind();

        let request_id_str = prompt.request_id.clone().unwrap_or_default();
        let (resuming_turn, resumed_pending_calls, resumed_completed_text) =
            self.refold_for_turn(prompt.request_id.as_deref()).await;

        if cancel.is_fired() || self.life() != OPEN {
            if resuming_turn && self.life() == OPEN {
                let mut messages = (*self.messages.get()).clone();
                if !resumed_pending_calls.is_empty() {
                    self.close_cancelled_calls(&mut messages, &resumed_pending_calls, true)
                        .await;
                }
                let _ = self
                    .commit_pi_fact(Fact::Decision(Decision::Backend(
                        PiDecision::TurnFinished {
                            request_id: request_id_str,
                        },
                    )))
                    .await;
                self.messages.set(messages);
                let _ = self.persist_checkpoint().await;
            }
            self.active.set(None);
            self.busy.store(false, Ordering::Release);
            let elapsed_ns =
                u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX);
            emit_event(
                &events,
                AgentEventKind::RunError,
                json!({ "message": NanocodeError::TurnCancelled.to_string() }),
            );
            emit_event(
                &events,
                AgentEventKind::RunFailed,
                json!({
                    "status": "cancelled",
                    "model": self.model_name(),
                    "transport": provider.transport_label(),
                    "orchestration": FAMILY,
                    "duration_ns": elapsed_ns,
                }),
            );
            return Err(NanocodeError::TurnCancelled);
        }

        let accepted_turn_id = events.turn_id().unwrap_or(events.request_id()).to_owned();
        let mut steer_index: u64 = 0;
        if !resuming_turn {
            emit_event(
                &events,
                AgentEventKind::InputAccepted,
                json!({
                    "session_id": self.config.session_id,
                    "turn_id": accepted_turn_id,
                    "item_id": format!("{accepted_turn_id}:prompt"),
                    "kind": "prompt",
                    "request_id": prompt.request_id,
                    "input": prompt.prompt.instruction,
                }),
            );
            for (id, steer) in &prompt.carried_steers {
                self.steer_accepted(&events, &accepted_turn_id, steer_index, Some(id), steer);
                steer_index += 1;
            }
        }
        emit_event(
            &events,
            AgentEventKind::RunStarted,
            run_started_payload(self.model_name(), provider, self.thinking()),
        );

        let mut messages = (*self.messages.get()).clone();
        if !resuming_turn {
            let prompt_content = prompt_to_contents(&prompt.prompt);
            let steer_contents: Vec<Vec<PiContent>> = prompt
                .carried_steers
                .iter()
                .map(|(_, steer_prompt)| prompt_to_contents(steer_prompt))
                .collect();
            messages.push(PiMessage::User {
                content: prompt_content.clone(),
            });
            for content in &steer_contents {
                messages.push(PiMessage::User {
                    content: content.clone(),
                });
            }
            self.messages.set(messages.clone());
            let _ = self
                .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::TurnStarted {
                    request_id: request_id_str.clone(),
                    prompt: prompt_content,
                    steers: steer_contents,
                })))
                .await;
        }

        let context_window = effective_auto_compact_window(
            *self.auto_compact.get(),
            self.config.context_window,
            default_context_window(self.model_name()),
            provider,
        );

        let mut last_input_tokens = self.last_input_tokens.load(Ordering::Acquire);
        let mut last_est_tokens = self.last_est_tokens.load(Ordering::Acquire);
        let mut empty_recovered = false;
        let mut incomplete_nudged = false;
        let mut total_usage = PiUsage::default();
        let mut final_message = String::new();
        let mut outcome: Result<TurnResult> = Err(NanocodeError::InvalidRequest(format!(
            "Pi turn reached maximum tool rounds ({MAX_ROUNDS_PER_TURN}) without completing"
        )));
        let mut output_continuations: u32 = 0;
        let mut overflow_recoveries: u32 = 0;
        let mut last_tool_error: Option<String> = None;
        let mut consecutive_tool_errors: usize = 0;

        if resuming_turn && let Some(text) = resumed_completed_text {
            final_message = text;
            let turn_usage = total_usage.to_turn_usage(None);
            outcome = Ok(TurnResult {
                request_id: prompt.request_id.clone(),
                turn_id: Some(turn_id.clone()),
                final_message: final_message.clone(),
                usage: Some(turn_usage),
                boundary: None,
            });
            let _ = self
                .commit_pi_fact(Fact::Decision(Decision::Backend(
                    PiDecision::TurnFinished {
                        request_id: request_id_str.clone(),
                    },
                )))
                .await;
        }

        let mut tool_routes = std::collections::HashMap::new();
        let mut preflight_error: Option<NanocodeError> = None;
        let mut preflight_failed = false;
        if outcome.is_err() {
            match collect_tool_specs(&self.config.runtime, &self.config.session_id) {
                Ok((_, routes)) => tool_routes = routes,
                Err(error) => preflight_error = Some(error),
            }
        }

        if resuming_turn && !resumed_pending_calls.is_empty() {
            if let Some(error) = preflight_error.take() {
                outcome = Err(error);
                preflight_failed = true;
            } else {
                let mut cancelled_at: Option<usize> = None;
                for (idx, call) in resumed_pending_calls.iter().enumerate() {
                    if cancel.is_fired() || self.life() != OPEN {
                        outcome = Err(NanocodeError::TurnCancelled);
                        cancelled_at = Some(idx);
                        break;
                    }
                    emit_event(
                        &events,
                        AgentEventKind::ToolCall,
                        json!({
                            "call_id": call.id,
                            "tool": call.name,
                            "arguments": call.arguments,
                        }),
                    );
                    let tool_started = nanocode_platform::now();
                    let (result_content, is_error) = if let Some(unparsed) = call
                        .arguments
                        .get(crate::types::UNPARSED_TOOL_ARGUMENTS_KEY)
                    {
                        let err_msg = unparsed
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("invalid JSON arguments");
                        (
                            vec![PiContent::Text {
                                text: format!(
                                    "Malformed JSON arguments for tool '{}': {err_msg}. Retry with valid JSON object arguments.",
                                    call.name
                                ),
                            }],
                            true,
                        )
                    } else {
                        let ctx = ToolContext::new(
                            self.model_name(),
                            &self.config.session_id,
                            &call.id,
                            &[],
                            0,
                        )
                        .with_turn_id(Some(&turn_id))
                        .with_root_session_id(Some(&self.config.lineage.root_session_id));
                        let route = tool_routes
                            .get(&call.name)
                            .copied()
                            .unwrap_or(ToolRoute::Direct);
                        let tool_fut = execute_routed_tool(
                            &self.config.runtime,
                            route,
                            &call.name,
                            &call.arguments,
                            ctx,
                        );
                        let cancel_tool = cancel.wait();
                        match select(Box::pin(tool_fut), Box::pin(cancel_tool)).await {
                            Either::Left((Ok(result), _)) => result,
                            Either::Left((Err(error), _)) => {
                                (vec![PiContent::Text { text: error }], true)
                            }
                            Either::Right(((), _)) => {
                                outcome = Err(NanocodeError::TurnCancelled);
                                cancelled_at = Some(idx);
                                break;
                            }
                        }
                    };
                    let tool_duration_ns =
                        u64::try_from(nanocode_platform::elapsed(tool_started).as_nanos())
                            .unwrap_or(u64::MAX);
                    emit_event(
                        &events,
                        AgentEventKind::ToolResult,
                        json!({
                            "call_id": call.id,
                            "tool": call.name,
                            "status": if is_error { "failed" } else { "completed" },
                            "duration_ns": tool_duration_ns,
                        }),
                    );
                    if let Ok(output_raw) = serde_json::value::to_raw_value(&json!({
                        "tool_name": call.name,
                        "content": result_content,
                        "is_error": is_error,
                        "success": !is_error,
                    })) {
                        let _ = self
                            .commit_pi_fact(Fact::EffectResult(EffectResult {
                                call_id: call.id.clone(),
                                output: output_raw,
                                duration_ns: Some(tool_duration_ns),
                                status: Some(
                                    if is_error { "failed" } else { "completed" }.to_owned(),
                                ),
                                tool: Some(call.name.clone()),
                                structured_result: None,
                            }))
                            .await;
                    }
                    messages.push(PiMessage::ToolResult {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: result_content,
                        is_error,
                    });
                    self.messages.set(messages.clone());
                }
                if let Some(from_idx) = cancelled_at {
                    self.close_cancelled_calls(
                        &mut messages,
                        &resumed_pending_calls[from_idx..],
                        self.life() == OPEN,
                    )
                    .await;
                }
            }
        }

        let skip_rounds = preflight_failed
            || outcome.is_ok()
            || matches!(outcome, Err(NanocodeError::TurnCancelled));
        for _round in 0..if skip_rounds { 0 } else { MAX_ROUNDS_PER_TURN } {
            if cancel.is_fired() || self.life() != OPEN {
                outcome = Err(NanocodeError::TurnCancelled);
                break;
            }
            let (live_specs, round_routes) = match preflight_error.take().map_or_else(
                || collect_tool_specs(&self.config.runtime, &self.config.session_id),
                Err,
            ) {
                Ok(collected) => collected,
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            };
            tool_routes = round_routes;
            let today = utc_date_ymd(nanocode_platform::unix_millis());
            let (system_prompt, specs, pinned_cache_key) = if crate::sim::mutated(
                crate::sim::Mutation::ResumeRebuildsPrefix,
            ) {
                (self.system_prompt(&live_specs), live_specs, None)
            } else if let Some(pinned) = (*self.pinned_template.get()).clone() {
                if !self.template_drift_checked.swap(true, Ordering::AcqRel) {
                    let live_prompt = self.system_prompt(&live_specs);
                    if live_prompt != pinned.system_prompt {
                        let notice = format!(
                            "<system-reminder>\n{}\n</system-reminder>",
                            template_drift_notice(&pinned.system_prompt, &live_prompt)
                        );
                        let content = vec![PiContent::Text { text: notice }];
                        messages.push(PiMessage::User {
                            content: content.clone(),
                        });
                        self.messages.set(messages.clone());
                        let _ = self
                            .commit_pi_fact(Fact::Decision(Decision::Backend(
                                PiDecision::UserMessage { content },
                            )))
                            .await;
                    }
                }
                let prev_date = (*self.last_announced_date.get()).clone();
                let date_ref = prev_date.as_deref().or(pinned.date.as_deref());
                if date_ref.is_some_and(|date| date != today) {
                    self.last_announced_date.set(Some(today.clone()));
                    let notice = format!(
                        "<system-reminder>\nCurrent UTC date is now {today}.\n</system-reminder>"
                    );
                    let content = vec![PiContent::Text { text: notice }];
                    messages.push(PiMessage::User {
                        content: content.clone(),
                    });
                    self.messages.set(messages.clone());
                    let _ = self
                        .commit_pi_fact(Fact::Decision(Decision::Backend(
                            PiDecision::UserMessage { content },
                        )))
                        .await;
                }
                (pinned.system_prompt, pinned.tools, pinned.prompt_cache_key)
            } else {
                let live_prompt = self.system_prompt(&live_specs);
                let pinned = PiPinnedTemplate {
                    system_prompt: live_prompt.clone(),
                    tools: live_specs.clone(),
                    provider: Some(provider),
                    prompt_cache_key: Some(self.config.session_id.clone()),
                    date: Some(today.clone()),
                };
                self.pinned_template.set(Some(pinned.clone()));
                self.last_announced_date.set(Some(today));
                self.template_drift_checked.store(true, Ordering::Release);
                let _ = self
                    .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::Template(
                        pinned,
                    ))))
                    .await;
                (
                    live_prompt,
                    live_specs,
                    Some(self.config.session_id.clone()),
                )
            };

            let pending_steers = (*self.steers.set(Vec::new())).clone();
            for steer in pending_steers {
                self.steer_accepted(
                    &events,
                    &accepted_turn_id,
                    steer_index,
                    steer.id.as_deref(),
                    &steer.prompt,
                );
                steer_index += 1;
                let content = prompt_to_contents(&steer.prompt);
                messages.push(PiMessage::User {
                    content: content.clone(),
                });
                let _ = self
                    .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::UserMessage {
                        content,
                    })))
                    .await;
            }

            if let Some(reminders) = &self.deadline
                && let Some(notice) = reminders.notice()
            {
                let reminder = format!("<system-reminder>\n{notice}\n</system-reminder>");
                emit_event(
                    &events,
                    AgentEventKind::ContextNotice,
                    json!({
                        "role": "user",
                        "text": &reminder,
                    }),
                );
                let content = vec![PiContent::Text { text: reminder }];
                messages.push(PiMessage::User {
                    content: content.clone(),
                });
                self.messages.set(messages.clone());
                let _ = self
                    .commit_pi_fact(Fact::Decision(Decision::Backend(PiDecision::UserMessage {
                        content,
                    })))
                    .await;
            }

            let mut est_now = estimate_messages_tokens(&messages);
            let est_tokens = calibrated_tokens(est_now, last_input_tokens, last_est_tokens);
            if context_window > DEFAULT_RESERVE_TOKENS
                && est_tokens > context_window.saturating_sub(DEFAULT_RESERVE_TOKENS)
            {
                let _ = self.compact_messages(&mut messages, &events).await;
                let after_est = estimate_messages_tokens(&messages);
                if after_est < est_now {
                    est_now = after_est;
                    last_input_tokens = 0;
                    last_est_tokens = 0;
                    self.last_input_tokens.store(0, Ordering::Release);
                    self.last_est_tokens.store(0, Ordering::Release);
                    self.messages.set(messages.clone());
                    self.commit_compaction(
                        &request_id_str,
                        Some(request_id_str.clone()),
                        &messages,
                    )
                    .await;
                }
            }

            let thinking = self.thinking();
            let model_started = nanocode_platform::now();
            let model_result = {
                let model_fut = self.call_model(
                    &system_prompt,
                    &messages,
                    &specs,
                    thinking,
                    pinned_cache_key.as_deref(),
                    self.cache_retention,
                    &events,
                );
                let cancel_fut = cancel.wait();
                match select(Box::pin(model_fut), Box::pin(cancel_fut)).await {
                    Either::Left((res, _)) => res,
                    Either::Right(((), _)) => Err(NanocodeError::TurnCancelled),
                }
            };
            let mut response = match model_result {
                Ok(resp) => resp,
                Err(error) => {
                    if is_context_window_exceeded_error(&error)
                        && overflow_recoveries < MAX_OVERFLOW_COMPACTION_RECOVERIES
                    {
                        overflow_recoveries += 1;
                        let before_est = estimate_messages_tokens(&messages);
                        if self.compact_messages(&mut messages, &events).await.is_ok()
                            && estimate_messages_tokens(&messages) < before_est
                        {
                            last_input_tokens = 0;
                            last_est_tokens = 0;
                            self.last_input_tokens.store(0, Ordering::Release);
                            self.last_est_tokens.store(0, Ordering::Release);
                            self.messages.set(messages.clone());
                            self.commit_compaction(
                                &request_id_str,
                                Some(request_id_str.clone()),
                                &messages,
                            )
                            .await;
                            continue;
                        }
                    }
                    outcome = Err(error);
                    break;
                }
            };
            let model_duration_ns =
                u64::try_from(nanocode_platform::elapsed(model_started).as_nanos())
                    .unwrap_or(u64::MAX);
            if response.reported_model.is_none() {
                response.reported_model = Some(self.model_name().to_owned());
            }
            if response.provider.is_none() {
                response.provider = Some(provider);
            }

            total_usage.accumulate(&response.usage);

            let stop_lower = response.stop_reason.as_deref().map(str::to_ascii_lowercase);
            let tool_calls = response.tool_calls();
            let text = response.text();
            let has_visible_content = !text.trim().is_empty() || !tool_calls.is_empty();

            if matches!(stop_lower.as_deref(), Some("refusal")) {
                outcome = Err(NanocodeError::InvalidRequest(if text.trim().is_empty() {
                    "Pi model refused the request".into()
                } else {
                    format!("Pi model refused the request: {}", text.trim())
                }));
                break;
            }

            let model_out_seq = match serde_json::value::to_raw_value(&response) {
                Ok(raw) => {
                    self.commit_pi_fact(Fact::ModelOut(ModelOut {
                        turn: request_id_str.clone(),
                        response: raw,
                        content: None,
                        duration_ns: Some(model_duration_ns),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                        replayed: false,
                    }))
                    .await
                }
                Err(_) => None,
            };

            let is_output_truncated = matches!(
                stop_lower.as_deref(),
                Some("maxtokens" | "max_tokens" | "incomplete")
            );
            let preserve_reasoning_cut =
                is_output_truncated && has_preservable_reasoning(&response.content, provider);
            if !response.content.is_empty() && (has_visible_content || preserve_reasoning_cut) {
                messages.push(PiMessage::Assistant {
                    content: response.content.clone(),
                    model: response.reported_model.clone(),
                    provider: Some(provider),
                });
                self.messages.set(messages.clone());
                let _ = self.persist_checkpoint().await;
            }

            let reported_context = response.usage.context_tokens();
            if reported_context > 0 {
                last_input_tokens = reported_context;
                last_est_tokens = estimate_messages_tokens(&messages);
                self.last_input_tokens
                    .store(last_input_tokens, Ordering::Release);
                self.last_est_tokens
                    .store(last_est_tokens, Ordering::Release);
            }

            if tool_calls.is_empty() {
                if matches!(stop_lower.as_deref(), Some("pauseturn" | "pause_turn")) {
                    continue;
                }
                if matches!(
                    stop_lower.as_deref(),
                    Some("maxtokens" | "max_tokens" | "incomplete")
                ) {
                    if output_continuations < MAX_OUTPUT_CONTINUATIONS {
                        output_continuations += 1;
                        let nudge = vec![PiContent::Text {
                            text: OUTPUT_CONTINUATION_PROMPT.to_owned(),
                        }];
                        messages.push(PiMessage::User {
                            content: nudge.clone(),
                        });
                        self.messages.set(messages.clone());
                        let _ = self
                            .commit_pi_fact(Fact::Decision(Decision::Backend(
                                PiDecision::UserMessage { content: nudge },
                            )))
                            .await;
                        continue;
                    }
                    outcome = Err(NanocodeError::InvalidRequest(format!(
                        "Pi model output truncated before completion (stop_reason={})",
                        response.stop_reason.as_deref().unwrap_or("unknown")
                    )));
                    break;
                }
                if !self.steers.get().is_empty() {
                    continue;
                }
                if let Some(recovery_prompt) =
                    turn_recovery_prompt(&text, &mut empty_recovered, &mut incomplete_nudged)
                {
                    let nudge = vec![PiContent::Text {
                        text: recovery_prompt.to_owned(),
                    }];
                    messages.push(PiMessage::User {
                        content: nudge.clone(),
                    });
                    self.messages.set(messages.clone());
                    let _ = self
                        .commit_pi_fact(Fact::Decision(Decision::Backend(
                            PiDecision::UserMessage { content: nudge },
                        )))
                        .await;
                    continue;
                }
                if text.trim().is_empty() {
                    outcome = Err(NanocodeError::InvalidRequest(
                        "Pi model returned an empty response with no tool calls".into(),
                    ));
                    break;
                }
                final_message = text;
                let turn_usage = total_usage.to_turn_usage(None);
                outcome = Ok(TurnResult {
                    request_id: prompt.request_id.clone(),
                    turn_id: Some(turn_id.clone()),
                    final_message: final_message.clone(),
                    usage: Some(turn_usage),
                    boundary: None,
                });
                break;
            }

            output_continuations = 0;

            let mut cancelled_at: Option<usize> = None;
            let mut round_all_errors = true;
            let mut round_error_sig = String::new();
            let mut extract_block_idx: u32 = 0;
            let batches = tool_call_batches(&tool_calls, &tool_routes, &self.config.runtime);
            for batch in batches {
                if cancel.is_fired() || self.life() != OPEN {
                    outcome = Err(NanocodeError::TurnCancelled);
                    cancelled_at = Some(batch.start);
                    break;
                }

                for idx in batch.clone() {
                    let call = &tool_calls[idx];
                    let is_extractable_tool = specs.iter().any(|spec| spec.name == call.name)
                        || crate::tools::HAND_TOOLS.contains(&call.name.as_str());
                    if is_extractable_tool {
                        if let Some(seq) = model_out_seq {
                            let _ = self
                                .commit_pi_fact(Fact::Intent(Intent {
                                    turn: prompt.request_id.clone(),
                                    call_id: call.id.clone(),
                                    tool: call.name.clone(),
                                    target: IntentTarget::ToolUse(BlockRef {
                                        model_out: seq,
                                        block: extract_block_idx,
                                    }),
                                    cell: false,
                                }))
                                .await;
                        }
                        extract_block_idx = extract_block_idx.saturating_add(1);
                    }

                    emit_event(
                        &events,
                        AgentEventKind::ToolCall,
                        json!({
                            "call_id": call.id,
                            "tool": call.name,
                            "arguments": call.arguments,
                        }),
                    );
                }

                let model_name = self.model_name();
                let session_id = &self.config.session_id;
                let root_session_id = &self.config.lineage.root_session_id;
                let runtime = &self.config.runtime;
                let batch_results = join_in_order(batch.clone().map(|idx| {
                    let call = &tool_calls[idx];
                    let route = tool_routes
                        .get(&call.name)
                        .copied()
                        .unwrap_or(ToolRoute::Direct);
                    let cancel = Arc::clone(&cancel);
                    let turn_id = turn_id.as_str();
                    async move {
                        let tool_started = nanocode_platform::now();
                        let outcome = if let Some(unparsed) = call
                            .arguments
                            .get(crate::types::UNPARSED_TOOL_ARGUMENTS_KEY)
                        {
                            let err_msg = unparsed
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("invalid JSON arguments");
                            Some((
                                vec![PiContent::Text {
                                    text: format!(
                                        "Malformed JSON arguments for tool '{}': {err_msg}. Retry with valid JSON object arguments.",
                                        call.name
                                    ),
                                }],
                                true,
                            ))
                        } else {
                            let ctx = ToolContext::new(model_name, session_id, &call.id, &[], 0)
                                .with_turn_id(Some(turn_id))
                                .with_root_session_id(Some(root_session_id));
                            let tool_fut = execute_routed_tool(
                                runtime,
                                route,
                                &call.name,
                                &call.arguments,
                                ctx,
                            );
                            let cancel_tool = cancel.wait();
                            match select(Box::pin(tool_fut), Box::pin(cancel_tool)).await {
                                Either::Left((Ok(result), _)) => Some(result),
                                Either::Left((Err(error), _)) => {
                                    Some((vec![PiContent::Text { text: error }], true))
                                }
                                Either::Right(((), _)) => None,
                            }
                        };
                        let tool_duration_ns =
                            u64::try_from(nanocode_platform::elapsed(tool_started).as_nanos())
                                .unwrap_or(u64::MAX);
                        outcome.map(|(content, is_error)| (content, is_error, tool_duration_ns))
                    }
                }))
                .await;

                let mut batch_cancelled = false;
                for (idx, result) in batch.clone().zip(batch_results) {
                    let call = &tool_calls[idx];
                    let Some((result_content, is_error, tool_duration_ns)) = result else {
                        batch_cancelled = true;
                        outcome = Err(NanocodeError::TurnCancelled);
                        let cancelled_content = vec![PiContent::Text {
                            text: "Tool call cancelled before completion.".to_owned(),
                        }];
                        if self.life() == OPEN
                            && let Ok(output_raw) = serde_json::value::to_raw_value(&json!({
                                "tool_name": call.name,
                                "content": cancelled_content,
                                "is_error": true,
                                "success": false,
                            }))
                        {
                            let _ = self
                                .commit_pi_fact(Fact::EffectResult(EffectResult {
                                    call_id: call.id.clone(),
                                    output: output_raw,
                                    duration_ns: Some(0),
                                    status: Some("failed".to_owned()),
                                    tool: Some(call.name.clone()),
                                    structured_result: None,
                                }))
                                .await;
                        }
                        messages.push(PiMessage::ToolResult {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            content: cancelled_content,
                            is_error: true,
                        });
                        continue;
                    };

                    emit_event(
                        &events,
                        AgentEventKind::ToolResult,
                        json!({
                            "call_id": call.id,
                            "tool": call.name,
                            "status": if is_error { "failed" } else { "completed" },
                            "duration_ns": tool_duration_ns,
                        }),
                    );

                    if is_error {
                        let preview = result_content
                            .iter()
                            .filter_map(|block| match block {
                                PiContent::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .next()
                            .unwrap_or_default();
                        let cut = preview.floor_char_boundary(preview.len().min(160));
                        if !round_error_sig.is_empty() {
                            round_error_sig.push('|');
                        }
                        round_error_sig.push_str(&call.name);
                        round_error_sig.push(':');
                        round_error_sig.push_str(&preview[..cut]);
                    } else {
                        round_all_errors = false;
                    }
                    if let Ok(output_raw) = serde_json::value::to_raw_value(&json!({
                        "tool_name": call.name,
                        "content": result_content,
                        "is_error": is_error,
                        "success": !is_error,
                    })) {
                        let _ = self
                            .commit_pi_fact(Fact::EffectResult(EffectResult {
                                call_id: call.id.clone(),
                                output: output_raw,
                                duration_ns: Some(tool_duration_ns),
                                status: Some(
                                    if is_error { "failed" } else { "completed" }.to_owned(),
                                ),
                                tool: Some(call.name.clone()),
                                structured_result: None,
                            }))
                            .await;
                    }
                    messages.push(PiMessage::ToolResult {
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: result_content,
                        is_error,
                    });
                }
                self.messages.set(messages.clone());
                if batch_cancelled {
                    cancelled_at = Some(batch.end);
                    break;
                }
            }
            let _ = self.persist_checkpoint().await;

            if cancelled_at.is_none() {
                if round_all_errors && !round_error_sig.is_empty() {
                    if last_tool_error.as_deref() == Some(round_error_sig.as_str()) {
                        consecutive_tool_errors += 1;
                    } else {
                        last_tool_error = Some(round_error_sig);
                        consecutive_tool_errors = 1;
                    }
                    if consecutive_tool_errors >= MAX_CONSECUTIVE_IDENTICAL_TOOL_ERRORS {
                        outcome = Err(NanocodeError::InvalidRequest(format!(
                            "Pi aborted after {consecutive_tool_errors} consecutive identical tool errors: {}",
                            last_tool_error.as_deref().unwrap_or_default()
                        )));
                        break;
                    }
                } else {
                    last_tool_error = None;
                    consecutive_tool_errors = 0;
                }
            }

            if let Some(from_idx) = cancelled_at {
                self.close_cancelled_calls(
                    &mut messages,
                    &tool_calls[from_idx..],
                    self.life() == OPEN,
                )
                .await;
                break;
            }
        }

        if outcome.is_ok()
            || (matches!(outcome, Err(NanocodeError::TurnCancelled))
                && cancel.is_fired()
                && self.life() == OPEN)
        {
            let _ = self
                .commit_pi_fact(Fact::Decision(Decision::Backend(
                    PiDecision::TurnFinished {
                        request_id: request_id_str.clone(),
                    },
                )))
                .await;
        }
        self.messages.set(messages);
        let _ = self.persist_checkpoint().await;
        self.active.set(None);
        self.busy.store(false, Ordering::Release);

        let elapsed_ns =
            u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX);
        match &outcome {
            Ok(_) => {
                emit_event(
                    &events,
                    AgentEventKind::RunCompleted,
                    json!({
                        "status": "completed",
                        "model": self.model_name(),
                        "transport": provider.transport_label(),
                        "orchestration": FAMILY,
                        "duration_ns": elapsed_ns,
                        "final_message": final_message,
                    }),
                );
            }
            Err(error) => {
                emit_event(
                    &events,
                    AgentEventKind::RunError,
                    json!({ "message": error.to_string() }),
                );
                emit_event(
                    &events,
                    AgentEventKind::RunFailed,
                    json!({
                        "status": match error {
                            NanocodeError::TurnCancelled | NanocodeError::TurnStopped => "cancelled",
                            _ => "failed",
                        },
                        "model": self.model_name(),
                        "transport": provider.transport_label(),
                        "orchestration": FAMILY,
                        "duration_ns": elapsed_ns,
                    }),
                );
            }
        }

        outcome
    }

    fn start_turn(self: Arc<Self>, prompt: BackendPrompt) -> Result<BackendTurn> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        if prompt.cancel_on_admission
            && crate::sim::mutated(crate::sim::Mutation::CancelAdmissionCorruptsState)
        {
            return Ok(BackendTurn {
                request_id: prompt.request_id,
                result: Box::pin(async { Err(NanocodeError::TurnCancelled) }),
            });
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            if prompt.cancel_on_admission {
                let events = prompt.events;
                let model = self.model_name().to_owned();
                let transport = self.provider_kind().transport_label();
                return Ok(BackendTurn {
                    request_id: prompt.request_id,
                    result: Box::pin(async move {
                        emit_event(
                            &events,
                            AgentEventKind::RunError,
                            json!({ "message": NanocodeError::TurnCancelled.to_string() }),
                        );
                        emit_event(
                            &events,
                            AgentEventKind::RunFailed,
                            json!({
                                "status": "cancelled",
                                "model": model,
                                "transport": transport,
                                "orchestration": FAMILY,
                                "duration_ns": 0_u64,
                            }),
                        );
                        Err(NanocodeError::TurnCancelled)
                    }),
                });
            }
            return Err(NanocodeError::InvalidRequest(
                "another Pi turn is already running".into(),
            ));
        }
        let cancel = Arc::new(Signal::new());
        if prompt.cancel_on_admission {
            cancel.fire();
        }
        self.active.set(Some(ActiveTurn {
            key: prompt.key.0,
            cancel: Arc::clone(&cancel),
        }));
        let request_id = prompt.request_id.clone();
        let fut = self.run_turn(prompt, cancel);
        Ok(BackendTurn {
            request_id,
            result: Box::pin(fut),
        })
    }
}

fn spawned(turn: BackendTurn) -> BackendTurn {
    let BackendTurn { request_id, result } = turn;
    let (finished, outcome) = nanocode_sync::oneshot::channel();
    nanocode_platform::spawn(async move {
        let _ = finished.send(result.await);
    });
    BackendTurn {
        request_id,
        result: Box::pin(async move { outcome.await.unwrap_or(Err(NanocodeError::AgentStopped)) }),
    }
}

impl LifecycleBackend for Driver {
    fn harness_family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::NONE;
        caps.checkpoint = true;
        caps.compaction = true;
        caps.resume = self.inner.config.durable.is_some();
        caps.steering = true;
        caps.identified_steering = true;
        caps.developer_messages = true;
        caps.thinking = Mutability::BetweenTurns;
        caps
    }

    fn persistence(&self) -> Option<Persistence> {
        self.inner
            .config
            .durable
            .as_ref()
            .map(|_| Persistence::durable(self.inner.config.session_id.clone()))
    }

    fn submit(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.start_turn(prompt).map(spawned) })
    }

    fn route(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if inner.life() != OPEN {
                return Err(NanocodeError::AgentStopped);
            }
            if inner.busy.load(Ordering::Acquire)
                && (*inner.active.get())
                    .as_ref()
                    .is_some_and(|active| !active.cancel.is_fired())
            {
                let mut list = (*inner.steers.get()).clone();
                list.push(PendingSteer {
                    id: prompt.request_id,
                    prompt: prompt.prompt,
                });
                inner.steers.set(list);
                return Ok(BackendPromptRoute::Steered);
            }
            let begun = prompt.begun.clone();
            let turn = inner.start_turn(prompt)?;
            if let Some(begun) = begun {
                begun().await?;
            }
            Ok(BackendPromptRoute::Started(spawned(turn)))
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if !(*inner.active.get())
                .as_ref()
                .is_some_and(|active| active.key == key.0 && !active.cancel.is_fired())
            {
                return Err(NanocodeError::TurnNotSteerable);
            }
            let mut list = (*inner.steers.get()).clone();
            list.push(PendingSteer { id: None, prompt });
            inner.steers.set(list);
            Ok(())
        })
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if !(*inner.active.get())
                .as_ref()
                .is_some_and(|active| active.key == key.0 && !active.cancel.is_fired())
            {
                return Err(NanocodeError::TurnNotSteerable);
            }
            let mut list = (*inner.steers.get()).clone();
            list.push(PendingSteer {
                id: Some(id),
                prompt,
            });
            inner.steers.set(list);
            Ok(())
        })
    }

    fn withdraw_steer(&self, _key: BackendTurnKey, id: String) -> BackendFuture<Result<bool>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let mut list = (*inner.steers.get()).clone();
            let before = list.len();
            list.retain(|entry| entry.id.as_deref() != Some(id.as_str()));
            let removed = list.len() != before;
            inner.steers.set(list);
            Ok(removed)
        })
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if let Some(active) = (*inner.active.get()).as_ref()
                && active.key == key.0
            {
                active.cancel.fire();
            }
            Ok(())
        })
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if let Some(active) = (*inner.active.get()).as_ref() {
                active.cancel.fire();
            }
            Ok(())
        })
    }

    fn set_harness_model(&self, model: ModelSelection) -> BackendFuture<Result<()>> {
        let same = model == self.inner.config.model;
        Box::pin(async move {
            if same {
                Ok(())
            } else {
                Err(NanocodeError::InvalidRequest(
                    "the model is fixed for this Pi session; start a new session to change models"
                        .into(),
                ))
            }
        })
    }

    fn set_thinking(&self, thinking: Thinking) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.thinking.set(thinking);
            inner
                .commit_standalone_pi_decision(PiDecision::Settings { thinking })
                .await;
            let _ = inner.persist_checkpoint().await;
            Ok(())
        })
    }

    fn set_fast_mode(&self, _enabled: bool) -> BackendFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_auto_compact_token_limit(&self, limit: Option<u64>) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.auto_compact.set(limit);
            Ok(())
        })
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let (events, _) = AgentEventPublisher::channel(inner.config.session_id.clone());
            let mut msgs = (*inner.messages.get()).clone();
            inner.compact_messages(&mut msgs, &events).await?;
            inner.messages.set(msgs.clone());
            inner.last_input_tokens.store(0, Ordering::Release);
            inner.last_est_tokens.store(0, Ordering::Release);
            inner.commit_compaction("", None, &msgs).await;
            inner.persist_checkpoint().await
        })
    }

    fn side_question(&self, _question: String) -> BackendFuture<Result<SideAnswer>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "side_question",
            })
        })
    }

    fn transcript(&self) -> BackendFuture<Result<Vec<PromptMessage>>> {
        let msgs = (*self.inner.messages.get()).clone();
        Box::pin(async move { Ok(prompt_messages(&msgs)) })
    }

    fn append_developer_message(&self, text: String) -> BackendFuture<Result<AgentSessionContext>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let content = vec![PiContent::Text { text }];
            let mut msgs = (*inner.messages.get()).clone();
            msgs.push(PiMessage::User {
                content: content.clone(),
            });
            inner.messages.set(msgs);
            if !crate::sim::mutated(crate::sim::Mutation::ResumeDropsDeveloperMessage) {
                inner
                    .commit_standalone_pi_decision(PiDecision::UserMessage { content })
                    .await;
            }
            inner.persist_checkpoint().await?;
            Ok(AgentSessionContext::from_backend(
                inner.config.workspace.to_string_lossy().into_owned(),
                Vec::new(),
            ))
        })
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        let workspace = self.inner.config.workspace.to_string_lossy().into_owned();
        Box::pin(async move { Ok(AgentSessionContext::from_backend(workspace, Vec::new())) })
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        let cp = self.inner.checkpoint();
        Box::pin(async move { Ok(cp) })
    }

    fn spawn(&self, options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let handle = self.inner.config.handle.clone();
        Box::pin(async move { handle.spawn_with(options).await })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let handle = self.inner.config.handle.clone();
        Box::pin(async move { handle.fork(request).await })
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.persist_checkpoint().await })
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.life.store(CLOSING, Ordering::Release);
            if let Some(active) = (*inner.active.get()).as_ref() {
                active.cancel.fire();
            }
            let _ = inner.persist_checkpoint().await;
            inner.life.store(STOPPED, Ordering::Release);
            Ok(())
        })
    }

    fn is_stopped(&self) -> bool {
        self.inner.life() == STOPPED
    }
}

#[must_use]
pub fn decode_checkpoint_messages(checkpoint: &SessionCheckpoint) -> Vec<PiMessage> {
    checkpoint
        .payload()
        .decode::<Value>()
        .ok()
        .map(|val| decode_messages(&val))
        .unwrap_or_default()
}

fn utc_date_ymd(unix_ms: u64) -> String {
    let days = (unix_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

fn template_drift_notice(pinned: &str, live: &str) -> String {
    let pinned_lines: Vec<&str> = pinned.lines().collect();
    let live_lines: Vec<&str> = live.lines().collect();
    let common = pinned_lines
        .iter()
        .zip(live_lines.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let delta = live_lines[common..].join("\n");
    let trimmed = delta.trim();
    if trimmed.is_empty() {
        "Session context updated; preserving original cached system prefix.".to_owned()
    } else {
        format!("Updated session context (preserving cached system prefix):\n{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_tokens_uses_reported_input_plus_delta_and_falls_back_to_est() {
        assert_eq!(calibrated_tokens(5_000, 0, 0), 5_000);
        assert_eq!(calibrated_tokens(12_000, 45_000, 10_000), 47_000);
        assert_eq!(calibrated_tokens(8_000, 45_000, 10_000), 45_000);

        let usage = PiUsage {
            input_tokens: 10_000,
            cached_input_tokens: 80_000,
            cache_write_input_tokens: 5_000,
            output_tokens: 4_000,
            reasoning_output_tokens: 1_000,
        };
        assert_eq!(usage_input_tokens(&usage), 95_000);
    }

    #[test]
    fn effective_auto_compact_window_matches_upstream_window() {
        assert_eq!(
            effective_auto_compact_window(None, None, 1_000_000, ProviderKind::Anthropic),
            1_000_000
        );
        assert_eq!(
            effective_auto_compact_window(None, Some(500_000), 1_000_000, ProviderKind::Anthropic),
            500_000
        );
        assert_eq!(
            effective_auto_compact_window(None, Some(200_000), 1_000_000, ProviderKind::Anthropic),
            200_000
        );
        assert_eq!(
            effective_auto_compact_window(Some(250_000), None, 1_000_000, ProviderKind::Anthropic),
            250_000
        );
        assert_eq!(
            effective_auto_compact_window(None, None, 400_000, ProviderKind::OpenAi),
            400_000
        );
    }

    #[test]
    fn turn_recovery_handles_empty_and_incomplete_turns_once_each() {
        let mut empty_recovered = false;
        let mut incomplete_nudged = false;

        assert_eq!(
            turn_recovery_prompt("   \n\t ", &mut empty_recovered, &mut incomplete_nudged),
            Some(EMPTY_TURN_RECOVERY_PROMPT)
        );
        assert!(empty_recovered);
        assert!(!incomplete_nudged);
        assert_eq!(
            turn_recovery_prompt("", &mut empty_recovered, &mut incomplete_nudged),
            None
        );

        assert_eq!(
            turn_recovery_prompt(
                "I updated the parser, but I haven't verified the tests yet.",
                &mut empty_recovered,
                &mut incomplete_nudged
            ),
            Some(INCOMPLETE_TURN_NUDGE_PROMPT)
        );
        assert!(incomplete_nudged);
        assert_eq!(
            turn_recovery_prompt(
                "I haven't verified the tests yet.",
                &mut empty_recovered,
                &mut incomplete_nudged
            ),
            None
        );

        let mut fresh_empty = false;
        let mut fresh_incomplete = false;
        assert_eq!(
            turn_recovery_prompt(
                "Updated openai.rs and verified all checks pass.",
                &mut fresh_empty,
                &mut fresh_incomplete
            ),
            None
        );
    }

    struct StaticRemoteHost {
        pinned_session: String,
        state: std::sync::Mutex<std::result::Result<Vec<ToolDefinition>, String>>,
    }

    impl nanocode_tool_host::embedded::CodeModeHost for StaticRemoteHost {
        fn requires_hand(&self, session_id: &str) -> bool {
            session_id == self.pinned_session
        }

        fn tool_definitions(
            &self,
            session_id: &str,
        ) -> std::result::Result<Vec<ToolDefinition>, nanocode_tool_host::embedded::CodeModeHostError>
        {
            if session_id != self.pinned_session {
                return Ok(Vec::new());
            }
            self.state
                .lock()
                .unwrap()
                .clone()
                .map_err(nanocode_tool_host::embedded::CodeModeHostError::new)
        }

        fn execute<'a>(
            &'a self,
            _source: &'a str,
            _context: ToolContext<'a>,
        ) -> nanocode_tool_host::embedded::HostFuture<
            'a,
            std::result::Result<
                nanocode_tool_host::embedded::CodeModeExecution,
                nanocode_tool_host::embedded::CodeModeHostError,
            >,
        > {
            Box::pin(async {
                Err(nanocode_tool_host::embedded::CodeModeHostError::new(
                    "unused",
                ))
            })
        }
    }

    #[test]
    fn collect_tool_specs_rejects_disconnected_or_empty_pinned_hand_and_recovers_on_reconnect() {
        use nanocode_tool_host::{ToolExposure, Tools};

        let host = Arc::new(StaticRemoteHost {
            pinned_session: "sess-pi".to_owned(),
            state: std::sync::Mutex::new(Err(
                "hand `sandbox` selected for this session is not connected; nothing was dispatched"
                    .to_owned(),
            )),
        });
        let selected =
            Tools::builder()
                .code_mode_host(
                    Arc::clone(&host) as Arc<dyn nanocode_tool_host::embedded::CodeModeHost>
                )
                .exposure(ToolExposure::DirectOnly)
                .build()
                .expect("build tools");
        let runtime =
            ToolRuntime::new_with_tools(std::path::PathBuf::from("/"), Vec::new(), &selected);

        // 1. Disconnected pinned hand must fail immediately instead of returning empty specs.
        let err = collect_tool_specs(&runtime, "sess-pi")
            .err()
            .expect("disconnected hand must fail");
        assert!(
            err.to_string()
                .contains("hand `sandbox` selected for this session is not connected"),
            "unexpected error: {err}"
        );

        // 2. Connected pinned hand exposing zero tools must also fail in DirectOnly mode.
        *host.state.lock().unwrap() = Ok(Vec::new());
        let err = collect_tool_specs(&runtime, "sess-pi")
            .err()
            .expect("empty tool catalog must fail");
        assert!(
            err.to_string().contains("exposes no callable tools"),
            "unexpected error: {err}"
        );

        // 3. Reconnecting with standard pi hand tools immediately exposes read/bash/edit/write.
        *host.state.lock().unwrap() = Ok(["read", "bash", "edit", "write"]
            .into_iter()
            .map(|name| {
                ToolDefinition::function(
                    name,
                    format!("{name} tool"),
                    serde_json::json!({"type": "object", "properties": {}}),
                )
            })
            .collect());
        let (specs, routes) = collect_tool_specs(&runtime, "sess-pi")
            .ok()
            .expect("reconnected hand must expose tools");
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, vec!["read", "bash", "edit", "write"]);
        assert_eq!(routes.len(), 4);

        // 4. Local/unpinned session (no pinned hand) still permits empty tool specs.
        let (local_specs, _) = collect_tool_specs(&runtime, "sess-local")
            .ok()
            .expect("unpinned session may have no tools");
        assert!(local_specs.is_empty());
    }

    #[test]
    fn compaction_split_works_on_single_turn_tool_histories_without_orphaning_results() {
        let mut messages = vec![PiMessage::user_text("Solve this long repo task".to_owned())];
        for i in 0..30 {
            messages.push(PiMessage::Assistant {
                content: vec![PiContent::ToolCall {
                    id: format!("call_{i}"),
                    name: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": format!("step {i}") }),
                }],
                model: Some("claude-opus-5-5".to_owned()),
                provider: Some(ProviderKind::Anthropic),
            });
            messages.push(PiMessage::ToolResult {
                tool_call_id: format!("call_{i}"),
                tool_name: "bash".to_owned(),
                content: vec![PiContent::Text {
                    text: "x".repeat(16_000),
                }],
                is_error: false,
            });
        }
        // Before fix, single-turn history had only messages[0] as User, so split_idx==0 and compaction was dead code.
        let split = find_compaction_split_index(&messages, DEFAULT_KEEP_RECENT_TOKENS)
            .expect("single-turn history must find a valid split point");
        assert!(split > 0 && split < messages.len());
        assert!(
            matches!(
                messages[split],
                PiMessage::Assistant { .. } | PiMessage::User { .. }
            ),
            "split must never orphan a ToolResult"
        );
        // Oversized trailing tool result must still compact earlier rounds.
        let big_split = find_compaction_split_index(&messages, 100)
            .expect("oversized tail must still split before latest assistant");
        assert_eq!(big_split, messages.len() - 2);
        assert!(matches!(messages[big_split], PiMessage::Assistant { .. }));
    }

    #[test]
    fn context_window_exceeded_detector_and_reasoning_preservation_work() {
        assert!(is_context_window_exceeded_error(
            &NanocodeError::InvalidRequest("OpenAI HTTP 400: context_length_exceeded".to_owned())
        ));
        assert!(is_context_window_exceeded_error(
            &NanocodeError::InvalidRequest(
                "Anthropic HTTP 400: prompt is too long: 210000 tokens > 200000 maximum".to_owned()
            )
        ));
        assert!(!is_context_window_exceeded_error(
            &NanocodeError::InvalidRequest("invalid tool schema".to_owned())
        ));
        let openai_reasoning = vec![PiContent::ReasoningItem {
            item: serde_json::json!({ "type": "reasoning", "encrypted_content": "enc_abc" }),
        }];
        assert!(has_preservable_reasoning(
            &openai_reasoning,
            ProviderKind::OpenAi
        ));
        assert!(!has_preservable_reasoning(
            &openai_reasoning,
            ProviderKind::Anthropic
        ));
        let anth_unsigned = vec![PiContent::Thinking {
            thinking: "thought".to_owned(),
            signature: None,
        }];
        assert!(!has_preservable_reasoning(
            &anth_unsigned,
            ProviderKind::Anthropic
        ));
        let anth_signed = vec![PiContent::Thinking {
            thinking: "thought".to_owned(),
            signature: Some("sig_1".to_owned()),
        }];
        assert!(has_preservable_reasoning(
            &anth_signed,
            ProviderKind::Anthropic
        ));
    }

    #[test]
    fn effort_matrix_run_started_payload_reports_effort_for_all_models_and_levels() {
        let models = [
            ("gpt-6.2-astra", ProviderKind::OpenAi, "standard"),
            ("gpt-6.2-sol", ProviderKind::OpenAi, "standard"),
            ("claude-opus-5-5", ProviderKind::Anthropic, "adaptive"),
            ("claude-sonnet-5-5", ProviderKind::Anthropic, "adaptive"),
            ("claude-fable-5-2", ProviderKind::Anthropic, "adaptive"),
        ];
        let levels = [
            (Thinking::Medium, "medium"),
            (Thinking::High, "high"),
            (Thinking::Xhigh, "xhigh"),
        ];
        for (model, provider, expected_mode) in models {
            for (thinking, expected_effort) in levels {
                let payload = run_started_payload(model, provider, thinking);
                assert_eq!(payload["model"], model);
                assert_eq!(payload["effort"], expected_effort);
                assert_eq!(payload["reasoning_mode"], expected_mode);
                assert_eq!(payload["transport"], provider.transport_label());
                assert_eq!(payload["orchestration"], FAMILY);
            }
        }
    }
}
