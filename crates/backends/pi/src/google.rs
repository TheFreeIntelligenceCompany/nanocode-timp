use crate::types::{PiContent, PiMessage, PiModelResponse, PiToolSpec, PiUsage, ProviderKind};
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

pub const DEFAULT_GOOGLE_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

const MAX_RETRIES: u32 = 6;
const RETRY_BASE_MS: u64 = 500;
const RETRY_CAP_MS: u64 = 30_000;

#[derive(Clone, Debug)]
pub struct GoogleEndpoint {
    pub base_url: String,
    pub api_key: Option<String>,
}

impl Default for GoogleEndpoint {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_GOOGLE_BASE_URL.to_owned(),
            api_key: None,
        }
    }
}

impl GoogleEndpoint {
    #[cfg(not(target_family = "wasm"))]
    pub fn from_env() -> Option<Self> {
        let api_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .ok()
            .filter(|v| !v.trim().is_empty())?;
        let base_url = std::env::var("GEMINI_BASE_URL")
            .or_else(|_| std::env::var("GOOGLE_BASE_URL"))
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GOOGLE_BASE_URL.to_owned());
        Some(Self {
            base_url,
            api_key: Some(api_key),
        })
    }

    pub fn stream_url(&self, model: &str) -> String {
        let base = self.base_url.trim_end_matches('/');
        let normalized = normalize_model_id(model);
        format!("{base}/models/{normalized}:streamGenerateContent?alt=sse")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GoogleRequestOptions<'a> {
    pub model: &'a str,
    pub thinking: Thinking,
    pub max_output_tokens: u32,
}

fn normalize_model_id(model: &str) -> &str {
    model
        .strip_prefix("models/")
        .or_else(|| model.strip_prefix("google/"))
        .unwrap_or(model)
}

fn gemini_major_version(model: &str) -> Option<u32> {
    let lower = model.to_ascii_lowercase();
    let idx = lower.find("gemini")?;
    let rest = &lower[idx + "gemini".len()..];
    let rest = rest.strip_prefix("-live").unwrap_or(rest);
    let rest = rest.strip_prefix('-')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok()
}

pub fn uses_google_thinking_level(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if gemini_major_version(&lower).is_some_and(|v| v >= 3) {
        return true;
    }
    lower == "gemini-flash-latest"
        || lower == "gemini-flash-lite-latest"
        || lower.contains("gemma-4")
        || lower.contains("gemma4")
}

pub fn requires_tool_call_id(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("claude-")
        || lower.starts_with("gpt-oss-")
        || gemini_major_version(&lower).is_some_and(|v| v >= 3)
}

fn supports_multimodal_function_response(model: &str) -> bool {
    gemini_major_version(model).is_none_or(|v| v >= 3)
}

pub fn supports_strict_tool_sampling(model: &str) -> bool {
    gemini_major_version(model).is_some_and(|v| v >= 3)
}

fn supports_xhigh_level(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    if gemini_major_version(&lower).is_some_and(|v| v >= 4) {
        return !lower.contains("carbon") && !lower.contains("argon");
    }
    false
}

