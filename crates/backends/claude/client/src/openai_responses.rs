use std::collections::{BTreeMap, BTreeSet, VecDeque};

use nanocode_http::types::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use nanocode_sync::stream::{self, StreamExt};
use serde_json::{Map, Value, json};

use crate::{
    ClaudeError, ClaudeStream, ContentBlock, ContentDelta, FIRST_PARTY_HOST, HEDGE_HEADER,
    MessageChange, MessageResponse, RawInput, Role, SseState, StopReason, StreamEvent, Usage,
    UsageDelta, redact_error, sim, transport::HttpResponse,
};

const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";
const REASONING_SIGNATURE_PREFIX: &str = "nc_openai_reasoning:";
const OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

fn supports_extended_cache_retention(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());
    tail.starts_with("gpt-4.1")
        || tail.starts_with("gpt-5.1")
        || tail.starts_with("gpt-5.2")
        || tail.starts_with("gpt-5.3")
        || tail.starts_with("gpt-5.4")
        || tail.starts_with("gpt-6")
        || tail.starts_with("gpt-daybreak")
}

fn clamp_prompt_cache_key(session_id: &str) -> &str {
    if session_id.len() <= OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH {
        return session_id;
    }
    let mut end = OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH;
    while !session_id.is_char_boundary(end) {
        end -= 1;
    }
    &session_id[..end]
}
const SERVER_TOOL_PREFIXES: [&str; 6] = [
    "web_search_",
    "web_fetch_",
    "tool_search_",
    "code_execution_",
    "bash_",
    "text_editor_",
];

#[must_use]
pub fn is_openai_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower.strip_prefix("openai/").unwrap_or(&lower);
    if name.starts_with("claude")
        || name.starts_with("opus")
        || name.starts_with("sonnet")
        || name.starts_with("haiku")
        || name.starts_with("fable")
        || name.starts_with("mythos")
        || name.starts_with("@cf/")
    {
        return false;
    }
    name.starts_with("gpt-")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
        || name.starts_with("codex")
}

#[must_use]
pub fn endpoint_url(
    configured: &str,
    model: &str,
    subscription: bool,
) -> Result<String, ClaudeError> {
    let trimmed = configured.trim();
    let host = if trimmed.is_empty() {
        Some(FIRST_PARTY_HOST.to_owned())
    } else {
        nanocode_url::Url::parse(trimmed)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
    };
    let first_party = host
        .as_deref()
        .is_some_and(|host| host.eq_ignore_ascii_case(FIRST_PARTY_HOST));
    if (first_party || subscription) && !sim::mutated(sim::Mutation::OpenAiFirstPartyRetarget) {
        return Err(ClaudeError::Protocol(format!(
            "{model} is an OpenAI model, which this Claude client for {} does not serve: set OPENAI_API_KEY (or OPENAI_BASE_URL) or switch to the Codex harness",
            host.as_deref().unwrap_or(trimmed)
        )));
    }
    let base = trimmed
        .strip_suffix("?beta=true")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    Ok(if base.ends_with("/responses") {
        base.to_owned()
    } else if let Some(prefix) = base.strip_suffix("/messages") {
        format!("{prefix}/responses")
    } else {
        format!("{base}/responses")
    })
}

pub fn build_request_body(
    messages_json: &[u8],
    session_id: &str,
    streaming: bool,
) -> Result<Vec<u8>, ClaudeError> {
    let value: Value = serde_json::from_slice(messages_json)?;
    let Value::Object(mut req) = value else {
        return Err(ClaudeError::Protocol(
            "OpenAI Responses request source must be a JSON object".into(),
        ));
    };
    let model = req
        .remove("model")
        .and_then(|value| match value {
            Value::String(model) if !model.trim().is_empty() => Some(model),
            _ => None,
        })
        .ok_or_else(|| ClaudeError::Protocol("OpenAI Responses request missing model".into()))?;
    let system = req.remove("system");
    let instructions = extract_instructions(system.as_ref());
    drop(system);
    let raw_messages = req.remove("messages");
    let messages = raw_messages
        .as_ref()
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let input = translate_messages(messages, &model)?;
    drop(raw_messages);
    let raw_tools = req.remove("tools");
    let tools = translate_tools(raw_tools.as_ref());
    drop(raw_tools);
    let raw_tool_choice = req.remove("tool_choice");
    let tool_choice = translate_tool_choice(raw_tool_choice.as_ref());
    drop(raw_tool_choice);
    let thinking_disabled = req
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");

    let mut body = Map::new();
    let supports_verb = supports_verbosity(&model);
    let extended_retention = req
        .get("cache_control")
        .and_then(|control| control.get("ttl"))
        .and_then(Value::as_str)
        == Some("1h")
        && supports_extended_cache_retention(&model);
    apply_reasoning_fields(&mut body, &req, &model, thinking_disabled);
    if let Some(max_tokens) = req.get("max_tokens").and_then(Value::as_u64)
        && max_tokens > 0
    {
        body.insert(
            "max_output_tokens".to_owned(),
            Value::Number(max_tokens.into()),
        );
    }
    drop(req);
    body.insert("model".to_owned(), Value::String(model));
    if !instructions.is_empty() {
        body.insert("instructions".to_owned(), Value::String(instructions));
    }
    body.insert("input".to_owned(), Value::Array(input));
    body.insert("store".to_owned(), Value::Bool(false));
    body.insert("stream".to_owned(), Value::Bool(streaming));
    if !tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(tools));
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }
    if let Some(choice) = tool_choice
        && (body.contains_key("tools") || choice.as_str() == Some("none"))
    {
        body.insert("tool_choice".to_owned(), choice);
    } else if body.contains_key("tools") {
        body.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
    }
    if !session_id.is_empty() {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(clamp_prompt_cache_key(session_id).to_owned()),
        );
    }
    if extended_retention {
        body.insert(
            "prompt_cache_retention".to_owned(),
            Value::String("24h".to_owned()),
        );
    }
    if supports_verb {
        body.insert("text".to_owned(), json!({ "verbosity": "low" }));
    }
    let mut out = Vec::with_capacity(messages_json.len());
    serde_json::to_writer(&mut out, &Value::Object(body))?;
    Ok(out)
}

