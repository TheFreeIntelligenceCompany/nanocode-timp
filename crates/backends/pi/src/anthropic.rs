use crate::types::{CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolSpec, PiUsage};
use nanocode_agent_core::events::{AgentEventKind, AgentEventPublisher};
use nanocode_agent_core::{NanocodeError, Result, Thinking};
use nanocode_http::Method;
use nanocode_http::header::{HeaderMap, HeaderName, HeaderValue};
use nanocode_http::layer::retry;
use nanocode_http::layer::{Request, RequestBody, Sender};
use nanocode_sync::StreamExt;
use nanocode_types::events::EventPayload;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub const DEFAULT_ANTHROPIC_BETAS: &str = "fine-grained-tool-streaming-2025-05-14,interleaved-thinking-2025-05-14,context-management-2025-06-27,thinking-token-count-2026-05-13,effort-2025-11-24,prompt-caching-scope-2026-01-05";
pub const SUBSCRIPTION_ANTHROPIC_BETAS: &str = "claude-code-20250219,oauth-2025-04-20,fine-grained-tool-streaming-2025-05-14,interleaved-thinking-2025-05-14,context-management-2025-06-27,thinking-token-count-2026-05-13,effort-2025-11-24,prompt-caching-scope-2026-01-05";
const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.341 (external, cli)";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnthropicRequestOptions {
    pub headless: bool,
    pub cache_retention: CacheRetention,
}

fn cache_control_value(retention: CacheRetention) -> Option<Value> {
    match retention {
        CacheRetention::None => None,
        CacheRetention::Short => {
            if crate::sim::mutated(crate::sim::Mutation::ShortRetentionEmitsLongCache) {
                Some(json!({ "type": "ephemeral", "ttl": "1h" }))
            } else {
                Some(json!({ "type": "ephemeral" }))
            }
        }
        CacheRetention::Long => Some(json!({ "type": "ephemeral", "ttl": "1h" })),
    }
}
const MAX_RETRIES: u32 = 6;
const RETRY_BASE_MS: u64 = 500;
const RETRY_CAP_MS: u64 = 30_000;

#[derive(Clone, PartialEq, Eq)]
pub struct AnthropicEndpoint {
    pub base_url: String,
    pub api_key: Option<String>,
    pub subscription: bool,
}

impl std::fmt::Debug for AnthropicEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicEndpoint")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("subscription", &self.subscription)
            .finish()
    }
}

impl Default for AnthropicEndpoint {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_ANTHROPIC_BASE_URL.to_owned(),
            api_key: None,
            subscription: false,
        }
    }
}

impl AnthropicEndpoint {
    #[must_use]
    pub fn messages_url(&self) -> String {
        let trimmed = self.base_url.trim_end_matches('/');
        if trimmed.contains("/v1/messages") {
            trimmed.to_owned()
        } else if self.subscription {
            format!("{trimmed}/v1/messages?beta=true")
        } else {
            format!("{trimmed}/v1/messages")
        }
    }
}

#[must_use]
pub fn to_claude_code_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "read" => "Read".to_owned(),
        "write" => "Write".to_owned(),
        "edit" => "Edit".to_owned(),
        "bash" => "Bash".to_owned(),
        "grep" => "Grep".to_owned(),
        "glob" => "Glob".to_owned(),
        "askuserquestion" => "AskUserQuestion".to_owned(),
        "webfetch" => "WebFetch".to_owned(),
        "websearch" => "WebSearch".to_owned(),
        _ => name.to_owned(),
    }
}

#[must_use]
pub fn from_claude_code_name(name: &str, tools: &[PiToolSpec]) -> String {
    let lower = name.to_ascii_lowercase();
    if let Some(found) = tools
        .iter()
        .find(|tool| tool.name.to_ascii_lowercase() == lower)
    {
        return found.name.clone();
    }
    name.to_owned()
}

fn normalize_tool_call_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if sanitized.is_empty() {
        "tool_call".to_owned()
    } else {
        sanitized
    }
}

