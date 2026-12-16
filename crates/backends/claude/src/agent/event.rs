use super::telemetry::CallTiming;
use crate::{CacheTtl, StopReason, ToolResultContent};
use nanocode_agent_core::{CostStatus, EstimatedUsdCost, hedge::HedgeOutcome, input::PromptInput};
use nanocode_types::preview;
use serde::{Serialize, Serializer, ser::SerializeMap as _};
use serde_json::Value;
use std::borrow::Cow;

#[derive(Serialize)]
pub(super) struct InTurn<'a, T> {
    #[serde(flatten)]
    pub(super) payload: T,
    pub(super) turn_id: &'a str,
}

#[derive(Serialize)]
pub(super) struct InputAccepted<'a> {
    pub(super) session_id: &'a str,
    pub(super) turn_id: &'a str,
    pub(super) item_id: String,
    pub(super) kind: &'static str,
    pub(super) request_id: Option<&'a str>,
    pub(super) input: &'a PromptInput,
}

#[derive(Serialize)]
pub(super) struct RunStarted<'a> {
    pub(super) mode: &'static str,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    pub(super) transport: &'static str,
    pub(super) orchestration: &'static str,
    pub(super) websocket_url: &'static str,
    pub(super) workspace: &'a str,
    pub(super) instruction_bytes: usize,
}

#[derive(Serialize)]
pub(super) struct RunFinished<'a> {
    pub(super) status: &'static str,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    pub(super) transport: &'static str,
    pub(super) orchestration: &'static str,
    pub(super) duration_ms: u64,
    pub(super) duration_ns: u64,
    pub(super) estimated_cost: Option<&'a EstimatedUsdCost>,
    pub(super) cost_usd: Option<f64>,
    pub(super) cost_status: CostStatus,
}

#[derive(Serialize)]
pub(super) struct ModelCallStarted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'a str,
    pub(super) effort: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cache_ttl: Option<CacheTtl>,
}

#[derive(Serialize)]
pub(super) struct ModelCallCompleted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) response_id: &'a str,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) status: StopReason,
    pub(super) duration_ns: u64,
    pub(super) time_to_first_event_ns: u64,
    pub(super) time_to_first_output_ns: Option<u64>,
    pub(super) time_to_dispatch_ns: Option<u64>,
    pub(super) tool_calls: usize,
    pub(super) usage: ModelCallUsage,
    pub(super) speed: &'static str,
    pub(super) timing: CallTiming,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message_thread: Option<MessageThread>,
    #[serde(skip_serializing_if = "HedgeOutcome::unneeded")]
    pub(super) hedge: HedgeOutcome,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(super) tool_results: &'a [String],
}

#[derive(Serialize)]
pub(super) struct ModelCallUsage {
    pub(super) input_tokens: u64,
    pub(super) input_tokens_details: InputTokensDetails,
    pub(super) output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) output_tokens_details: Option<OutputTokensDetails>,
    pub(super) total_tokens: u64,
}

#[derive(Serialize)]
pub(super) struct OutputTokensDetails {
    pub(super) reasoning_tokens: u64,
}

#[derive(Serialize)]
pub(super) struct InputTokensDetails {
    pub(super) cached_tokens: u64,
    pub(super) cache_write_tokens: u64,
}

#[derive(Serialize)]
pub(super) struct MessageThread {
    pub(super) mode: &'static str,
    pub(super) create_reason: Option<&'static str>,
}

#[derive(Serialize)]
pub(super) struct AssistantMessage<'a> {
    pub(super) model_call_index: u32,
    pub(super) item_id: &'a str,
    pub(super) phase: Option<&'a str>,
    pub(super) text: &'a str,
    pub(super) citations: &'a [Value],
}

/// The value a shared event encodes in place of the value it splices in: a string no event
/// field holds, whose encoding (quotes included) cannot appear inside another string.
const SPLICED: &str = "\0nanocode:spliced\0";

pub(super) fn spliced_arguments() -> Value {
    Value::String(SPLICED.into())
}

