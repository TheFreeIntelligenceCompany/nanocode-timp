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
use std::time::Duration;

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const MAX_RETRIES: u32 = 6;
const RETRY_BASE_MS: u64 = 500;
const RETRY_CAP_MS: u64 = 30_000;

#[derive(Clone, PartialEq, Eq)]
pub struct OpenAiEndpoint {
    pub base_url: String,
    pub api_key: Option<String>,
    pub subscription: bool,
    pub model_prefix: Option<String>,
}

impl std::fmt::Debug for OpenAiEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiEndpoint")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("subscription", &self.subscription)
            .field("model_prefix", &self.model_prefix)
            .finish()
    }
}

impl Default for OpenAiEndpoint {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OPENAI_BASE_URL.to_owned(),
            api_key: None,
            subscription: false,
            model_prefix: None,
        }
    }
}

impl OpenAiEndpoint {
    #[must_use]
    pub fn responses_url(&self) -> String {
        let trimmed = self.base_url.trim_end_matches('/');
        if trimmed.ends_with("/responses") {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/responses")
        }
    }

    #[must_use]
    pub fn wire_model(&self, model: &str) -> String {
        match self.model_prefix.as_deref() {
            Some(prefix) if !prefix.is_empty() && !model.starts_with(&format!("{prefix}/")) => {
                format!("{prefix}/{model}")
            }
            _ => model.to_owned(),
        }
    }
}

fn normalize_id_part(part: &str) -> String {
    let mut sanitized: String = part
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
    while sanitized.ends_with('_') {
        sanitized.pop();
    }
    if sanitized.is_empty() {
        "call".to_owned()
    } else {
        sanitized
    }
}

fn split_call_and_item_id(id: &str) -> (String, String) {
    if let Some((call_id, item_id)) = id.split_once('|') {
        let call = normalize_id_part(call_id);
        let mut item = normalize_id_part(item_id);
        if !item.starts_with("fc_") {
            item = normalize_id_part(&format!("fc_{item}"));
        }
        (call, item)
    } else {
        let call = normalize_id_part(id);
        let item = normalize_id_part(&format!("fc_{call}"));
        (call, item)
    }
}

fn is_gpt6_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());
    tail.starts_with("gpt-6") || tail.starts_with("gpt-daybreak")
}

fn supports_verbosity(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());
    tail.starts_with("gpt-5") || tail.starts_with("gpt-6") || tail.starts_with("gpt-daybreak")
}

fn image_detail_for_model(model: &str) -> &'static str {
    if is_gpt6_model(model) {
        "original"
    } else {
        "auto"
    }
}

const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;
const OPENAI_RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

fn supports_none_reasoning_effort(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let lower = lower.rsplit('/').next().unwrap_or(lower.as_str());
    lower.starts_with("gpt-6")
        || lower.starts_with("gpt-5.1")
        || lower.starts_with("gpt-5.2")
        || lower.starts_with("gpt-5.3")
        || lower.starts_with("gpt-5.4")
}

pub fn clamp_prompt_cache_key(session_id: &str) -> &str {
    if session_id.len() <= OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH {
        return session_id;
    }
    let mut end = OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH;
    while !session_id.is_char_boundary(end) {
        end -= 1;
    }
    &session_id[..end]
}

fn reasoning_effort(model: &str, thinking: Thinking) -> Option<&'static str> {
    match thinking {
        Thinking::None => supports_none_reasoning_effort(model).then_some("none"),
        Thinking::Low => Some("low"),
        Thinking::Medium => Some("medium"),
        Thinking::High => Some("high"),
        Thinking::Xhigh => Some("xhigh"),
        Thinking::Max => Some("max"),
        Thinking::Ultra => {
            let lower = model.to_ascii_lowercase();
            if lower.contains("gpt-6.3") || lower.contains("gpt-6.2") {
                Some("max")
            } else {
                Some("xhigh")
            }
        }
        Thinking::Persistent => Some(Thinking::Persistent.request_value()),
    }
}

fn supports_explicit_prompt_cache_mode(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());
    tail.starts_with("gpt-6") || tail.starts_with("gpt-5.6") || tail.starts_with("gpt-daybreak")
}