pub fn wire_headers(mut headers: HeaderMap, hedge: bool) -> Result<HeaderMap, ClaudeError> {
    if !headers.contains_key(AUTHORIZATION)
        && let Some(api_key) = headers.remove("x-api-key")
    {
        let key = api_key
            .to_str()
            .map_err(|_| ClaudeError::Protocol("invalid x-api-key header value".into()))?
            .trim();
        if !key.is_empty() {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| ClaudeError::Protocol("invalid OpenAI authorization header".into()))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
    } else {
        headers.remove("x-api-key");
    }
    let anthropic_headers: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("anthropic-"))
        .cloned()
        .collect();
    for name in anthropic_headers {
        headers.remove(&name);
    }
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
        .entry(nanocode_http::types::header::USER_AGENT)
        .or_insert(HeaderValue::from_static(concat!(
            "nanocode/",
            env!("CARGO_PKG_VERSION")
        )));
    if hedge {
        headers.insert(HEDGE_HEADER, HeaderValue::from_static("1"));
    }
    Ok(headers)
}

pub fn stream_response(
    mut response: HttpResponse,
    credentials: Vec<String>,
    fallback_model: String,
) -> Result<ClaudeStream, ClaudeError> {
    let events = response.take_events();
    let sse = SseState::new(response.bytes_stream(), credentials, events);
    let state = OpenAiStream::new(sse, fallback_model);
    Ok(Box::pin(stream::unfold(Some(state), poll_openai_stream)))
}

async fn poll_openai_stream(
    state: Option<OpenAiStream>,
) -> Option<(Result<StreamEvent, ClaudeError>, Option<OpenAiStream>)> {
    let mut state = state?;
    loop {
        if let Some(item) = state.pending.pop_front() {
            return match item {
                Ok(StreamEvent::MessageStop) => {
                    let mut response = state.sse.response;
                    nanocode_platform::spawn(async move {
                        while let Some(Ok(_)) = response.next().await {}
                    });
                    Some((Ok(StreamEvent::MessageStop), None))
                }
                Err(error) => Some((Err(redact_error(error, &state.sse.credentials)), None)),
                Ok(event) => Some((Ok(event), Some(state))),
            };
        }
        if state.finished {
            return None;
        }
        match state.step_frame().await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => return Some((Err(redact_error(error, &state.sse.credentials)), None)),
        }
        if state.eof_flushed {
            let error = if !state.saw_any_bytes {
                ClaudeError::StreamError {
                    kind: "empty_response".to_owned(),
                    message: "OpenAI Responses returned an empty 200 stream".to_owned(),
                }
            } else {
                ClaudeError::IncompleteStream
            };
            return Some((Err(error), None));
        }
        match state.sse.response.next().await {
            Some(Ok(chunk)) => {
                if !chunk.is_empty() {
                    state.saw_any_bytes = true;
                }
                state.sse.push(&chunk);
            }
            None => {
                state.eof_flushed = true;
                if state.saw_any_bytes {
                    state.sse.push(b"\n\n");
                    continue;
                }
                return Some((
                    Err(ClaudeError::StreamError {
                        kind: "empty_response".to_owned(),
                        message: "OpenAI Responses returned an empty 200 stream".to_owned(),
                    }),
                    None,
                ));
            }
            Some(Err(error)) => return Some((Err(ClaudeError::Transport(error)), None)),
        }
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

fn apply_reasoning_fields(
    body: &mut Map<String, Value>,
    req: &Map<String, Value>,
    model: &str,
    thinking_disabled: bool,
) {
    if thinking_disabled {
        return;
    }
    let effort = req
        .get("output_config")
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)
        .filter(|effort| matches!(*effort, "low" | "medium" | "high" | "xhigh" | "max"));
    if let Some(effort) = effort {
        let reasoning = if is_gpt6_model(model) {
            json!({ "effort": effort, "context": "all_turns" })
        } else {
            json!({ "effort": effort, "summary": "auto" })
        };
        body.insert("reasoning".to_owned(), reasoning);
    }
    body.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
}

fn extract_instructions(system: Option<&Value>) -> String {
    let mut parts = Vec::new();
    match system {
        Some(Value::String(text)) => {
            if !text.starts_with(BILLING_HEADER_PREFIX) && !text.is_empty() {
                parts.push(text.as_str());
            }
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.starts_with(BILLING_HEADER_PREFIX)
                    && !text.is_empty()
                {
                    parts.push(text);
                }
            }
        }
        _ => {}
    }
    parts.join("\n\n")
}