pub fn supports_adaptive_thinking(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("opus-4-6")
        || lower.contains("opus-4.6")
        || lower.contains("sonnet-4-6")
        || lower.contains("sonnet-4.6")
        || lower.contains("opus-4-7")
        || lower.contains("opus-4.7")
        || lower.contains("opus-5")
        || lower.contains("sonnet-5")
        || lower.contains("fable-5")
        || lower.contains("mythos-5")
        || lower.contains("haiku-5")
}

pub fn supports_xhigh_effort(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("opus-4-7")
        || lower.contains("opus-4.7")
        || lower.contains("opus-5")
        || lower.contains("sonnet-5")
        || lower.contains("fable-5")
        || lower.contains("mythos-5")
        || lower.contains("haiku-5")
}

fn supports_reasoning(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    if supports_adaptive_thinking(&lower) {
        return true;
    }
    if lower.contains("haiku-4-5")
        || lower.contains("haiku-4.5")
        || lower.contains("claude-3-5")
        || lower.contains("claude-3.5")
        || lower.contains("claude-3-haiku")
        || lower.contains("claude-3-opus")
        || lower.contains("claude-3-sonnet")
    {
        return false;
    }
    lower.contains("claude-3-7")
        || lower.contains("claude-3.7")
        || lower.contains("sonnet-4")
        || lower.contains("opus-4")
}

fn map_effort(model: &str, thinking: Thinking) -> Option<&'static str> {
    match thinking {
        Thinking::None => None,
        Thinking::Low => Some("low"),
        Thinking::Medium => Some("medium"),
        Thinking::High => Some("high"),
        Thinking::Xhigh => {
            if supports_xhigh_effort(model) {
                Some("xhigh")
            } else {
                Some("high")
            }
        }
        Thinking::Max | Thinking::Ultra | Thinking::Persistent => Some("max"),
    }
}

fn budget_tokens_for_thinking(thinking: Thinking, max_tokens: u32) -> Option<u32> {
    let raw = match thinking {
        Thinking::None => return None,
        Thinking::Low => 4_096,
        Thinking::Medium => 10_240,
        Thinking::High => 16_384,
        Thinking::Xhigh | Thinking::Max | Thinking::Ultra | Thinking::Persistent => 32_768,
    };
    let cap = max_tokens.saturating_sub(1_024).max(1_024);
    Some(raw.min(cap))
}