pub(super) const fn spliced_placeholder() -> &'static str {
    r#""\u0000nanocode:spliced\u0000""#
}

#[derive(Serialize)]
pub(super) struct ToolCall<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) arguments: Cow<'a, Value>,
    pub(super) model_call_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_call_id: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}

impl<'a> ToolCall<'a> {
    pub(super) fn nested(
        call_id: &'a str,
        tool: &'a str,
        input: Option<&'a Value>,
        model_call_index: u32,
        parent: &'a Value,
    ) -> Self {
        let (arguments, original_bytes) = match input {
            None => (Cow::Owned(Value::Null), None),
            Some(input) => match preview::shortened(input) {
                Some((arguments, size)) => (Cow::Owned(arguments), Some(size)),
                None => (Cow::Borrowed(input), None),
            },
        };
        Self {
            call_id,
            tool,
            arguments,
            model_call_index,
            parent_call_id: Some(parent),
            truncated: original_bytes.map(|_| true),
            original_bytes,
        }
    }
}

#[derive(Serialize)]
struct Text<T> {
    text: T,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Shown<'a> {
    Text(&'a str),
    ContentBlocks(Vec<Value>),
}

#[derive(Serialize)]
struct CodeSummary<'a> {
    origin_call_id: Option<&'a Value>,
    nested_call_count: usize,
    running: Option<&'a Value>,
}

struct Metadata<'a>(Option<&'a Value>);

impl Serialize for Metadata<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(Value::Object(object)) if object.contains_key("_nanocode_code") => {
                let mut map = serializer.serialize_map(Some(object.len()))?;
                for (key, value) in object {
                    let calls = value
                        .get("calls")
                        .and_then(Value::as_array)
                        .filter(|_| key == "_nanocode_code");
                    match calls {
                        Some(calls) => map.serialize_entry(
                            key,
                            &CodeSummary {
                                origin_call_id: value.get("origin_call_id"),
                                nested_call_count: calls.len(),
                                running: value.get("running"),
                            },
                        )?,
                        None => map.serialize_entry(key, value)?,
                    }
                }
                map.end()
            }
            Some(value) if preview::encoded_len(value) > preview::RESULT_BYTES => {
                serializer.serialize_unit()
            }
            Some(value) => sanitize_event_value(value).serialize(serializer),
            None => serializer.serialize_none(),
        }
    }
}

fn redact_base64_data_url(url: &str) -> Option<(String, usize)> {
    if url.len() < 5 || !url.is_char_boundary(5) || !url[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = &url[5..];
    let marker = rest
        .as_bytes()
        .windows(8)
        .position(|window| window.eq_ignore_ascii_case(b";base64,"))?;
    let media_type = &rest[..marker];
    let data = &rest[marker + 8..];
    let data_len = data.len();
    if data_len <= 256 {
        return None;
    }
    Some((
        format!("data:{media_type};base64,[omitted base64: {data_len} bytes]"),
        data_len,
    ))
}

fn needs_event_sanitization(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(needs_event_sanitization),
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get("source").and_then(Value::as_object)
                && source.get("type").and_then(Value::as_str) == Some("base64")
                && source
                    .get("data")
                    .and_then(Value::as_str)
                    .is_some_and(|data| data.len() > 256)
            {
                return true;
            }
            if object
                .get("image_url")
                .and_then(Value::as_str)
                .and_then(redact_base64_data_url)
                .is_some()
            {
                return true;
            }
            object.values().any(needs_event_sanitization)
        }
        _ => false,
    }
}