fn translate_messages(messages: &[Value], model: &str) -> Result<Vec<Value>, ClaudeError> {
    let image_detail = image_detail_for_model(model);
    let mut input = Vec::with_capacity(messages.len());
    for (msg_idx, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = message.get("content");
        match role {
            "user" => push_user_message(&mut input, content, image_detail),
            "assistant" => push_assistant_message(&mut input, msg_idx, content)?,
            "system" => push_system_message(&mut input, content),
            _ => {}
        }
    }
    Ok(reconcile_input_items(input))
}

fn push_system_message(input: &mut Vec<Value>, content: Option<&Value>) {
    let mut items = Vec::new();
    match content {
        Some(Value::String(text)) if !text.is_empty() => {
            items.push(json!({ "type": "input_text", "text": text }));
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    items.push(json!({ "type": "input_text", "text": text }));
                }
            }
        }
        _ => {}
    }
    if !items.is_empty() {
        input.push(json!({ "role": "developer", "content": items }));
    }
}

fn push_user_message(input: &mut Vec<Value>, content: Option<&Value>, image_detail: &str) {
    match content {
        Some(Value::String(text)) if !text.is_empty() => {
            input.push(json!({
                "role": "user",
                "content": [{ "type": "input_text", "text": text }],
            }));
        }
        Some(Value::Array(blocks)) => {
            let mut pending = Vec::new();
            for block in blocks {
                push_user_block(input, &mut pending, block, image_detail);
            }
            if !pending.is_empty() {
                input.push(json!({ "role": "user", "content": pending }));
            }
        }
        _ => {}
    }
}

fn push_user_block(
    input: &mut Vec<Value>,
    pending: &mut Vec<Value>,
    block: &Value,
    image_detail: &str,
) {
    let kind = block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "text" => {
            if let Some(text) = block.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                pending.push(json!({ "type": "input_text", "text": text }));
            }
        }
        "image" => {
            if let Some(image) = translate_image_block(block, image_detail) {
                pending.push(image);
            }
        }
        "document" => {
            if block
                .get("source")
                .and_then(|source| source.get("type"))
                .and_then(Value::as_str)
                == Some("text")
                && let Some(data) = block
                    .get("source")
                    .and_then(|source| source.get("data"))
                    .and_then(Value::as_str)
                && !data.is_empty()
            {
                pending.push(json!({ "type": "input_text", "text": data }));
            }
        }
        "tool_result" => {
            if !pending.is_empty() {
                input.push(json!({
                    "role": "user",
                    "content": std::mem::take(pending),
                }));
            }
            let call_id = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let output = translate_tool_result_content(block.get("content"), image_detail);
            input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            }));
        }
        _ => {}
    }
}

fn push_assistant_message(
    input: &mut Vec<Value>,
    msg_idx: usize,
    content: Option<&Value>,
) -> Result<(), ClaudeError> {
    match content {
        Some(Value::String(text)) if !text.is_empty() => {
            input.push(assistant_text_item(msg_idx, 0, text));
        }
        Some(Value::Array(blocks)) => {
            for (block_idx, block) in blocks.iter().enumerate() {
                push_assistant_block(input, msg_idx, block_idx, block)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn push_assistant_block(
    input: &mut Vec<Value>,
    msg_idx: usize,
    block_idx: usize,
    block: &Value,
) -> Result<(), ClaudeError> {
    let kind = block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "thinking" => {
            if let Some(sig) = block.get("signature").and_then(Value::as_str)
                && let Some(raw) = sig.strip_prefix(REASONING_SIGNATURE_PREFIX)
                && let Some(item) = sanitize_reasoning_item(raw)
            {
                input.push(item);
            }
        }
        "text" => {
            if let Some(text) = block.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                input.push(assistant_text_item(msg_idx, block_idx, text));
            }
        }
        "tool_use" => {
            let call_id = block.get("id").and_then(Value::as_str).unwrap_or_default();
            let name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = match block.get("input") {
                Some(value) if !value.is_null() => serde_json::to_string(value)?,
                _ => "{}".to_owned(),
            };
            let fc_id = function_call_id(call_id, msg_idx, block_idx);
            input.push(json!({
                "type": "function_call",
                "id": fc_id,
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
            }));
        }
        "compaction" => {
            if let Some(text) = block.get("content").and_then(Value::as_str)
                && !text.is_empty()
            {
                input.push(assistant_text_item(msg_idx, block_idx, text));
            }
        }
        _ => {}
    }
    Ok(())
}

fn assistant_text_item(msg_idx: usize, block_idx: usize, text: &str) -> Value {
    let id = if sim::mutated(sim::Mutation::OpenAiIndexShiftedMessageId) {
        format!("msg_{msg_idx}_{block_idx}")
    } else {
        let digest = nanocode_digest::blake3(text.as_bytes()).to_hex();
        let prefix = digest.as_str().get(..32).unwrap_or(digest.as_str());
        format!("msg_{prefix}")
    };
    json!({
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "id": id,
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": [],
        }],
    })
}