#[must_use]
pub fn build_request(
    model: &str,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
    thinking: Thinking,
    max_tokens: u32,
    is_subscription: bool,
) -> Value {
    build_request_with_options(
        model,
        system_prompt,
        messages,
        tools,
        thinking,
        max_tokens,
        is_subscription,
        AnthropicRequestOptions::default(),
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_request_with_options(
    model: &str,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
    thinking: Thinking,
    max_tokens: u32,
    is_subscription: bool,
    options: AnthropicRequestOptions,
) -> Value {
    build_request_inner(
        model,
        system_prompt,
        messages,
        tools,
        thinking,
        max_tokens,
        is_subscription,
        options,
        true,
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_request_uncached(
    model: &str,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
    thinking: Thinking,
    max_tokens: u32,
    is_subscription: bool,
    options: AnthropicRequestOptions,
) -> Value {
    build_request_inner(
        model,
        system_prompt,
        messages,
        tools,
        thinking,
        max_tokens,
        is_subscription,
        options,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_request_inner(
    model: &str,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
    thinking: Thinking,
    max_tokens: u32,
    is_subscription: bool,
    options: AnthropicRequestOptions,
    cache_enabled: bool,
) -> Value {
    let cache_control = if cache_enabled {
        cache_control_value(options.cache_retention)
    } else {
        None
    };
    let mut system_blocks: Vec<Value> = Vec::new();
    if is_subscription {
        let mut block = json!({
            "type": "text",
            "text": CLAUDE_CODE_IDENTITY,
        });
        if let Some(control) = cache_control.as_ref()
            && let Some(obj) = block.as_object_mut()
        {
            obj.insert("cache_control".to_owned(), control.clone());
        }
        system_blocks.push(block);
    }
    if !system_prompt.is_empty() {
        let mut block = json!({
            "type": "text",
            "text": system_prompt,
        });
        if let Some(control) = cache_control.as_ref()
            && let Some(obj) = block.as_object_mut()
        {
            obj.insert("cache_control".to_owned(), control.clone());
        }
        system_blocks.push(block);
    }

    let mut api_tools: Vec<Value> = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let wire_name = if is_subscription {
            to_claude_code_name(&tool.name)
        } else {
            tool.name.clone()
        };
        let input_schema = if tool.parameters.is_object() {
            crate::types::canonicalize_json(tool.parameters.clone())
        } else {
            json!({ "type": "object", "properties": {} })
        };
        let mut entry = Map::new();
        entry.insert("name".to_owned(), Value::String(wire_name));
        entry.insert(
            "description".to_owned(),
            Value::String(tool.description.clone()),
        );
        entry.insert("input_schema".to_owned(), input_schema);
        if index + 1 == tools.len()
            && let Some(control) = cache_control.as_ref()
        {
            entry.insert("cache_control".to_owned(), control.clone());
        }
        api_tools.push(Value::Object(entry));
    }

    let mut wire_messages: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut idx = 0usize;
    while idx < messages.len() {
        match &messages[idx] {
            PiMessage::User { content } => {
                let blocks = convert_user_blocks(content);
                if !blocks.is_empty() {
                    if let Some((role, existing)) = wire_messages.last_mut()
                        && *role == "user"
                    {
                        existing.extend(blocks);
                    } else {
                        wire_messages.push(("user", blocks));
                    }
                }
                idx += 1;
            }
            PiMessage::Assistant { content, .. } => {
                let blocks = convert_assistant_blocks(content, is_subscription);
                if !blocks.is_empty() {
                    wire_messages.push(("assistant", blocks));
                }
                idx += 1;
            }
            PiMessage::ToolResult { .. } => {
                let mut result_blocks: Vec<Value> = Vec::new();
                while idx < messages.len() {
                    let PiMessage::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                        ..
                    } = &messages[idx]
                    else {
                        break;
                    };
                    let inner = convert_tool_result_content(content);
                    let mut block = Map::new();
                    block.insert("type".to_owned(), Value::String("tool_result".to_owned()));
                    block.insert(
                        "tool_use_id".to_owned(),
                        Value::String(normalize_tool_call_id(tool_call_id)),
                    );
                    block.insert("content".to_owned(), inner);
                    if *is_error {
                        block.insert("is_error".to_owned(), Value::Bool(true));
                    }
                    result_blocks.push(Value::Object(block));
                    idx += 1;
                }
                if !result_blocks.is_empty() {
                    if let Some((role, existing)) = wire_messages.last_mut()
                        && *role == "user"
                    {
                        existing.extend(result_blocks);
                    } else {
                        wire_messages.push(("user", result_blocks));
                    }
                }
            }
        }
    }

    if let Some(control) = cache_control
        && let Some((role, blocks)) = wire_messages.last_mut()
        && *role == "user"
        && let Some(obj) = blocks
            .iter_mut()
            .rev()
            .find(|block| {
                !matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("thinking" | "redacted_thinking")
                )
            })
            .and_then(Value::as_object_mut)
    {
        obj.insert("cache_control".to_owned(), control);
    }

    let rendered_messages: Vec<Value> = wire_messages
        .into_iter()
        .map(|(role, content)| {
            json!({
                "role": role,
                "content": content,
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert(
        "max_tokens".to_owned(),
        Value::Number(serde_json::Number::from(max_tokens)),
    );
    body.insert("stream".to_owned(), Value::Bool(true));
    if !system_blocks.is_empty() {
        body.insert("system".to_owned(), Value::Array(system_blocks));
    }
    body.insert("messages".to_owned(), Value::Array(rendered_messages));
    if !api_tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(api_tools));
    }
    if supports_adaptive_thinking(model) {
        match map_effort(model, thinking) {
            Some(effort) => {
                let display = if options.headless {
                    "omitted"
                } else {
                    "summarized"
                };
                body.insert(
                    "thinking".to_owned(),
                    json!({ "type": "adaptive", "display": display }),
                );
                body.insert("output_config".to_owned(), json!({ "effort": effort }));
                body.insert(
                    "context_management".to_owned(),
                    json!({
                        "edits": [{
                            "type": "clear_thinking_20251015",
                            "keep": "all",
                        }],
                    }),
                );
            }
            None => {
                body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
            }
        }
    } else if supports_reasoning(model) {
        if let Some(budget_tokens) = budget_tokens_for_thinking(thinking, max_tokens) {
            body.insert(
                "thinking".to_owned(),
                json!({
                    "type": "enabled",
                    "budget_tokens": budget_tokens,
                }),
            );
        } else {
            body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
        }
    }

    Value::Object(body)
}

fn convert_user_blocks(content: &[PiContent]) -> Vec<Value> {
    let mut blocks = Vec::new();
    for item in content {
        match item {
            PiContent::Text { text } => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            PiContent::Image { mime_type, data } => {
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": data,
                    }
                }));
            }
            _ => {}
        }
    }
    blocks
}

fn convert_assistant_blocks(content: &[PiContent], is_subscription: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    for item in content {
        match item {
            PiContent::Text { text } => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            PiContent::Thinking {
                thinking,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": sig,
                    }));
                }
            }
            PiContent::RedactedThinking { data } => {
                blocks.push(json!({
                    "type": "redacted_thinking",
                    "data": data,
                }));
            }
            PiContent::ToolCall {
                id,
                name,
                arguments,
            } => {
                let wire_name = if is_subscription {
                    to_claude_code_name(name)
                } else {
                    name.clone()
                };
                let input = if arguments.is_object() {
                    arguments.clone()
                } else {
                    json!({})
                };
                blocks.push(json!({
                    "type": "tool_use",
                    "id": normalize_tool_call_id(id),
                    "name": wire_name,
                    "input": input,
                }));
            }
            _ => {}
        }
    }
    blocks
}