fn supports_prompt_cache_retention(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());
    !supports_explicit_prompt_cache_mode(model)
        && (tail.starts_with("gpt-5.1")
            || tail.starts_with("gpt-5.2")
            || tail.starts_with("gpt-5.3")
            || tail.starts_with("gpt-5.4")
            || tail.starts_with("gpt-5.5")
            || tail.starts_with("gpt-4.1")
            || tail == "gpt-5"
            || tail.starts_with("gpt-5-codex"))
}

fn assistant_message_id(msg_idx: usize, part_idx: usize, text_parts: &[Value]) -> String {
    if crate::sim::mutated(crate::sim::Mutation::OpenAiAssistantIdShifts) {
        return if part_idx == 0 {
            format!("msg_{msg_idx}")
        } else {
            format!("msg_{msg_idx}_{part_idx}")
        };
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&(part_idx as u64).to_le_bytes());
    for part in text_parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            mix(&(text.len() as u64).to_le_bytes());
            mix(text.as_bytes());
        }
    }
    if part_idx == 0 {
        format!("msg_{hash:016x}")
    } else {
        format!("msg_{hash:016x}_{part_idx}")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct OpenAiRequestOptions<'a> {
    pub model: &'a str,
    pub session_id: &'a str,
    pub thinking: Thinking,
    pub max_output_tokens: Option<u32>,
}

#[must_use]
pub fn build_request_body(
    endpoint: &OpenAiEndpoint,
    options: OpenAiRequestOptions<'_>,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
) -> Value {
    build_request_body_with_retention(
        endpoint,
        options,
        system_prompt,
        messages,
        tools,
        CacheRetention::Short,
    )
}