fn function_call_id(call_id: &str, msg_idx: usize, block_idx: usize) -> String {
    let id = if call_id.starts_with("fc_") && call_id.len() <= 64 {
        call_id.to_owned()
    } else if !call_id.is_empty() && call_id.len() <= 61 {
        format!("fc_{call_id}")
    } else if !call_id.is_empty() {
        let digest = nanocode_digest::blake3(call_id.as_bytes()).to_hex();
        let prefix = digest.as_str().get(..32).unwrap_or(digest.as_str());
        format!("fc_{prefix}")
    } else {
        format!("fc_{msg_idx}_{block_idx}")
    };
    assert!(id.starts_with("fc_"));
    assert!(id.len() <= 64);
    id
}

fn sanitize_reasoning_item(raw: &str) -> Option<Value> {
    let mut item = serde_json::from_str::<Value>(raw).ok()?;
    let object = item.as_object_mut()?;
    if object.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    object.remove("status");
    if matches!(object.get("content"), Some(Value::Null)) {
        object.remove("content");
    }
    if !matches!(object.get("summary"), Some(Value::Array(_))) {
        object.insert("summary".to_owned(), Value::Array(Vec::new()));
    }
    let has_encrypted = object
        .get("encrypted_content")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    if has_encrypted {
        if object
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            object.remove("id");
        }
        return Some(item);
    }
    object.remove("encrypted_content");
    object.remove("id");
    let has_summary = object
        .get("summary")
        .and_then(Value::as_array)
        .is_some_and(|summary| !summary.is_empty());
    let has_content = object
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| !content.is_empty());
    if !has_summary && !has_content {
        return None;
    }
    Some(item)
}

fn disambiguate_item_id(id: &str, seen: &mut BTreeSet<String>, counter: &mut usize) -> String {
    if seen.insert(id.to_owned()) {
        return id.to_owned();
    }
    loop {
        *counter += 1;
        let suffix = format!("_{}", *counter);
        let max_prefix = 64usize.saturating_sub(suffix.len());
        let mut prefix: String = id.chars().take(max_prefix).collect();
        while prefix.ends_with('_') {
            prefix.pop();
        }
        let candidate = if prefix.is_empty() {
            format!("item{}", *counter)
        } else {
            format!("{prefix}{suffix}")
        };
        if seen.insert(candidate.clone()) {
            return candidate;
        }
    }
}

fn reconcile_input_items(input: Vec<Value>) -> Vec<Value> {
    let mut open_calls: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut matched_calls: BTreeSet<usize> = BTreeSet::new();
    let mut matched_outputs: BTreeSet<usize> = BTreeSet::new();

    for (idx, item) in input.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str)
                    && !call_id.is_empty()
                {
                    open_calls.entry(call_id.to_owned()).or_default().push(idx);
                }
            }
            Some("function_call_output") => {
                if let Some(call_id) = item.get("call_id").and_then(Value::as_str)
                    && let Some(indices) = open_calls.get_mut(call_id)
                    && !indices.is_empty()
                {
                    let call_idx = indices.remove(0);
                    matched_calls.insert(call_idx);
                    matched_outputs.insert(idx);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(input.len());
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut seen_call_ids: BTreeSet<String> = BTreeSet::new();
    let mut id_counter = 0usize;
    let mut pending_synthetic_outputs: Vec<String> = Vec::new();

    for (idx, mut item) in input.into_iter().enumerate() {
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if kind != "function_call" && !pending_synthetic_outputs.is_empty() {
            for call_id in pending_synthetic_outputs.drain(..) {
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": "(no output)",
                }));
            }
        }
        match kind.as_str() {
            "reasoning" => {
                if let Some(id) = item.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                    && !seen_ids.insert(id.to_owned())
                {
                    continue;
                }
                out.push(item);
            }
            "function_call" => {
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if call_id.is_empty() || !seen_call_ids.insert(call_id.clone()) {
                    continue;
                }
                if let Some(object) = item.as_object_mut()
                    && let Some(id) = object.get("id").and_then(Value::as_str).map(str::to_owned)
                    && !id.is_empty()
                {
                    let unique = disambiguate_item_id(&id, &mut seen_ids, &mut id_counter);
                    object.insert("id".to_owned(), Value::String(unique));
                }
                out.push(item);
                if !matched_calls.contains(&idx) {
                    pending_synthetic_outputs.push(call_id);
                }
            }
            "function_call_output" => {
                if matched_outputs.contains(&idx) {
                    out.push(item);
                }
            }
            _ => {
                if let Some(object) = item.as_object_mut()
                    && let Some(id) = object.get("id").and_then(Value::as_str).map(str::to_owned)
                    && !id.is_empty()
                {
                    let unique = disambiguate_item_id(&id, &mut seen_ids, &mut id_counter);
                    object.insert("id".to_owned(), Value::String(unique));
                }
                out.push(item);
            }
        }
    }

    for call_id in pending_synthetic_outputs {
        out.push(json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": "(no output)",
        }));
    }
    out
}

fn translate_image_block(block: &Value, detail: &str) -> Option<Value> {
    let source = block.get("source")?.as_object()?;
    let kind = source.get("type").and_then(Value::as_str)?;
    let image_url = match kind {
        "base64" => {
            let data = source
                .get("data")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            let media_type = source
                .get("media_type")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("image/png");
            format!("data:{media_type};base64,{data}")
        }
        "url" => source
            .get("url")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())?
            .to_owned(),
        _ => return None,
    };
    Some(json!({
        "type": "input_image",
        "image_url": image_url,
        "detail": detail,
    }))
}