fn thinking_config(model: &str, thinking: Thinking) -> Value {
    let lower = model.to_ascii_lowercase();
    if uses_google_thinking_level(&lower) {
        match thinking {
            Thinking::None => {
                if gemini_major_version(&lower).is_some_and(|v| v >= 4) {
                    json!({ "thinkingLevel": "LOW" })
                } else {
                    json!({ "thinkingBudget": 0 })
                }
            }
            Thinking::Low => json!({ "includeThoughts": true, "thinkingLevel": "LOW" }),
            Thinking::Medium => json!({ "includeThoughts": true, "thinkingLevel": "MEDIUM" }),
            Thinking::High => json!({ "includeThoughts": true, "thinkingLevel": "HIGH" }),
            Thinking::Xhigh | Thinking::Max | Thinking::Ultra | Thinking::Persistent => {
                let level = if supports_xhigh_level(&lower) {
                    "XHIGH"
                } else {
                    "HIGH"
                };
                json!({ "includeThoughts": true, "thinkingLevel": level })
            }
        }
    } else {
        match thinking {
            Thinking::None => json!({ "thinkingBudget": 0 }),
            Thinking::Low => json!({ "includeThoughts": true, "thinkingBudget": 2048 }),
            Thinking::Medium => json!({ "includeThoughts": true, "thinkingBudget": 8192 }),
            Thinking::High
            | Thinking::Xhigh
            | Thinking::Max
            | Thinking::Ultra
            | Thinking::Persistent => {
                let budget = if lower.contains("2.5-pro") {
                    32_768
                } else {
                    24_576
                };
                json!({ "includeThoughts": true, "thinkingBudget": budget })
            }
        }
    }
}

fn is_valid_thought_signature(sig: &str) -> bool {
    if sig.is_empty() || !sig.len().is_multiple_of(4) {
        return false;
    }
    sig.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'_' | b'-' | b'='))
}