#[must_use]
pub fn build_request_body_with_retention(
    endpoint: &OpenAiEndpoint,
    options: OpenAiRequestOptions<'_>,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
    cache_retention: CacheRetention,
) -> Value {
    let OpenAiRequestOptions {
        model,
        session_id,
        thinking,
        max_output_tokens,
    } = options;
    let top_level_subscription_instructions = endpoint.subscription
        && crate::sim::mutated(crate::sim::Mutation::SubscriptionUsesTopLevelInstructions);
    let mut input: Vec<Value> = Vec::new();
    if !system_prompt.is_empty() && !top_level_subscription_instructions {
        input.push(json!({
            "role": "developer",
            "content": system_prompt,
        }));
    }

    for (msg_idx, msg) in messages.iter().enumerate() {
        match msg {
            PiMessage::User { content } => {
                let parts: Vec<Value> = content
                    .iter()
                    .filter_map(|block| match block {
                        PiContent::Text { text } if !text.is_empty() => Some(json!({
                            "type": "input_text",
                            "text": text,
                        })),
                        PiContent::Image { mime_type, data } => Some(json!({
                            "type": "input_image",
                            "detail": image_detail_for_model(model),
                            "image_url": format!("data:{mime_type};base64,{data}"),
                        })),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    input.push(json!({
                        "role": "user",
                        "content": parts,
                    }));
                }
            }
            PiMessage::Assistant { content, .. } => {
                let mut text_parts: Vec<Value> = Vec::new();
                let mut part_idx: usize = 0;
                for block in content {
                    match block {
                        PiContent::ReasoningItem { item } => {
                            let mut cleaned = item.clone();
                            if let Some(object) = cleaned.as_object_mut() {
                                object.remove("status");
                            }
                            input.push(cleaned);
                        }
                        PiContent::Text { text } if !text.is_empty() => {
                            text_parts.push(json!({
                                "type": "output_text",
                                "text": text,
                                "annotations": [],
                            }));
                        }
                        PiContent::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            if !text_parts.is_empty() {
                                let id = assistant_message_id(msg_idx, part_idx, &text_parts);
                                input.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": std::mem::take(&mut text_parts),
                                    "status": "completed",
                                    "id": id,
                                }));
                                part_idx += 1;
                            }
                            let (call_id, item_id) = split_call_and_item_id(id);
                            let args_str = serde_json::to_string(arguments)
                                .unwrap_or_else(|_| "{}".to_owned());
                            let mut call_item = json!({
                                "type": "function_call",
                                "id": item_id,
                                "call_id": call_id,
                                "name": name,
                                "arguments": args_str,
                            });
                            if !crate::sim::mutated(
                                crate::sim::Mutation::OpenAiFunctionCallOmitsStatus,
                            ) && let Some(obj) = call_item.as_object_mut()
                            {
                                obj.insert(
                                    "status".to_owned(),
                                    Value::String("completed".to_owned()),
                                );
                            }
                            input.push(call_item);
                        }
                        _ => {}
                    }
                }
                if !text_parts.is_empty() {
                    let id = assistant_message_id(msg_idx, part_idx, &text_parts);
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": text_parts,
                        "status": "completed",
                        "id": id,
                    }));
                }
            }
            PiMessage::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                let (call_id, _) = split_call_and_item_id(tool_call_id);
                let text = content
                    .iter()
                    .filter_map(|block| match block {
                        PiContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let has_images = content
                    .iter()
                    .any(|block| matches!(block, PiContent::Image { .. }));
                let output_val = if !has_images {
                    Value::String(if text.is_empty() {
                        "(no output)".to_owned()
                    } else {
                        text
                    })
                } else {
                    let mut parts = Vec::new();
                    if !text.is_empty() {
                        parts.push(json!({ "type": "input_text", "text": text }));
                    }
                    for block in content {
                        if let PiContent::Image { mime_type, data } = block {
                            parts.push(json!({
                                "type": "input_image",
                                "detail": image_detail_for_model(model),
                                "image_url": format!("data:{mime_type};base64,{data}"),
                            }));
                        }
                    }
                    Value::Array(parts)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output_val,
                }));
            }
        }
    }

    let wire_tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": crate::types::canonicalize_json(tool.parameters.clone()),
                "strict": false,
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        Value::String(endpoint.wire_model(model)),
    );
    if top_level_subscription_instructions && !system_prompt.is_empty() {
        body.insert(
            "instructions".to_owned(),
            Value::String(system_prompt.to_owned()),
        );
    }
    body.insert("store".to_owned(), Value::Bool(false));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("input".to_owned(), Value::Array(input));
    if !wire_tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(wire_tools));
        body.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }
    let effective_retention = if cache_retention == CacheRetention::Short
        && crate::sim::mutated(crate::sim::Mutation::ShortRetentionEmitsLongCache)
    {
        CacheRetention::Long
    } else {
        cache_retention
    };
    if effective_retention != CacheRetention::None && !session_id.is_empty() {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(clamp_prompt_cache_key(session_id).to_owned()),
        );
    }
    if !endpoint.subscription {
        if supports_explicit_prompt_cache_mode(model) {
            match effective_retention {
                CacheRetention::None => {
                    body.insert(
                        "prompt_cache_options".to_owned(),
                        json!({ "mode": "explicit" }),
                    );
                }
                CacheRetention::Long
                    if !crate::sim::mutated(crate::sim::Mutation::OpenAiRetentionMissing) =>
                {
                    body.insert("prompt_cache_options".to_owned(), json!({ "ttl": "30m" }));
                }
                CacheRetention::Short | CacheRetention::Long => {}
            }
        } else if effective_retention == CacheRetention::Long
            && supports_prompt_cache_retention(model)
            && !crate::sim::mutated(crate::sim::Mutation::OpenAiRetentionMissing)
        {
            body.insert(
                "prompt_cache_retention".to_owned(),
                Value::String("24h".to_owned()),
            );
        }
    }
    if let Some(effort) = reasoning_effort(model, thinking) {
        let reasoning = if effort == "none" {
            json!({ "effort": "none" })
        } else if is_gpt6_model(model) {
            json!({
                "effort": effort,
                "context": "all_turns",
            })
        } else {
            json!({
                "effort": effort,
                "summary": "auto",
            })
        };
        body.insert("reasoning".to_owned(), reasoning);
        if effort != "none" {
            body.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
        }
    }
    if endpoint.subscription || supports_verbosity(model) {
        body.insert("text".to_owned(), json!({ "verbosity": "low" }));
    }
    if !endpoint.subscription
        && let Some(max_tokens) = max_output_tokens
    {
        let clamped = max_tokens.max(OPENAI_RESPONSES_MIN_OUTPUT_TOKENS);
        body.insert(
            "max_output_tokens".to_owned(),
            Value::Number(serde_json::Number::from(clamped)),
        );
    }

    Value::Object(body)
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
            self.line(line.trim_end_matches(['\r', '\n']), &mut out);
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
    endpoint: &OpenAiEndpoint,
    session_id: &str,
    body: &Value,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    run_stream_call(sender, endpoint, session_id, body, 0, events).await
}