fn translate_tool_result_content(content: Option<&Value>, image_detail: &str) -> Value {
    match content {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Array(blocks)) => translate_tool_result_blocks(blocks, image_detail),
        Some(other) => Value::String(other.to_string()),
    }
}

fn translate_tool_result_blocks(blocks: &[Value], image_detail: &str) -> Value {
    let has_image = blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("image"));
    if has_image {
        let mut items = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        items.push(json!({ "type": "input_text", "text": text }));
                    }
                }
                Some("image") => {
                    if let Some(image) = translate_image_block(block, image_detail) {
                        items.push(image);
                    }
                }
                _ => {
                    if let Ok(text) = serde_json::to_string(block) {
                        items.push(json!({ "type": "input_text", "text": text }));
                    }
                }
            }
        }
        return Value::Array(items);
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                parts.push(text.to_owned());
            }
        } else if let Ok(text) = serde_json::to_string(block) {
            parts.push(text);
        }
    }
    Value::String(parts.join("\n"))
}

fn is_server_tool(tool: &Map<String, Value>) -> bool {
    tool.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            SERVER_TOOL_PREFIXES
                .iter()
                .any(|prefix| kind.starts_with(prefix))
        })
}

fn translate_tools(tools: Option<&Value>) -> Vec<Value> {
    let Some(items) = tools.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if is_server_tool(obj) {
            continue;
        }
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(parameters) = obj.get("input_schema") else {
            continue;
        };
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        out.push(json!({
            "type": "function",
            "name": name,
            "description": description,
            "parameters": parameters,
            "strict": false,
        }));
    }
    out
}

fn translate_tool_choice(choice: Option<&Value>) -> Option<Value> {
    let obj = choice?.as_object()?;
    match obj.get("type").and_then(Value::as_str)? {
        "auto" => Some(Value::String("auto".to_owned())),
        "any" => Some(Value::String("required".to_owned())),
        "none" => Some(Value::String("none".to_owned())),
        "tool" => {
            let name = obj.get("name").and_then(Value::as_str)?;
            Some(json!({ "type": "function", "name": name }))
        }
        _ => None,
    }
}

struct OpenAiStream {
    sse: SseState,
    fallback_model: String,
    response_id: String,
    response_model: String,
    started: bool,
    finished: bool,
    saw_any_bytes: bool,
    eof_flushed: bool,
    next_block_index: usize,
    active_text_block: Option<usize>,
    active_thinking_block: Option<usize>,
    active_tool_block: Option<usize>,
    tool_by_output: BTreeMap<u64, usize>,
    tool_by_item_id: BTreeMap<String, usize>,
    tool_emitted_args: BTreeMap<usize, bool>,
    open_blocks: BTreeMap<usize, ()>,
    seen_reasoning_ids: BTreeSet<String>,
    saw_tool_use: bool,
    saw_refusal: bool,
    saw_refusal_delta: bool,
    saw_text_delta: bool,
    pending: VecDeque<Result<StreamEvent, ClaudeError>>,
}

impl OpenAiStream {
    fn new(sse: SseState, fallback_model: String) -> Self {
        Self {
            sse,
            response_model: fallback_model.clone(),
            fallback_model,
            response_id: String::new(),
            started: false,
            finished: false,
            saw_any_bytes: false,
            eof_flushed: false,
            next_block_index: 0,
            active_text_block: None,
            active_thinking_block: None,
            active_tool_block: None,
            tool_by_output: BTreeMap::new(),
            tool_by_item_id: BTreeMap::new(),
            tool_emitted_args: BTreeMap::new(),
            open_blocks: BTreeMap::new(),
            seen_reasoning_ids: BTreeSet::new(),
            saw_tool_use: false,
            saw_refusal: false,
            saw_refusal_delta: false,
            saw_text_delta: false,
            pending: VecDeque::new(),
        }
    }

    async fn step_frame(&mut self) -> Result<bool, ClaudeError> {
        let Some(frame) = self.sse.pop_frame()? else {
            return Ok(false);
        };
        if let Some(handled) = self.sse.handled_event(&frame)? {
            handled
                .await
                .map_err(|error| ClaudeError::Transport(error.into()))?;
            return Ok(true);
        }
        let raw = self.sse.frame_data(&frame)?.trim().to_owned();
        if !raw.is_empty() && raw != "[DONE]" {
            self.handle_event(&raw)?;
        }
        Ok(true)
    }