fn sanitize_event_value_in_place(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= sanitize_event_value_in_place(item);
            }
            changed
        }
        Value::Object(object) => {
            let mut changed = false;
            if object.get("type").and_then(Value::as_str) == Some("image")
                && let Some(source) = object.get_mut("source").and_then(Value::as_object_mut)
                && source.get("type").and_then(Value::as_str) == Some("base64")
                && let Some(data_len) = source
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .filter(|len| *len > 256)
            {
                source.insert(
                    "data".to_owned(),
                    Value::String(format!("[omitted base64: {data_len} bytes]")),
                );
                source.insert("encoded_bytes".to_owned(), Value::from(data_len));
                changed = true;
            }
            if let Some((redacted, data_len)) = object
                .get("image_url")
                .and_then(Value::as_str)
                .and_then(redact_base64_data_url)
            {
                object.insert("image_url".to_owned(), Value::String(redacted));
                object.insert("encoded_bytes".to_owned(), Value::from(data_len));
                changed = true;
            }
            for (key, child) in object.iter_mut() {
                if key != "image_url" {
                    changed |= sanitize_event_value_in_place(child);
                }
            }
            changed
        }
        _ => false,
    }
}

fn sanitize_event_value<'a>(value: &'a Value) -> Cow<'a, Value> {
    if !needs_event_sanitization(value) {
        return Cow::Borrowed(value);
    }
    let mut sanitized = value.clone();
    sanitize_event_value_in_place(&mut sanitized);
    Cow::Owned(sanitized)
}

pub(super) fn sanitize_event_blocks(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .cloned()
        .map(|mut block| {
            sanitize_event_value_in_place(&mut block);
            block
        })
        .collect()
}

fn encoded_len(value: Option<&Value>) -> usize {
    value.map_or(0, preview::encoded_len)
}

fn image_reference(value: Option<&Value>) -> Value {
    let mut reference = value.map_or(Value::Null, preview::image_reference);
    sanitize_event_value_in_place(&mut reference);
    reference
}

#[derive(Serialize)]
pub(super) struct ToolResult<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_bytes: Option<usize>,
    result: Shown<'a>,
    structured_result: Cow<'a, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result_bytes: Option<usize>,
    metadata: Metadata<'a>,
    call_id: &'a str,
    tool: &'a str,
    status: &'static str,
    duration_ns: u64,
    started_after_ns: Option<u64>,
}

pub(super) struct Call<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) status: &'static str,
    pub(super) duration_ns: u64,
}

impl<'a> ToolResult<'a> {
    pub(super) fn new(
        call: Call<'a>,
        content: &'a ToolResultContent,
        original_bytes: Option<usize>,
        code_truncated: bool,
        structured_result: Option<&'a Value>,
        metadata: Option<&'a Value>,
    ) -> Self {
        let sanitized_structured = structured_result.map(sanitize_event_value);
        let structured_len = encoded_len(sanitized_structured.as_deref());
        let large = structured_len > preview::RESULT_BYTES;
        Self {
            truncated: (original_bytes.is_some() || code_truncated).then_some(true),
            original_bytes,
            result: match content {
                ToolResultContent::Text(text) => Shown::Text(text),
                ToolResultContent::Blocks(blocks) => {
                    Shown::ContentBlocks(sanitize_event_blocks(blocks))
                }
            },
            structured_result: if large {
                Cow::Owned(image_reference(structured_result))
            } else {
                sanitized_structured.unwrap_or(Cow::Owned(Value::Null))
            },
            structured_result_truncated: large.then_some(true),
            structured_result_bytes: large.then_some(structured_len),
            metadata: Metadata(metadata),
            call_id: call.call_id,
            tool: call.tool,
            status: call.status,
            duration_ns: call.duration_ns,
            started_after_ns: None,
        }
    }
}

#[derive(Serialize)]
pub(super) struct NestedToolResult<'a> {
    result: Text<Cow<'a, Value>>,
    structured_result: Cow<'a, Value>,
    metadata: Option<Cow<'a, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_bytes: Option<Cow<'a, Value>>,
    call_id: &'a str,
    tool: &'a str,
    status: &'static str,
    duration_ns: Option<&'a Value>,
    started_after_ns: Option<&'a Value>,
    parent_call_id: &'a Value,
}