pub async fn run_stream_call(
    sender: &dyn Sender,
    endpoint: &OpenAiEndpoint,
    session_id: &str,
    body: &Value,
    model_call_index: u32,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    let url = endpoint.responses_url();
    let payload = serde_json::to_vec(body).map_err(|error| {
        NanocodeError::InvalidRequest(format!("serialize OpenAI body: {error}"))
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
        if let Some(api_key) = endpoint.api_key.as_deref().filter(|key| !key.is_empty())
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {api_key}"))
        {
            headers.insert(HeaderName::from_static("authorization"), val);
        }
        headers.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static(concat!("nanocode/", env!("CARGO_PKG_VERSION"))),
        );
        if endpoint.subscription {
            headers.insert(
                HeaderName::from_static("originator"),
                HeaderValue::from_static("pi"),
            );
        }
        if !session_id.is_empty()
            && let Ok(val) = HeaderValue::from_str(session_id)
        {
            headers.insert(HeaderName::from_static("session-id"), val.clone());
            headers.insert(HeaderName::from_static("x-client-request-id"), val.clone());
            if endpoint.subscription {
                headers.insert(HeaderName::from_static("session_id"), val.clone());
                headers.insert(HeaderName::from_static("thread-id"), val);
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
                    "Pi OpenAI request failed: {error}"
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
                "Pi OpenAI responses answered {status}: {}",
                err_text.chars().take(500).collect::<String>()
            )));
        }

        let mut decoder = SseDecoder::default();
        let mut body_stream = response.body;
        let mut state = StreamAccumulator {
            model_call_index,
            ..StreamAccumulator::default()
        };
        let mut stream_err: Option<NanocodeError> = None;

        while let Some(chunk) = body_stream.next().await {
            match chunk {
                Ok(bytes) => {
                    for data in decoder.push(&bytes) {
                        state.handle_sse(&data, events)?;
                    }
                }
                Err(error) => {
                    stream_err = Some(NanocodeError::InvalidRequest(format!(
                        "Pi OpenAI stream read failed: {error}"
                    )));
                    break;
                }
            }
        }
        if let Some(error) = stream_err {
            if attempt < MAX_RETRIES {
                attempt += 1;
                nanocode_platform::sleep(retry_delay(attempt, None)).await;
                continue;
            }
            return Err(error);
        }
        for data in decoder.finish() {
            state.handle_sse(&data, events)?;
        }

        match state.finish() {
            Ok(result) => return Ok(result),
            Err(_error) if attempt < MAX_RETRIES => {
                attempt += 1;
                nanocode_platform::sleep(retry_delay(attempt, None)).await;
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Default)]
struct StreamAccumulator {
    model_call_index: u32,
    content: Vec<PiContent>,
    streamed_text: String,
    usage: PiUsage,
    stop_reason: Option<String>,
    reported_model: Option<String>,
    saw_output_item: bool,
    saw_refusal: bool,
}