    fn update_response_meta(&mut self, response: Option<&Value>) {
        let Some(resp) = response else {
            return;
        };
        if let Some(id) = resp.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            id.clone_into(&mut self.response_id);
        }
        if let Some(model) = resp.get("model").and_then(Value::as_str)
            && !model.is_empty()
        {
            model.clone_into(&mut self.response_model);
        }
    }

    fn ensure_started(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        let model = if self.response_model.is_empty() {
            self.fallback_model.clone()
        } else {
            self.response_model.clone()
        };
        self.pending.push_back(Ok(StreamEvent::MessageStart {
            message: MessageResponse {
                id: self.response_id.clone(),
                role: Role::Assistant,
                model,
                content: Vec::new(),
                stop_reason: None,
                stop_details: None,
                usage: Usage::default(),
                container: None,
            },
        }));
    }

    fn allocate_block(&mut self, content_block: ContentBlock) -> usize {
        self.ensure_started();
        let index = self.next_block_index;
        self.next_block_index = self.next_block_index.saturating_add(1);
        self.open_blocks.insert(index, ());
        self.pending.push_back(Ok(StreamEvent::ContentBlockStart {
            index,
            content_block,
        }));
        index
    }

    fn ensure_thinking_block(&mut self) -> usize {
        if let Some(index) = self.active_thinking_block {
            return index;
        }
        let index = self.allocate_block(ContentBlock::Thinking {
            thinking: String::new(),
            signature: String::new(),
            extra: BTreeMap::new(),
        });
        self.active_thinking_block = Some(index);
        index
    }

    fn ensure_text_block(&mut self) -> usize {
        if let Some(index) = self.active_text_block {
            return index;
        }
        let index = self.allocate_block(ContentBlock::Text {
            text: String::new(),
            extra: BTreeMap::new(),
        });
        self.active_text_block = Some(index);
        index
    }

    fn open_tool_block(
        &mut self,
        output_index: Option<u64>,
        item_id: Option<&str>,
        call_id: String,
        name: String,
    ) -> usize {
        let index = self.allocate_block(ContentBlock::ToolUse {
            id: call_id,
            name,
            input: RawInput::empty_object(),
            extra: BTreeMap::new(),
        });
        self.saw_tool_use = true;
        self.active_tool_block = Some(index);
        if let Some(output_index) = output_index {
            self.tool_by_output.insert(output_index, index);
        }
        if let Some(item_id) = item_id
            && !item_id.is_empty()
        {
            self.tool_by_item_id.insert(item_id.to_owned(), index);
        }
        index
    }

    fn close_block(&mut self, index: usize) {
        if self.open_blocks.remove(&index).is_some() {
            if self.active_text_block == Some(index) {
                self.active_text_block = None;
            }
            if self.active_thinking_block == Some(index) {
                self.active_thinking_block = None;
            }
            if self.active_tool_block == Some(index) {
                self.active_tool_block = None;
            }
            self.tool_by_output.retain(|_, block| *block != index);
            self.tool_by_item_id.retain(|_, block| *block != index);
            self.pending
                .push_back(Ok(StreamEvent::ContentBlockStop { index }));
        }
    }

    fn close_all_open_blocks(&mut self) {
        let open: Vec<usize> = self.open_blocks.keys().copied().collect();
        for index in open {
            self.close_block(index);
        }
    }

    fn emit_text_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let index = self.ensure_text_block();
        self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
            index,
            delta: ContentDelta::TextDelta {
                text: text.to_owned(),
            },
        }));
    }

    fn emit_thinking_delta(&mut self, thinking: &str) {
        if thinking.is_empty() {
            return;
        }
        let index = self.ensure_thinking_block();
        self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
            index,
            delta: ContentDelta::ThinkingDelta {
                thinking: thinking.to_owned(),
            },
        }));
    }

    fn find_tool_block(&self, output_index: Option<u64>, item_id: Option<&str>) -> Option<usize> {
        output_index
            .and_then(|idx| self.tool_by_output.get(&idx).copied())
            .or_else(|| item_id.and_then(|id| self.tool_by_item_id.get(id).copied()))
            .or(self.active_tool_block)
            .filter(|index| self.open_blocks.contains_key(index))
    }

    fn handle_event(&mut self, raw: &str) -> Result<(), ClaudeError> {
        let event: Value = serde_json::from_str(raw)?;
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "response.created" => {
                self.update_response_meta(event.get("response"));
                self.ensure_started();
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta"
            | "response.reasoning_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                    self.emit_thinking_delta(delta);
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.saw_text_delta = true;
                    self.emit_text_delta(delta);
                }
            }
            "response.output_text.done" => {
                if !self.saw_text_delta
                    && let Some(text) = event.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.saw_text_delta = true;
                    self.emit_text_delta(text);
                }
            }
            "response.content_part.added" | "response.refusal.delta" | "response.refusal.done" => {
                self.handle_refusal_event(kind, &event)
            }
            "response.output_item.added" => self.handle_item_added(&event),
            "response.function_call_arguments.delta" => self.handle_function_args_delta(&event),
            "response.output_item.done" => self.handle_item_done(&event)?,
            "response.completed" | "response.done" | "response.incomplete" => {
                self.handle_completed(&event)?
            }
            "response.failed" | "error" => return Err(extract_stream_error(&event)),
            _ => {}
        }
        Ok(())
    }

    fn handle_refusal_event(&mut self, kind: &str, event: &Value) {
        match kind {
            "response.content_part.added" => {
                if let Some(part) = event.get("part")
                    && part.get("type").and_then(Value::as_str) == Some("refusal")
                {
                    self.saw_refusal = true;
                    if let Some(text) = part.get("refusal").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        self.saw_refusal_delta = true;
                        self.emit_text_delta(text);
                    }
                }
            }
            "response.refusal.delta" => {
                self.saw_refusal = true;
                if let Some(delta) = event.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.saw_refusal_delta = true;
                    self.emit_text_delta(delta);
                }
            }
            "response.refusal.done" => {
                self.saw_refusal = true;
                if !self.saw_refusal_delta
                    && let Some(text) = event.get("refusal").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.saw_refusal_delta = true;
                    self.emit_text_delta(text);
                }
            }
            _ => {}
        }
    }

    fn handle_item_added(&mut self, event: &Value) {
        let Some(item) = event.get("item") else {
            return;
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let output_index = event.get("output_index").and_then(Value::as_u64);
        let item_id = item.get("id").and_then(Value::as_str);
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .or(item_id)
            .filter(|id| !id.is_empty())
            .map_or_else(|| format!("call_{}", self.next_block_index), str::to_owned);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.open_tool_block(output_index, item_id, call_id, name);
    }

    fn handle_function_args_delta(&mut self, event: &Value) {
        let Some(delta) = event.get("delta").and_then(Value::as_str) else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        let output_index = event.get("output_index").and_then(Value::as_u64);
        let item_id = event.get("item_id").and_then(Value::as_str);
        if let Some(index) = self.find_tool_block(output_index, item_id) {
            self.tool_emitted_args.insert(index, true);
            self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                index,
                delta: ContentDelta::InputJsonDelta {
                    partial_json: delta.to_owned(),
                },
            }));
        }
    }

    fn handle_item_done(&mut self, event: &Value) -> Result<(), ClaudeError> {
        let Some(item) = event.get("item") else {
            return Ok(());
        };
        let output_index = event.get("output_index").and_then(Value::as_u64);
        self.emit_done_item(output_index, item)
    }

    fn emit_done_item(
        &mut self,
        output_index: Option<u64>,
        item: &Value,
    ) -> Result<(), ClaudeError> {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                if let Some(id) = item.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                    && !self.seen_reasoning_ids.insert(id.to_owned())
                {
                    return Ok(());
                }
                let json = serde_json::to_string(item)?;
                let index = self.ensure_thinking_block();
                self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                    index,
                    delta: ContentDelta::SignatureDelta {
                        signature: format!("{REASONING_SIGNATURE_PREFIX}{json}"),
                    },
                }));
                self.close_block(index);
            }
            Some("function_call") => self.emit_done_function_call(output_index, item),
            Some("message") => self.emit_done_message(item),
            _ => {}
        }
        Ok(())
    }

    fn emit_done_function_call(&mut self, output_index: Option<u64>, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str);
        let index = if let Some(index) = self.find_tool_block(output_index, item_id) {
            index
        } else {
            let call_id = item
                .get("call_id")
                .and_then(Value::as_str)
                .or(item_id)
                .filter(|id| !id.is_empty())
                .map_or_else(|| format!("call_{}", self.next_block_index), str::to_owned);
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            self.open_tool_block(output_index, item_id, call_id, name)
        };
        if !self.tool_emitted_args.get(&index).copied().unwrap_or(false)
            && let Some(arguments) = item.get("arguments").and_then(Value::as_str)
            && !arguments.is_empty()
        {
            self.tool_emitted_args.insert(index, true);
            self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                index,
                delta: ContentDelta::InputJsonDelta {
                    partial_json: arguments.to_owned(),
                },
            }));
        }
        self.close_block(index);
    }

    fn emit_done_message(&mut self, item: &Value) {
        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for part in parts {
                if part.get("type").and_then(Value::as_str) == Some("refusal") {
                    self.saw_refusal = true;
                }
            }
            if !self.saw_text_delta && !self.saw_refusal_delta {
                for part in parts {
                    match part.get("type").and_then(Value::as_str) {
                        Some("output_text") => {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                self.emit_text_delta(text);
                            }
                        }
                        Some("refusal") => {
                            if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                                self.emit_text_delta(text);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(index) = self.active_text_block {
            self.close_block(index);
        }
        self.saw_text_delta = false;
        self.saw_refusal_delta = false;
    }

    fn handle_completed(&mut self, event: &Value) -> Result<(), ClaudeError> {
        let resp = event.get("response");
        self.update_response_meta(resp);
        self.ensure_started();
        self.reconcile_completed_output(resp)?;
        self.close_all_open_blocks();
        let usage = extract_usage_delta(resp);
        let incomplete_reason = resp
            .and_then(|value| value.get("incomplete_details"))
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str);
        let stop_reason = if self.saw_refusal || incomplete_reason == Some("content_filter") {
            StopReason::Refusal
        } else if incomplete_reason == Some("max_output_tokens") {
            StopReason::MaxTokens
        } else if self.saw_tool_use {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        self.pending.push_back(Ok(StreamEvent::MessageDelta {
            delta: MessageChange {
                stop_reason: Some(stop_reason),
                stop_details: None,
                container: None,
            },
            usage,
        }));
        self.pending.push_back(Ok(StreamEvent::MessageStop));
        self.finished = true;
        Ok(())
    }

    fn reconcile_completed_output(&mut self, resp: Option<&Value>) -> Result<(), ClaudeError> {
        let Some(output) = resp
            .and_then(|value| value.get("output"))
            .and_then(Value::as_array)
        else {
            return Ok(());
        };
        if self.next_block_index == 0 {
            for (index, item) in output.iter().enumerate() {
                self.emit_done_item(u64::try_from(index).ok(), item)?;
            }
            return Ok(());
        }
        for item in output {
            if let Some(parts) = item.get("content").and_then(Value::as_array)
                && parts
                    .iter()
                    .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
            {
                self.saw_refusal = true;
            }
        }
        Ok(())
    }
}

fn extract_usage_delta(resp: Option<&Value>) -> UsageDelta {
    let usage = resp.and_then(|value| value.get("usage"));
    let total_input = usage
        .and_then(|value| value.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .and_then(|value| value.get("input_tokens_details"))
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input_tokens = total_input.saturating_sub(cached);
    let output_tokens = usage
        .and_then(|value| value.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .and_then(|value| value.get("output_tokens_details"))
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    UsageDelta {
        input_tokens: Some(input_tokens),
        cache_read_input_tokens: Some(cached),
        cache_creation_input_tokens: Some(0),
        output_tokens: Some(output_tokens),
        reasoning_output_tokens: Some(reasoning_tokens),
        cost: None,
        iterations: Vec::new(),
    }
}

fn extract_stream_error(event: &Value) -> ClaudeError {
    let error = event
        .get("response")
        .and_then(|response| response.get("error"))
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    let raw_kind = error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
        .unwrap_or("api_error");
    let kind = match raw_kind {
        "rate_limit_exceeded" => "rate_limit_error".to_owned(),
        "server_error" => "api_error".to_owned(),
        other => other.to_owned(),
    };
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map_or_else(|| error.to_string(), str::to_owned);
    ClaudeError::StreamError { kind, message }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanocode_http::types::StatusCode;

    #[test]
    fn body_includes_reasoning_context_and_text_verbosity() {
        let req = json!({
            "model": "gpt-6.2-sol",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hello"}],
            "output_config": {"effort": "high"}
        });
        let raw = serde_json::to_vec(&req).expect("serialize request");
        let built = build_request_body(&raw, "sess_1", true).expect("request body builds");
        let body: Value = serde_json::from_slice(&built).expect("parse built body");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["context"], "all_turns");
        assert!(body["reasoning"].get("summary").is_none());
        assert_eq!(body["text"]["verbosity"], "low");
    }

    #[test]
    fn stream_response_accepts_non_sse_content_type_header() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6.2-sol\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6.2-sol\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let response = HttpResponse::new(
            StatusCode::OK,
            headers,
            Box::pin(stream::iter([Ok(sse.as_bytes().to_vec())])),
        );
        let stream = stream_response(response, Vec::new(), "gpt-6.2-sol".to_owned())
            .expect("stream_response should not reject non-SSE content-type header");
        drop(stream);
    }

    #[test]
    fn api_key_gpt6_sets_verbosity_all_turns_and_original_image_detail() {
        let req = json!({
            "model": "gpt-6.2-astra",
            "max_tokens": 128000,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "inspect"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]
            }],
            "output_config": {"effort": "max"}
        });
        let raw = serde_json::to_vec(&req).expect("serialize request");
        let built = build_request_body(&raw, "sess_api", false).expect("request body builds");
        let body: Value = serde_json::from_slice(&built).expect("parse built body");
        assert_eq!(body["text"]["verbosity"], "low");
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["reasoning"]["context"], "all_turns");
        assert!(body["reasoning"].get("summary").is_none());
        assert_eq!(body["max_output_tokens"], 128000);
        let img = body["input"][0]["content"][1].clone();
        assert_eq!(img["detail"], "original");
    }

    #[test]
    fn effort_matrix_maps_medium_high_xhigh_for_gpt62_models() {
        for model in ["gpt-6.2-astra", "gpt-6.2-sol"] {
            for effort in ["medium", "high", "xhigh"] {
                let req = json!({
                    "model": model,
                    "max_tokens": 16_384,
                    "messages": [{"role": "user", "content": "solve the task"}],
                    "thinking": {"type": "adaptive", "display": "omitted"},
                    "output_config": {"effort": effort}
                });
                let raw = serde_json::to_vec(&req).expect("serialize request");
                let built =
                    build_request_body(&raw, "sess_effort", true).expect("request body builds");
                let body: Value = serde_json::from_slice(&built).expect("parse built body");
                assert_eq!(body["model"], model);
                assert_eq!(body["reasoning"]["effort"], effort);
                assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
            }
        }
    }

    #[test]
    fn prompt_cache_key_clamps_to_64_bytes_on_utf8_boundary() {
        let req = json!({
            "model": "gpt-6.2-astra",
            "max_tokens": 16_384,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let raw = serde_json::to_vec(&req).expect("serialize request");
        let long_ascii = "a".repeat(90);
        let built = build_request_body(&raw, &long_ascii, false).expect("request body builds");
        let body: Value = serde_json::from_slice(&built).expect("parse built body");
        assert_eq!(body["prompt_cache_key"].as_str().map(str::len), Some(64));

        let mut utf8_boundary = "x".repeat(63);
        utf8_boundary.push('é');
        utf8_boundary.push_str("tail");
        let built_utf8 =
            build_request_body(&raw, &utf8_boundary, false).expect("utf8 request body builds");
        let body_utf8: Value = serde_json::from_slice(&built_utf8).expect("parse utf8 body");
        assert_eq!(body_utf8["prompt_cache_key"], "x".repeat(63));
    }
}