fn convert_tool_result_content(content: &[PiContent]) -> Value {
    let has_image = content.iter().any(|c| matches!(c, PiContent::Image { .. }));
    if !has_image {
        let joined = content
            .iter()
            .filter_map(|c| match c {
                PiContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Value::String(joined);
    }
    let blocks: Vec<Value> = content
        .iter()
        .filter_map(|c| match c {
            PiContent::Text { text } => Some(json!({ "type": "text", "text": text })),
            PiContent::Image { mime_type, data } => Some(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime_type,
                    "data": data,
                }
            })),
            _ => None,
        })
        .collect();
    Value::Array(blocks)
}

#[derive(Default)]
struct SseDecoder {
    pending: Vec<u8>,
    data: String,
    has_data: bool,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&String::from_utf8_lossy(&line), &mut out);
        }
        out
    }

    fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned();
            self.line(line.trim_end_matches('\r'), &mut out);
        }
        self.line("", &mut out);
        out
    }

    fn line(&mut self, line: &str, out: &mut Vec<String>) {
        if line.is_empty() {
            if self.has_data {
                out.push(std::mem::take(&mut self.data));
                self.has_data = false;
            }
            return;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if self.has_data {
                self.data.push('\n');
            }
            self.data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            self.has_data = true;
        }
    }
}

enum InFlightBlock {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    RedactedThinking(String),
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
        initial: Value,
    },
    Other,
}

#[derive(Default)]
struct StreamAccumulator {
    model_call_index: u32,
    blocks: BTreeMap<usize, InFlightBlock>,
    usage: PiUsage,
    stop_reason: Option<String>,
    reported_model: Option<String>,
}