impl<'a> NestedToolResult<'a> {
    pub(super) fn new(call_id: &'a str, tool: &'a str, call: &'a Value, parent: &'a Value) -> Self {
        let output = call.get("output");
        let structured = call.get("structured_result");
        let metadata = call.get("metadata");
        let host_truncated = call.get("event_truncated").and_then(Value::as_bool) == Some(true);
        let duplicate = structured.is_some_and(|value| {
            output.and_then(Value::as_str).is_some_and(|text| {
                text.len() == encoded_len(Some(value))
                    && serde_json::from_str::<Value>(text).ok().as_ref() == Some(value)
            })
        });
        let sanitized_structured = structured.map(sanitize_event_value);
        let sanitized_output =
            if duplicate && let Some(Cow::Owned(sanitized)) = &sanitized_structured {
                Some(Cow::Owned(Value::String(sanitized.to_string())))
            } else {
                output.map(sanitize_event_value)
            };
        let sanitized_metadata = metadata.map(sanitize_event_value);
        let size = encoded_len(sanitized_output.as_deref())
            + if duplicate {
                0
            } else {
                encoded_len(sanitized_structured.as_deref())
            }
            + encoded_len(sanitized_metadata.as_deref());
        let whole = host_truncated || size <= preview::RESULT_BYTES;
        let borrowed =
            |value: Option<&'a Value>| value.map_or(Cow::Owned(Value::Null), Cow::Borrowed);
        Self {
            result: Text {
                text: if whole {
                    sanitized_output.unwrap_or(Cow::Owned(Value::Null))
                } else {
                    let text = match sanitized_output.as_deref() {
                        Some(Value::String(text)) => Cow::Borrowed(text.as_str()),
                        Some(value) if !value.is_null() => Cow::Owned(value.to_string()),
                        _ => Cow::Owned(
                            sanitized_structured
                                .as_deref()
                                .map(Value::to_string)
                                .unwrap_or_default(),
                        ),
                    };
                    Cow::Owned(Value::String(
                        preview::utf8_prefix(&text, preview::PREVIEW_BYTES).to_owned(),
                    ))
                },
            },
            structured_result: if whole {
                sanitized_structured.unwrap_or(Cow::Owned(Value::Null))
            } else {
                Cow::Owned(image_reference(structured))
            },
            metadata: sanitized_metadata
                .filter(|meta| whole || encoded_len(Some(meta)) <= preview::METADATA_BYTES),
            truncated: (host_truncated || !whole).then_some(true),
            original_bytes: if host_truncated {
                Some(borrowed(call.get("event_original_bytes")))
            } else if whole {
                None
            } else {
                Some(Cow::Owned(Value::from(size)))
            },
            call_id,
            tool,
            status: if call.get("success").and_then(Value::as_bool) == Some(true) {
                "completed"
            } else {
                "failed"
            },
            duration_ns: call.get("duration_ns"),
            started_after_ns: call.get("started_after_ns"),
            parent_call_id: parent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_event_blocks_redacts_large_base64_images_without_mutating_small_blocks() {
        let payload = "A".repeat(200_000);
        let blocks = vec![
            json!({"type": "text", "text": "screenshot captured"}),
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": payload,
                }
            }),
        ];
        let sanitized = sanitize_event_blocks(&blocks);
        let encoded = serde_json::to_string(&sanitized).unwrap();
        assert!(
            encoded.len() < 512,
            "expected compact event payload, got {} bytes",
            encoded.len()
        );
        assert!(!encoded.contains("AAAAAAAAAAAA"));
        assert_eq!(sanitized[0]["text"], "screenshot captured");
        assert_eq!(sanitized[1]["source"]["media_type"], "image/png");
        assert_eq!(sanitized[1]["source"]["encoded_bytes"], 200_000);
    }

    #[test]
    fn sanitize_event_blocks_redacts_large_input_image_data_urls_and_keeps_small_or_non_data() {
        let payload = "A".repeat(200_000);
        let blocks = vec![
            json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{payload}"),
                "detail": "auto",
            }),
            json!({
                "type": "input_image",
                "image_url": "data:image/png;base64,iVBORw0KGgo=",
                "detail": "auto",
            }),
            json!({
                "type": "input_image",
                "image_url": "https://example.com/screenshot.png",
                "detail": "high",
            }),
            json!({
                "type": "input_image",
                "image_url": "nanocode-blob://image/png;abc123",
                "detail": "auto",
            }),
        ];
        let sanitized = sanitize_event_blocks(&blocks);
        let encoded = serde_json::to_string(&sanitized).unwrap();
        assert!(encoded.len() < 1024, "got {} bytes", encoded.len());
        assert!(!encoded.contains("AAAAAAAAAAAA"));

        assert_eq!(
            sanitized[0]["image_url"],
            "data:image/png;base64,[omitted base64: 200000 bytes]"
        );
        assert_eq!(sanitized[0]["encoded_bytes"], 200_000);
        assert_eq!(sanitized[0]["detail"], "auto");

        assert_eq!(
            sanitized[1]["image_url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert!(sanitized[1].get("encoded_bytes").is_none());

        assert_eq!(
            sanitized[2]["image_url"],
            "https://example.com/screenshot.png"
        );
        assert!(sanitized[2].get("encoded_bytes").is_none());

        assert_eq!(
            sanitized[3]["image_url"],
            "nanocode-blob://image/png;abc123"
        );
        assert!(sanitized[3].get("encoded_bytes").is_none());

        assert_eq!(
            blocks[0]["image_url"].as_str().unwrap().len(),
            "data:image/png;base64,".len() + 200_000
        );
    }

    #[test]
    fn top_level_and_nested_tool_results_redact_large_input_image_without_mutating_inputs() {
        let payload = "B".repeat(765_000);
        let data_url = format!("data:image/png;base64,{payload}");

        let content = ToolResultContent::Blocks(vec![json!({
            "type": "input_image",
            "image_url": data_url.clone(),
            "detail": "auto",
        })]);
        let structured = json!({
            "image_url": data_url.clone(),
            "note": "x".repeat(40_000),
        });
        let top = ToolResult::new(
            Call {
                call_id: "call_top",
                tool: "exec",
                status: "completed",
                duration_ns: 10,
            },
            &content,
            None,
            false,
            Some(&structured),
            None,
        );
        let top_json = serde_json::to_value(&top).unwrap();
        let top_encoded = serde_json::to_string(&top_json).unwrap();
        assert!(top_encoded.len() < 1024, "got {} bytes", top_encoded.len());
        assert!(!top_encoded.contains("BBBBBBBBBBBB"));
        assert_eq!(
            top_json["result"]["content_blocks"][0]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(
            top_json["result"]["content_blocks"][0]["encoded_bytes"],
            765_000
        );
        assert_eq!(
            top_json["structured_result"]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(top_json["structured_result"]["encoded_bytes"], 765_000);

        let nested_call = json!({
            "call_id": "nested_1",
            "name": "Read",
            "output": [{
                "type": "input_image",
                "image_url": data_url.clone(),
                "detail": "auto",
            }],
            "structured_result": {
                "content": [{
                    "type": "input_image",
                    "image_url": data_url.clone(),
                    "detail": "auto",
                }]
            },
            "success": true,
            "duration_ns": 5,
            "started_after_ns": 1,
        });
        let parent = json!("call_top");
        let nested = NestedToolResult::new("nested_1", "Read", &nested_call, &parent);
        let nested_json = serde_json::to_value(&nested).unwrap();
        let nested_encoded = serde_json::to_string(&nested_json).unwrap();
        assert!(
            nested_encoded.len() < 1024,
            "got {} bytes",
            nested_encoded.len()
        );
        assert!(!nested_encoded.contains("BBBBBBBBBBBB"));
        assert_eq!(
            nested_json["result"]["text"][0]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(nested_json["result"]["text"][0]["encoded_bytes"], 765_000);
        assert_eq!(
            nested_json["structured_result"]["content"][0]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(
            nested_json["structured_result"]["content"][0]["encoded_bytes"],
            765_000
        );

        let ToolResultContent::Blocks(ref orig_blocks) = content else {
            unreachable!();
        };
        assert_eq!(orig_blocks[0]["image_url"], data_url);
        assert_eq!(nested_call["output"][0]["image_url"], data_url);
    }
}