impl StreamAccumulator {
    fn handle_sse(&mut self, data: &str, events: &AgentEventPublisher) -> Result<()> {
        let model_call_index = self.model_call_index;
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return Ok(());
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.streamed_text.push_str(delta);
                    if let Ok(encoded) =
                        EventPayload::encode(&crate::types::delta_payload(model_call_index, &delta))
                    {
                        let _ = events.publish_next(AgentEventKind::AssistantDelta, encoded);
                    }
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                    && let Ok(encoded) =
                        EventPayload::encode(&crate::types::delta_payload(model_call_index, &delta))
                {
                    let _ = events.publish_next(AgentEventKind::ReasoningSummaryDelta, encoded);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.saw_output_item = true;
                    self.push_output_item(item);
                }
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                if let Some(resp) = value.get("response") {
                    self.apply_response_summary(resp);
                }
            }
            "response.failed" => {
                let message = value
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI response failed");
                return Err(NanocodeError::InvalidRequest(format!(
                    "Pi OpenAI response failed: {message}"
                )));
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        value
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("OpenAI stream error");
                return Err(NanocodeError::InvalidRequest(format!(
                    "Pi OpenAI error: {message}"
                )));
            }
            _ => {}
        }
        Ok(())
    }

    fn push_output_item(&mut self, item: &Value) {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        match item_type {
            "reasoning" => {
                self.content
                    .push(PiContent::ReasoningItem { item: item.clone() });
            }
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    let mut text = String::new();
                    for part in parts {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        } else if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                            self.saw_refusal = true;
                            text.push_str(refusal);
                        }
                    }
                    if !text.is_empty() {
                        self.content.push(PiContent::Text { text });
                    }
                }
            }
            "function_call" => {
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call");
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                let combined_id = if item_id.is_empty() {
                    call_id.to_owned()
                } else {
                    format!("{call_id}|{item_id}")
                };
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let args_raw = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let arguments = match serde_json::from_str::<Value>(args_raw) {
                    Ok(Value::Object(map)) => Value::Object(map),
                    Ok(_) => crate::types::unparsed_tool_arguments(
                        args_raw,
                        "tool arguments must be a JSON object",
                    ),
                    Err(error) => {
                        crate::types::unparsed_tool_arguments(args_raw, &error.to_string())
                    }
                };
                self.content.push(PiContent::ToolCall {
                    id: combined_id,
                    name,
                    arguments,
                });
            }
            _ => {}
        }
    }

    fn apply_response_summary(&mut self, resp: &Value) {
        if let Some(model) = resp.get("model").and_then(Value::as_str) {
            self.reported_model = Some(model.to_owned());
        }
        if let Some(status) = resp.get("status").and_then(Value::as_str) {
            self.stop_reason = Some(status.to_owned());
        }
        if !self.saw_output_item
            && let Some(output) = resp.get("output").and_then(Value::as_array)
        {
            for item in output {
                self.push_output_item(item);
            }
        }
        if let Some(u) = resp.get("usage") {
            let total_input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cached = u
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            let reasoning = u
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage.input_tokens = total_input.saturating_sub(cached);
            self.usage.cached_input_tokens = cached;
            self.usage.output_tokens = output;
            self.usage.reasoning_output_tokens = reasoning;
        }
    }

    fn finish(mut self) -> Result<PiModelResponse> {
        if self.stop_reason.is_none() {
            return Err(NanocodeError::InvalidRequest(
                "Pi OpenAI stream ended before response.completed".into(),
            ));
        }
        if self.content.is_empty() && !self.streamed_text.is_empty() {
            self.content.push(PiContent::Text {
                text: self.streamed_text,
            });
        }
        if self.saw_refusal {
            self.stop_reason = Some("refusal".to_owned());
        }
        Ok(PiModelResponse {
            content: self.content,
            usage: self.usage,
            stop_reason: self.stop_reason,
            reported_model: self.reported_model,
            provider: Some(crate::types::ProviderKind::OpenAi),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_decoder_handles_crlf_frames_and_trailing_cr() {
        let mut decoder = SseDecoder::default();
        let first = decoder.push(b"data: {\"a\":1}\r\n\r\ndata: {\"b\":2}\r");
        assert_eq!(first, vec![r#"{"a":1}"#]);

        let second = decoder.push(b"\n\r\ndata: {\"c\":3}\r");
        assert_eq!(second, vec![r#"{"b":2}"#]);

        let final_events = decoder.finish();
        assert_eq!(final_events, vec![r#"{"c":3}"#]);
    }

    #[test]
    fn build_request_body_emits_unique_ids_for_multipart_assistant_messages() {
        let endpoint = OpenAiEndpoint::default();
        let messages = vec![
            PiMessage::user_text("Run checks"),
            PiMessage::Assistant {
                content: vec![
                    PiContent::Text {
                        text: "Checking first...".to_owned(),
                    },
                    PiContent::ToolCall {
                        id: "call_1".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({ "command": "echo 1" }),
                    },
                    PiContent::Text {
                        text: "Checking second...".to_owned(),
                    },
                    PiContent::ToolCall {
                        id: "call_2".to_owned(),
                        name: "bash".to_owned(),
                        arguments: json!({ "command": "echo 2" }),
                    },
                    PiContent::Text {
                        text: "Done checking.".to_owned(),
                    },
                ],
                model: Some("gpt-6.2-astra".to_owned()),
                provider: None,
            },
        ];

        let body = build_request_body(
            &endpoint,
            OpenAiRequestOptions {
                model: "gpt-6.2-astra",
                session_id: "sess-1",
                thinking: Thinking::High,
                max_output_tokens: Some(1024),
            },
            "",
            &messages,
            &[],
        );

        let ids: Vec<&str> = body["input"]
            .as_array()
            .expect("input array")
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids[0].starts_with("msg_"));
        assert!(ids[1].starts_with("msg_") && ids[1].ends_with("_1"));
        assert!(ids[2].starts_with("msg_") && ids[2].ends_with("_2"));
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
        assert_ne!(ids[0], ids[2]);
    }

    #[test]
    fn reasoning_effort_allows_max_on_gpt_6_2_and_clamps_older_models() {
        assert_eq!(
            reasoning_effort("gpt-6.2-astra", Thinking::Max),
            Some("max")
        );
        assert_eq!(
            reasoning_effort("gpt-6.2-sol", Thinking::Ultra),
            Some("max")
        );
        assert_eq!(
            reasoning_effort("openai/gpt-6.2-astra", Thinking::Max),
            Some("max")
        );
        assert_eq!(
            reasoning_effort("gpt-6.2-astra", Thinking::Xhigh),
            Some("xhigh")
        );
        assert_eq!(reasoning_effort("gpt-5.4", Thinking::Max), Some("max"));
        assert_eq!(reasoning_effort("o3", Thinking::Ultra), Some("xhigh"));

        let endpoint = OpenAiEndpoint::default();
        let body = build_request_body(
            &endpoint,
            OpenAiRequestOptions {
                model: "gpt-6.2-astra",
                session_id: "sess-max",
                thinking: Thinking::Max,
                max_output_tokens: None,
            },
            "",
            &[PiMessage::user_text("hi")],
            &[],
        );
        assert_eq!(
            body.pointer("/reasoning/effort").and_then(Value::as_str),
            Some("max")
        );
    }

    #[test]
    fn gpt6_wire_parity_sets_verbosity_all_turns_and_original_image_detail() {
        let endpoint = OpenAiEndpoint::default();
        let messages = vec![PiMessage::User {
            content: vec![
                PiContent::Text {
                    text: "inspect".to_owned(),
                },
                PiContent::Image {
                    mime_type: "image/png".to_owned(),
                    data: "AAAA".to_owned(),
                },
            ],
        }];
        let body = build_request_body(
            &endpoint,
            OpenAiRequestOptions {
                model: "gpt-6.2-sol",
                session_id: "sess_pi",
                thinking: Thinking::Max,
                max_output_tokens: Some(128_000),
            },
            "sys",
            &messages,
            &[],
        );
        assert_eq!(body["text"]["verbosity"], "low");
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["context"], "all_turns");
        assert!(body["reasoning"].get("summary").is_none());
        assert_eq!(body["max_output_tokens"], 128_000);
        let user_msg = body["input"].as_array().unwrap().last().unwrap();
        let img = user_msg["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["type"] == "input_image")
            .unwrap();
        assert_eq!(img["detail"], "original");
    }

    #[test]
    fn openai_effort_matrix_emits_reasoning_effort_for_gpt62_models() {
        let models = ["gpt-6.2-astra", "gpt-6.2-sol"];
        let levels = [
            (Thinking::Medium, "medium"),
            (Thinking::High, "high"),
            (Thinking::Xhigh, "xhigh"),
        ];
        let messages = vec![PiMessage::user_text("solve the task")];

        for model in models {
            for (thinking, expected) in levels {
                for subscription in [false, true] {
                    let endpoint = OpenAiEndpoint {
                        subscription,
                        ..OpenAiEndpoint::default()
                    };
                    let body = build_request_body(
                        &endpoint,
                        OpenAiRequestOptions {
                            model,
                            session_id: "sess-effort",
                            thinking,
                            max_output_tokens: Some(16_384),
                        },
                        "system",
                        &messages,
                        &[],
                    );
                    assert_eq!(body["model"], model);
                    assert_eq!(body["reasoning"]["effort"], expected);
                    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
                }
            }
        }
    }
}