impl StreamAccumulator {
    fn handle_sse(
        &mut self,
        data: &str,
        tools: &[PiToolSpec],
        is_subscription: bool,
        events: &AgentEventPublisher,
    ) -> Result<()> {
        let model_call_index = self.model_call_index;
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return Ok(());
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Ok(());
        };
        match kind {
            "message_start" => {
                if let Some(message) = value.get("message") {
                    if let Some(model) = message.get("model").and_then(Value::as_str) {
                        self.reported_model = Some(model.to_owned());
                    }
                    if let Some(u) = message.get("usage") {
                        self.usage.input_tokens = u
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(self.usage.input_tokens);
                        self.usage.cached_input_tokens = u
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(self.usage.cached_input_tokens);
                        self.usage.cache_write_input_tokens = u
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(self.usage.cache_write_input_tokens);
                        self.usage.output_tokens = u
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(self.usage.output_tokens);
                    }
                }
            }
            "content_block_start" => {
                let index = value
                    .get("index")
                    .and_then(Value::as_u64)
                    .map_or(self.blocks.len(), |n| {
                        usize::try_from(n).unwrap_or(self.blocks.len())
                    });
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                let slot = match block_type {
                    "text" => {
                        let text = block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !text.is_empty() {
                            publish_json(
                                events,
                                AgentEventKind::AssistantDelta,
                                crate::types::delta_payload(model_call_index, &text),
                            );
                        }
                        InFlightBlock::Text(text)
                    }
                    "thinking" => {
                        let thinking = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let signature = block
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !thinking.is_empty() {
                            publish_json(
                                events,
                                AgentEventKind::ReasoningSummaryDelta,
                                crate::types::delta_payload(model_call_index, &thinking),
                            );
                        }
                        InFlightBlock::Thinking {
                            text: thinking,
                            signature,
                        }
                    }
                    "redacted_thinking" => {
                        let data = block
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        InFlightBlock::RedactedThinking(data)
                    }
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let resolved_name = if is_subscription {
                            from_claude_code_name(raw_name, tools)
                        } else {
                            raw_name.to_owned()
                        };
                        let initial = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        InFlightBlock::ToolUse {
                            id,
                            name: resolved_name,
                            partial_json: String::new(),
                            initial,
                        }
                    }
                    _ => InFlightBlock::Other,
                };
                self.blocks.insert(index, slot);
            }
            "content_block_delta" => {
                let Some(index) = value
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                else {
                    return Ok(());
                };
                let delta = value.get("delta").unwrap_or(&Value::Null);
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(slot) = self.blocks.get_mut(&index) {
                    match (slot, delta_type) {
                        (InFlightBlock::Text(buf), "text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    publish_json(
                                        events,
                                        AgentEventKind::AssistantDelta,
                                        crate::types::delta_payload(model_call_index, &text),
                                    );
                                }
                                buf.push_str(text);
                            }
                        }
                        (InFlightBlock::Thinking { text, .. }, "thinking_delta") => {
                            if let Some(chunk) = delta.get("thinking").and_then(Value::as_str) {
                                if !chunk.is_empty() {
                                    publish_json(
                                        events,
                                        AgentEventKind::ReasoningSummaryDelta,
                                        crate::types::delta_payload(model_call_index, &chunk),
                                    );
                                }
                                text.push_str(chunk);
                            }
                        }
                        (InFlightBlock::Thinking { signature, .. }, "signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                signature.push_str(sig);
                            }
                        }
                        (InFlightBlock::ToolUse { partial_json, .. }, "input_json_delta") => {
                            if let Some(chunk) = delta.get("partial_json").and_then(Value::as_str) {
                                partial_json.push_str(chunk);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(u) = value.get("usage") {
                    if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
                        self.usage.input_tokens = v;
                    }
                    if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
                        self.usage.cached_input_tokens = v;
                    }
                    if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
                        self.usage.cache_write_input_tokens = v;
                    }
                    if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
                        self.usage.output_tokens = v;
                    }
                }
            }
            "error" => {
                let err_kind = value
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                let err_msg = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or(trimmed);
                return Err(NanocodeError::InvalidRequest(format!(
                    "Pi Anthropic stream error ({err_kind}): {err_msg}"
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self) -> Result<PiModelResponse> {
        let mut content = Vec::with_capacity(self.blocks.len());
        for (_, slot) in self.blocks {
            match slot {
                InFlightBlock::Text(text) => {
                    content.push(PiContent::Text { text });
                }
                InFlightBlock::Thinking { text, signature } => {
                    content.push(PiContent::Thinking {
                        thinking: text,
                        signature: (!signature.is_empty()).then_some(signature),
                    });
                }
                InFlightBlock::RedactedThinking(data) => {
                    content.push(PiContent::RedactedThinking { data });
                }
                InFlightBlock::ToolUse {
                    id,
                    name,
                    partial_json,
                    initial,
                } => {
                    let arguments = if partial_json.trim().is_empty() {
                        initial
                    } else {
                        match serde_json::from_str::<Value>(&partial_json) {
                            Ok(Value::Object(map)) => Value::Object(map),
                            Ok(_) => crate::types::unparsed_tool_arguments(
                                &partial_json,
                                "tool input must be a JSON object",
                            ),
                            Err(error) => crate::types::unparsed_tool_arguments(
                                &partial_json,
                                &error.to_string(),
                            ),
                        }
                    };
                    content.push(PiContent::ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
                InFlightBlock::Other => {}
            }
        }

        if self.stop_reason.is_none() {
            return Err(NanocodeError::InvalidRequest(
                "Pi Anthropic stream ended without stop_reason".into(),
            ));
        }

        Ok(PiModelResponse {
            content,
            usage: self.usage,
            stop_reason: self.stop_reason,
            reported_model: self.reported_model,
            provider: Some(crate::types::ProviderKind::Anthropic),
        })
    }
}

fn publish_json(events: &AgentEventPublisher, kind: AgentEventKind, payload: Value) {
    if let Ok(encoded) = EventPayload::encode(&payload) {
        let _ = events.publish_next(kind, encoded);
    }
}

fn is_retryable_response(status: u16, body: &str) -> bool {
    retry::retryable_status_with_body(status, body)
}

fn retry_delay(attempt: u32, server_delay: Option<Duration>) -> Duration {
    let backoff = retry::jittered_backoff(RETRY_BASE_MS, attempt, RETRY_CAP_MS);
    server_delay.map_or(backoff, |delay| {
        delay.max(backoff).min(Duration::from_secs(60))
    })
}

pub async fn run_stream(
    sender: &dyn Sender,
    endpoint: &AnthropicEndpoint,
    body: &Value,
    tools: &[PiToolSpec],
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    run_stream_call(sender, endpoint, body, tools, 0, events).await
}

pub async fn run_stream_call(
    sender: &dyn Sender,
    endpoint: &AnthropicEndpoint,
    body: &Value,
    tools: &[PiToolSpec],
    model_call_index: u32,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    let url = endpoint.messages_url();
    let payload = serde_json::to_vec(body).map_err(|error| {
        NanocodeError::InvalidRequest(format!("serialize Anthropic body: {error}"))
    })?;

    let mut attempt = 0u32;
    loop {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("application/json"),
        );
        headers.insert(
            HeaderName::from_static("accept"),
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
        );
        headers.insert(
            HeaderName::from_static("anthropic-beta"),
            HeaderValue::from_static(if endpoint.subscription {
                SUBSCRIPTION_ANTHROPIC_BETAS
            } else {
                DEFAULT_ANTHROPIC_BETAS
            }),
        );
        if endpoint.subscription {
            headers.insert(
                HeaderName::from_static("user-agent"),
                HeaderValue::from_static(CLAUDE_CLI_USER_AGENT),
            );
            headers.insert(
                HeaderName::from_static("x-app"),
                HeaderValue::from_static("cli"),
            );
            headers.insert(
                HeaderName::from_static("anthropic-dangerous-direct-browser-access"),
                HeaderValue::from_static("true"),
            );
        }
        if let Some(api_key) = endpoint.api_key.as_deref().filter(|key| !key.is_empty()) {
            if endpoint.subscription || api_key.contains("sk-ant-oat") {
                if let Ok(val) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                    headers.insert(HeaderName::from_static("authorization"), val);
                }
            } else if let Ok(val) = HeaderValue::from_str(api_key) {
                headers.insert(HeaderName::from_static("x-api-key"), val);
            }
        }

        let request = Request {
            method: Method::POST,
            url: url.clone(),
            headers,
            body: RequestBody::from(payload.clone()),
        };

        let response = match sender.send(request).await {
            Ok(resp) => resp,
            Err(error) => {
                if attempt < MAX_RETRIES {
                    attempt += 1;
                    nanocode_platform::sleep(retry_delay(attempt, None)).await;
                    continue;
                }
                return Err(NanocodeError::InvalidRequest(format!(
                    "Pi Anthropic request failed: {error}"
                )));
            }
        };

        let status = response.status.as_u16();
        if status >= 400 {
            let server_delay = retry::retry_after(&response.headers);
            let should_retry = retry::should_retry(&response.headers);
            let mut err_bytes = Vec::new();
            let mut body_stream = response.body;
            while let Some(chunk) = body_stream.next().await {
                if let Ok(bytes) = chunk {
                    err_bytes.extend_from_slice(&bytes);
                }
            }
            let mut err_text = String::from_utf8_lossy(&err_bytes).into_owned();
            if let Some(secret) = endpoint.api_key.as_deref().filter(|s| !s.is_empty()) {
                err_text = err_text.replace(secret, "[REDACTED]");
            }
            let retryable =
                should_retry.unwrap_or_else(|| is_retryable_response(status, &err_text));
            if retryable && attempt < MAX_RETRIES {
                attempt += 1;
                nanocode_platform::sleep(retry_delay(attempt, server_delay)).await;
                continue;
            }
            return Err(NanocodeError::InvalidRequest(format!(
                "Pi Anthropic messages answered {status}: {}",
                err_text.chars().take(500).collect::<String>()
            )));
        }

        let mut decoder = SseDecoder::default();
        let mut body_stream = response.body;
        let mut state = StreamAccumulator {
            model_call_index,
            ..StreamAccumulator::default()
        };

        while let Some(chunk) = body_stream.next().await {
            let bytes = chunk.map_err(|error| {
                NanocodeError::InvalidRequest(format!("Pi Anthropic stream read failed: {error}"))
            })?;
            for data in decoder.push(&bytes) {
                state.handle_sse(&data, tools, endpoint.subscription, events)?;
            }
        }
        for data in decoder.finish() {
            state.handle_sse(&data, tools, endpoint.subscription, events)?;
        }

        return state.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_effort_matrix_emits_adaptive_thinking_and_output_config() {
        assert!(DEFAULT_ANTHROPIC_BETAS.contains("effort-2025-11-24"));
        assert!(SUBSCRIPTION_ANTHROPIC_BETAS.contains("effort-2025-11-24"));

        let models = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"];
        let levels = [
            (Thinking::Medium, "medium"),
            (Thinking::High, "high"),
            (Thinking::Xhigh, "xhigh"),
        ];
        let messages = vec![PiMessage::user_text("solve the task")];

        for model in models {
            for (thinking, expected) in levels {
                for is_subscription in [false, true] {
                    let body = build_request_with_options(
                        model,
                        "system",
                        &messages,
                        &[],
                        thinking,
                        16_384,
                        is_subscription,
                        AnthropicRequestOptions {
                            headless: true,
                            cache_retention: CacheRetention::Short,
                        },
                    );
                    assert_eq!(body["model"], model);
                    assert_eq!(body["output_config"]["effort"], expected);
                    assert_eq!(body["thinking"]["type"], "adaptive");
                    assert_eq!(body["thinking"]["display"], "omitted");
                    assert_eq!(
                        body["context_management"]["edits"][0]["type"],
                        "clear_thinking_20251015"
                    );
                }
            }
        }
    }
}