fn normalize_tool_call_id(model: &str, id: &str) -> String {
    if !requires_tool_call_id(model) {
        return id.to_owned();
    }
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn rewrite_const_as_enum(schema: &Value, is_name_map: bool) -> Value {
    match schema {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| rewrite_const_as_enum(item, false))
                .collect(),
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                let val = &map[key];
                let transformed = if is_name_map || is_subschema_key(key) {
                    rewrite_const_as_enum(val, false)
                } else if is_name_map_key(key) {
                    rewrite_const_as_enum(val, true)
                } else {
                    val.clone()
                };
                out.insert(key.clone(), transformed);
            }
            if !is_name_map
                && !out.contains_key("enum")
                && let Some(const_val) = out.get("const").cloned()
                && (const_val.is_string() || const_val.is_number())
            {
                out.remove("const");
                out.insert("enum".to_owned(), Value::Array(vec![const_val]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn is_name_map_key(key: &str) -> bool {
    matches!(
        key,
        "properties"
            | "patternProperties"
            | "$defs"
            | "definitions"
            | "dependentSchemas"
            | "dependencies"
    )
}

fn is_subschema_key(key: &str) -> bool {
    matches!(
        key,
        "additionalProperties"
            | "unevaluatedProperties"
            | "propertyNames"
            | "items"
            | "prefixItems"
            | "additionalItems"
            | "unevaluatedItems"
            | "contains"
            | "allOf"
            | "anyOf"
            | "oneOf"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contentSchema"
    )
}

pub fn build_request_body(
    options: GoogleRequestOptions<'_>,
    system_prompt: &str,
    messages: &[PiMessage],
    tools: &[PiToolSpec],
) -> Value {
    let mut contents: Vec<Value> = Vec::new();
    let include_id = requires_tool_call_id(options.model);
    let multimodal_fr = supports_multimodal_function_response(options.model);

    for message in messages {
        match message {
            PiMessage::User { content } => {
                let mut parts = Vec::new();
                for block in content {
                    match block {
                        PiContent::Text { text } => {
                            parts.push(json!({ "text": text }));
                        }
                        PiContent::Image { mime_type, data } => {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": mime_type,
                                    "data": data,
                                }
                            }));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
            PiMessage::Assistant {
                content,
                model: msg_model,
                provider: msg_provider,
            } => {
                let same_provider_and_model = same_google_provider_and_model(
                    *msg_provider,
                    msg_model.as_deref(),
                    options.model,
                );
                let mut tool_sigs: BTreeMap<String, String> = BTreeMap::new();
                let mut trailing_text_sigs: Vec<String> = Vec::new();
                if same_provider_and_model {
                    for block in content {
                        if let PiContent::GoogleThoughtSignature {
                            signature,
                            tool_call_id,
                        } = block
                            && is_valid_thought_signature(signature)
                        {
                            if let Some(id) = tool_call_id {
                                tool_sigs.insert(id.clone(), signature.clone());
                            } else {
                                trailing_text_sigs.push(signature.clone());
                            }
                        }
                    }
                }
                let has_signed_text = !trailing_text_sigs.is_empty();
                let echo_raw_thoughts =
                    crate::sim::mutated(crate::sim::Mutation::GoogleRawThoughtsEchoed);
                let mut parts: Vec<Value> = Vec::new();
                let mut text_sig_iter = trailing_text_sigs.into_iter();
                for block in content {
                    match block {
                        PiContent::Thinking {
                            thinking,
                            signature,
                        } => {
                            if same_provider_and_model {
                                let valid_sig = signature
                                    .as_deref()
                                    .filter(|s| is_valid_thought_signature(s));
                                if !echo_raw_thoughts && valid_sig.is_none() && !has_signed_text {
                                    continue;
                                }
                                if thinking.trim().is_empty() && valid_sig.is_none() {
                                    continue;
                                }
                                let mut obj = Map::new();
                                obj.insert("thought".to_owned(), Value::Bool(true));
                                obj.insert("text".to_owned(), Value::String(thinking.clone()));
                                if let Some(sig) = valid_sig {
                                    obj.insert(
                                        "thoughtSignature".to_owned(),
                                        Value::String(sig.to_owned()),
                                    );
                                }
                                parts.push(Value::Object(obj));
                            } else if !thinking.trim().is_empty() {
                                parts.push(json!({ "text": thinking }));
                            }
                        }
                        PiContent::Text { text } => {
                            let sig = text_sig_iter.next();
                            if text.trim().is_empty() && sig.is_none() {
                                continue;
                            }
                            let mut obj = Map::new();
                            obj.insert("text".to_owned(), Value::String(text.clone()));
                            if let Some(s) = sig {
                                obj.insert("thoughtSignature".to_owned(), Value::String(s));
                            }
                            parts.push(Value::Object(obj));
                        }
                        PiContent::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let mut fc = Map::new();
                            fc.insert("name".to_owned(), Value::String(name.clone()));
                            fc.insert(
                                "args".to_owned(),
                                if arguments.is_object() {
                                    arguments.clone()
                                } else {
                                    json!({})
                                },
                            );
                            if include_id {
                                fc.insert(
                                    "id".to_owned(),
                                    Value::String(normalize_tool_call_id(options.model, id)),
                                );
                            }
                            let mut part = Map::new();
                            part.insert("functionCall".to_owned(), Value::Object(fc));
                            if let Some(sig) = tool_sigs.get(id) {
                                part.insert(
                                    "thoughtSignature".to_owned(),
                                    Value::String(sig.clone()),
                                );
                            }
                            parts.push(Value::Object(part));
                        }
                        PiContent::GoogleThoughtSignature { .. }
                        | PiContent::Image { .. }
                        | PiContent::RedactedThinking { .. }
                        | PiContent::ReasoningItem { .. } => {}
                    }
                }
                for leftover_sig in text_sig_iter {
                    parts.push(json!({ "text": "", "thoughtSignature": leftover_sig }));
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            PiMessage::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
            } => {
                let text_result = content
                    .iter()
                    .filter_map(|b| match b {
                        PiContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let image_parts: Vec<Value> = content
                    .iter()
                    .filter_map(|b| match b {
                        PiContent::Image { mime_type, data } => Some(json!({
                            "inlineData": {
                                "mimeType": mime_type,
                                "data": data,
                            }
                        })),
                        _ => None,
                    })
                    .collect();
                let has_text = !text_result.trim().is_empty();
                let has_images = !image_parts.is_empty();
                let response_value = if has_text {
                    text_result
                } else if has_images {
                    "(see attached image)".to_owned()
                } else {
                    String::new()
                };
                let response_obj = if *is_error {
                    json!({ "error": response_value })
                } else {
                    json!({ "output": response_value })
                };
                let mut fr = Map::new();
                fr.insert("name".to_owned(), Value::String(tool_name.clone()));
                fr.insert("response".to_owned(), response_obj);
                if include_id {
                    fr.insert(
                        "id".to_owned(),
                        Value::String(normalize_tool_call_id(options.model, tool_call_id)),
                    );
                }
                if has_images && multimodal_fr {
                    fr.insert("parts".to_owned(), Value::Array(image_parts.clone()));
                }
                let fr_part = json!({ "functionResponse": Value::Object(fr) });
                let merged = if let Some(last) = contents.last_mut()
                    && last.get("role").and_then(Value::as_str) == Some("user")
                    && last
                        .get("parts")
                        .and_then(Value::as_array)
                        .is_some_and(|p| p.iter().any(|x| x.get("functionResponse").is_some()))
                {
                    if let Some(parts_arr) = last.get_mut("parts").and_then(Value::as_array_mut) {
                        parts_arr.push(fr_part.clone());
                    }
                    true
                } else {
                    false
                };
                if !merged {
                    contents.push(json!({
                        "role": "user",
                        "parts": [fr_part],
                    }));
                }
                if has_images && !multimodal_fr {
                    let mut extra = vec![json!({ "text": "Tool result image:" })];
                    extra.extend(image_parts);
                    contents.push(json!({ "role": "user", "parts": extra }));
                }
            }
        }
    }

    let mut body = Map::new();
    body.insert("contents".to_owned(), Value::Array(contents));

    if !system_prompt.is_empty() {
        body.insert(
            "systemInstruction".to_owned(),
            json!({ "parts": [{ "text": system_prompt }] }),
        );
    }

    let mut generation_config = Map::new();
    generation_config.insert(
        "maxOutputTokens".to_owned(),
        Value::Number(options.max_output_tokens.into()),
    );
    generation_config.insert(
        "thinkingConfig".to_owned(),
        thinking_config(options.model, options.thinking),
    );
    body.insert(
        "generationConfig".to_owned(),
        Value::Object(generation_config),
    );

    if !tools.is_empty() {
        let mut sorted: Vec<&PiToolSpec> = tools.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        let decls: Vec<Value> = sorted
            .into_iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parametersJsonSchema": rewrite_const_as_enum(&spec.parameters, false),
                })
            })
            .collect();
        body.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": decls }]),
        );
        let mode = if supports_strict_tool_sampling(options.model) {
            "VALIDATED"
        } else {
            "AUTO"
        };
        body.insert(
            "toolConfig".to_owned(),
            json!({ "functionCallingConfig": { "mode": mode } }),
        );
    }

    Value::Object(body)
}

pub fn hash_session_id(identity: &str) -> String {
    let hash = identity.bytes().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    (hash as i64).to_string()
}

pub fn attach_session_id(body: &mut Value, endpoint: &GoogleEndpoint, session_id: &str) {
    if session_id.is_empty()
        || crate::sim::mutated(crate::sim::Mutation::GoogleSessionIdOmitted)
        || endpoint.base_url.trim_end_matches('/') != DEFAULT_GOOGLE_BASE_URL
    {
        return;
    }
    if let Some(obj) = body.as_object_mut() {
        obj.entry("sessionId".to_owned())
            .or_insert_with(|| Value::String(hash_session_id(session_id)));
    }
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

fn publish_json(events: &AgentEventPublisher, kind: AgentEventKind, payload: Value) {
    if let Ok(encoded) = EventPayload::encode(&payload) {
        let _ = events.publish_next(kind, encoded);
    }
}

fn same_google_provider_and_model(
    provider: Option<ProviderKind>,
    recorded_model: Option<&str>,
    requested_model: &str,
) -> bool {
    if !provider.is_none_or(|p| p == ProviderKind::Google) {
        return false;
    }
    if crate::sim::mutated(crate::sim::Mutation::GoogleAliasStripsThoughtSignature) {
        return provider == Some(ProviderKind::Google)
            && recorded_model
                .is_some_and(|m| normalize_model_id(m) == normalize_model_id(requested_model));
    }
    if provider == Some(ProviderKind::Google) {
        return true;
    }
    let Some(recorded) = recorded_model else {
        return true;
    };
    let rec = normalize_model_id(recorded);
    let req = normalize_model_id(requested_model);
    rec == req || rec.starts_with(&format!("{req}-")) || req.starts_with(&format!("{rec}-"))
}

#[derive(Default)]
struct StreamAccumulator {
    content: Vec<PiContent>,
    current_text: String,
    current_text_sig: Option<String>,
    current_thinking: String,
    current_thinking_sig: Option<String>,
    usage: PiUsage,
    stop_reason: Option<String>,
    reported_model: Option<String>,
    round: usize,
    tool_call_seq: u64,
    model_call_index: u32,
}

impl StreamAccumulator {
    fn flush_text(&mut self) {
        if !self.current_text.is_empty() || self.current_text_sig.is_some() {
            let text = std::mem::take(&mut self.current_text);
            let sig = self.current_text_sig.take();
            if !text.is_empty() {
                self.content.push(PiContent::Text { text });
            }
            if let Some(signature) = sig {
                self.content.push(PiContent::GoogleThoughtSignature {
                    signature,
                    tool_call_id: None,
                });
            }
        }
    }

    fn flush_thinking(&mut self) {
        if !self.current_thinking.is_empty() || self.current_thinking_sig.is_some() {
            let thinking = std::mem::take(&mut self.current_thinking);
            let signature = self.current_thinking_sig.take();
            self.content.push(PiContent::Thinking {
                thinking,
                signature,
            });
        }
    }

    fn handle_chunk(&mut self, data: &str, events: Option<&AgentEventPublisher>) -> Result<()> {
        let model_call_index = self.model_call_index;
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|error| {
            NanocodeError::InvalidRequest(format!("Pi Google SSE parse failed: {error}"))
        })?;
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown Google stream error");
            return Err(NanocodeError::InvalidRequest(format!(
                "Pi Google stream error: {msg}"
            )));
        }
        if let Some(m) = val.get("modelVersion").and_then(Value::as_str) {
            self.reported_model = Some(m.to_owned());
        }
        if let Some(usage) = val.get("usageMetadata") {
            let prompt_tokens = usage
                .get("promptTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = usage
                .get("cachedContentTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let candidates = usage
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let thoughts = usage
                .get("thoughtsTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage.input_tokens = prompt_tokens.saturating_sub(cached);
            self.usage.cached_input_tokens = cached;
            self.usage.output_tokens = candidates.saturating_add(thoughts);
            self.usage.reasoning_output_tokens = thoughts;
        }

        if let Some(candidate) = val
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    let is_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                    let sig = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);

                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if is_thought {
                            self.flush_text();
                            self.current_thinking.push_str(text);
                            if sig.is_some() {
                                self.current_thinking_sig = sig;
                            }
                            if !text.is_empty()
                                && let Some(pub_events) = events
                            {
                                publish_json(
                                    pub_events,
                                    AgentEventKind::ReasoningSummaryDelta,
                                    crate::types::delta_payload(model_call_index, &text),
                                );
                            }
                        } else {
                            self.flush_thinking();
                            self.current_text.push_str(text);
                            if sig.is_some() {
                                self.current_text_sig = sig;
                            }
                            if !text.is_empty()
                                && let Some(pub_events) = events
                            {
                                publish_json(
                                    pub_events,
                                    AgentEventKind::AssistantDelta,
                                    crate::types::delta_payload(model_call_index, &text),
                                );
                            }
                        }
                    } else if let Some(fc) = part.get("functionCall") {
                        self.flush_thinking();
                        self.flush_text();
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                        self.tool_call_seq += 1;
                        let id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| {
                                format!("{name}_{}_{}", self.round, self.tool_call_seq)
                            });
                        if let Some(signature) = sig {
                            self.content.push(PiContent::GoogleThoughtSignature {
                                signature,
                                tool_call_id: Some(id.clone()),
                            });
                        }
                        self.content.push(PiContent::ToolCall {
                            id,
                            name,
                            arguments: args,
                        });
                    }
                }
            }

            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                self.stop_reason = Some(match reason {
                    "STOP" => "stop".to_owned(),
                    "MAX_TOKENS" => "max_tokens".to_owned(),
                    other => other.to_ascii_lowercase(),
                });
            }
        }
        Ok(())
    }

    fn finish(mut self) -> PiModelResponse {
        self.flush_thinking();
        self.flush_text();
        let has_tools = self
            .content
            .iter()
            .any(|b| matches!(b, PiContent::ToolCall { .. }));
        if has_tools && self.stop_reason.as_deref() == Some("stop") {
            self.stop_reason = Some("tool_use".to_owned());
        }
        PiModelResponse {
            content: self.content,
            usage: self.usage,
            stop_reason: self.stop_reason,
            reported_model: self.reported_model,
            provider: Some(ProviderKind::Google),
        }
    }
}

pub fn parse_sse_stream(sse: &str) -> Result<PiModelResponse> {
    parse_sse_stream_with_round(sse, 0)
}

pub fn parse_sse_stream_with_round(sse: &str, round: usize) -> Result<PiModelResponse> {
    let mut decoder = SseDecoder::default();
    let mut state = StreamAccumulator {
        round,
        ..StreamAccumulator::default()
    };
    for frame in decoder.push(sse.as_bytes()) {
        state.handle_chunk(&frame, None)?;
    }
    for frame in decoder.finish() {
        state.handle_chunk(&frame, None)?;
    }
    Ok(state.finish())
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
    endpoint: &GoogleEndpoint,
    model: &str,
    body: &Value,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    run_stream_round(sender, endpoint, model, body, 0, events).await
}

pub async fn run_stream_round(
    sender: &dyn Sender,
    endpoint: &GoogleEndpoint,
    model: &str,
    body: &Value,
    round: usize,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    run_stream_round_call(sender, endpoint, model, body, round, 0, events).await
}

pub async fn run_stream_round_call(
    sender: &dyn Sender,
    endpoint: &GoogleEndpoint,
    model: &str,
    body: &Value,
    round: usize,
    model_call_index: u32,
    events: &AgentEventPublisher,
) -> Result<PiModelResponse> {
    let url = endpoint.stream_url(model);
    let payload = serde_json::to_vec(body).map_err(|error| {
        NanocodeError::InvalidRequest(format!("serialize Google body: {error}"))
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
        if let Some(api_key) = endpoint.api_key.as_deref().filter(|s| !s.is_empty())
            && let Ok(val) = HeaderValue::from_str(api_key)
        {
            headers.insert(HeaderName::from_static("x-goog-api-key"), val);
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
                    "Pi Google request failed: {error}"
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
                "Pi Google generateContent answered {status}: {}",
                err_text.chars().take(500).collect::<String>()
            )));
        }

        let mut decoder = SseDecoder::default();
        let mut body_stream = response.body;
        let mut state = StreamAccumulator {
            round,
            model_call_index,
            ..StreamAccumulator::default()
        };
        while let Some(chunk) = body_stream.next().await {
            let bytes = chunk.map_err(|error| {
                NanocodeError::InvalidRequest(format!("Pi Google stream read failed: {error}"))
            })?;
            for frame in decoder.push(&bytes) {
                state.handle_chunk(&frame, Some(events))?;
            }
        }
        for frame in decoder.finish() {
            state.handle_chunk(&frame, Some(events))?;
        }
        return Ok(state.finish());
    }
}
