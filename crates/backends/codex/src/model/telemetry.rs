use std::time::Duration;

use crate::client::{
    __private::ModelConfig,
    Thinking,
    pricing::{EstimatedUsdCost, ServiceTier, estimate_for_model, try_estimate_for_model},
    responses::Usage,
    tower::{ResponsePipelineStats, ResponseTiming},
    transport::TransportStatsDelta,
};
use nanocode_agent_core::hedge::HedgeOutcome;
use nanocode_platform::Instant;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq as _};
use serde_json::{Value, value::RawValue};

use crate::usage::{CostStatus, TurnUsage};

use nanocode_code_mode::contract::{ToolOutputBody, ToolOutputContent};

#[derive(Serialize)]
pub(super) struct ModelCallStarted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'static str,
    pub(super) effort: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) previous_response_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_key: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct WarmupStarted<'a> {
    pub(super) model: &'a str,
    pub(super) prompt_cache_key: &'a str,
}

#[derive(Serialize)]
pub(super) struct WarmupCompleted<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_id: Option<&'a str>,
    pub(super) source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) connection_generation: Option<u32>,
    pub(super) duration_ns: u64,
    pub(super) usage: Option<&'a Usage>,
}

#[derive(Serialize)]
pub(super) struct WarmupFailed<'a> {
    pub(super) duration_ns: u64,
    pub(super) error: &'a str,
}

#[derive(Serialize)]
pub(super) struct ModelCallCompleted<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) response_id: &'a str,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) status: &'a str,
    pub(super) duration_ns: u64,
    pub(super) time_to_first_event_ns: u64,
    pub(super) time_to_first_output_ns: Option<u64>,
    pub(super) tool_calls: usize,
    pub(super) usage: Option<&'a Usage>,
    #[serde(skip_serializing_if = "HedgeOutcome::unneeded")]
    pub(super) hedge: HedgeOutcome,
    pub(super) speed: &'static str,
    pub(super) timing: ModelCallTiming,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub(super) tool_results: &'a [String],
}

#[derive(Serialize)]
pub(super) struct ModelCallTiming {
    pub(super) replayed: bool,
    pub(super) preparation_ns: Option<u64>,
    pub(super) queue_ns: Option<u64>,
    pub(super) attempt_started_ns: Option<u64>,
    pub(super) connect_ns: Option<u64>,
    pub(super) encode_ns: Option<u64>,
    pub(super) send_ns: Option<u64>,
    pub(super) request_sent_ns: Option<u64>,
    pub(super) response_headers_ns: Option<u64>,
    pub(super) first_event_ns: Option<u64>,
    pub(super) first_output_ns: Option<u64>,
    pub(super) response_completed_ns: Option<u64>,
    pub(super) total_ns: u64,
    pub(super) pipeline: ModelCallPipeline,
}

#[derive(Serialize)]
pub(super) struct ModelCallPipeline {
    pub(super) event_count: u64,
    pub(super) event_bytes: u64,
    pub(super) receive_wait_ns: u64,
    pub(super) decode_ns: u64,
    pub(super) api_event_emit_ns: u64,
    pub(super) response_forward_ns: u64,
    pub(super) display_delta_emit_ns: u64,
    pub(super) socket_queue_ns: u64,
    pub(super) display_delta_count: u64,
    pub(super) display_delta_bytes: u64,
    pub(super) inter_delta_gap_max_ns: u64,
    pub(super) inter_delta_stall_50ms_count: u64,
    pub(super) inter_delta_stall_100ms_count: u64,
    pub(super) inter_delta_stall_250ms_count: u64,
}

impl ModelCallTiming {
    pub(super) const fn new(
        replayed: bool,
        preparation_ns: Option<u64>,
        total_ns: u64,
        timing: &ResponseTiming,
        stats: &ResponsePipelineStats,
    ) -> Self {
        Self {
            replayed,
            preparation_ns,
            queue_ns: timing.queue_ns,
            attempt_started_ns: timing.attempt_started_ns,
            connect_ns: timing.connect_ns,
            encode_ns: timing.encode_ns,
            send_ns: timing.send_ns,
            request_sent_ns: timing.request_sent_ns,
            response_headers_ns: timing.response_headers_ns,
            first_event_ns: timing.first_event_ns,
            first_output_ns: timing.first_output_ns,
            response_completed_ns: timing.response_completed_ns,
            total_ns,
            pipeline: ModelCallPipeline {
                event_count: stats.event_count,
                event_bytes: stats.event_bytes,
                receive_wait_ns: stats.receive_wait_duration_ns,
                decode_ns: stats.decode_duration_ns,
                api_event_emit_ns: stats.emit_duration_ns,
                response_forward_ns: stats.response_forward_duration_ns,
                display_delta_emit_ns: stats.display_delta_emit_duration_ns,
                socket_queue_ns: stats.socket_queue_duration_ns,
                display_delta_count: stats.display_delta_count,
                display_delta_bytes: stats.display_delta_bytes,
                inter_delta_gap_max_ns: stats.inter_delta_gap_max_ns,
                inter_delta_stall_50ms_count: stats.inter_delta_stall_50ms_count,
                inter_delta_stall_100ms_count: stats.inter_delta_stall_100ms_count,
                inter_delta_stall_250ms_count: stats.inter_delta_stall_250ms_count,
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct ModelCallFailed<'a> {
    pub(super) call_index: u32,
    pub(super) model: &'a str,
    pub(super) duration_ns: u64,
    pub(super) error: &'a str,
}

#[derive(Serialize)]
pub(super) struct CompactionStarted<'a> {
    pub(super) after_model_call_index: u32,
    pub(super) active_context_tokens: u64,
    pub(super) auto_compact_token_limit: u64,
    pub(super) previous_response_id: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct CompactionCompleted<'a> {
    pub(super) after_model_call_index: u32,
    pub(super) response_id: &'a str,
    pub(super) attempt: u32,
    pub(super) connection_generation: u32,
    pub(super) status: &'a str,
    pub(super) duration_ns: u64,
    pub(super) time_to_first_event_ns: u64,
    pub(super) time_to_first_output_ns: Option<u64>,
    pub(super) usage: Option<&'a Usage>,
}

#[derive(Serialize)]
pub(super) struct ContextNotice<'a> {
    pub(super) after_model_call_index: u32,
    pub(super) role: &'static str,
    pub(super) text: &'a str,
}

#[derive(Serialize)]
pub(super) struct CompactionFailed<'a> {
    pub(super) after_model_call_index: u32,
    pub(super) duration_ns: u64,
    pub(super) error: &'a str,
}

#[derive(Serialize)]
pub(super) struct ToolCallEvent<'a, T> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) arguments: T,
    pub(super) model_call_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) parent_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum ToolCallArguments<'a> {
    Raw(&'a RawValue),
    Text(&'a str),
}

#[derive(Serialize)]
pub(super) struct ToolResultEvent<'a> {
    pub(super) call_id: &'a str,
    pub(super) tool: &'a str,
    pub(super) status: &'static str,
    pub(super) duration_ns: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) started_after_ns: Option<u64>,
    #[serde(serialize_with = "serialize_event_tool_output")]
    pub(super) result: &'a ToolOutputBody,
    #[serde(serialize_with = "serialize_event_value")]
    pub(super) structured_result: &'a Value,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_event_metadata"
    )]
    pub(super) metadata: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) cell: Option<&'a nanocode_code_mode::code_mode::CodeModeCell>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) original_bytes: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct ToolNotificationEvent<'a> {
    pub(super) call_id: &'a str,
    pub(super) text: &'a str,
}

#[allow(clippy::struct_field_names)]
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct UsageTotals {
    pub(super) input_tokens: u64,
    pub(super) cached_input_tokens: u64,
    pub(super) cache_write_input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) reasoning_output_tokens: u64,
    pub(super) total_tokens: u64,
    #[serde(skip)]
    pub(super) cost: UsageCost,
}

#[derive(Clone, Default)]
pub(super) enum UsageCost {
    #[default]
    Unreported,
    Unpriced,
    Priced {
        rate_estimated: bool,
        estimated: EstimatedUsdCost,
    },
}

impl UsageCost {
    pub(super) const fn restored(reported: bool, estimated: Option<EstimatedUsdCost>) -> Self {
        match (reported, estimated) {
            (false, _) => Self::Unreported,
            (true, None) => Self::Unpriced,
            (true, Some(estimated)) => Self::Priced {
                rate_estimated: false,
                estimated,
            },
        }
    }

    pub(super) const fn reported(&self) -> bool {
        !matches!(self, Self::Unreported)
    }

    pub(super) const fn estimated(&self) -> Option<&EstimatedUsdCost> {
        match self {
            Self::Priced { estimated, .. } => Some(estimated),
            Self::Unpriced | Self::Unreported => None,
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unpriced, _) | (_, Self::Unpriced) => Self::Unpriced,
            (Self::Unreported, cost) | (cost, Self::Unreported) => cost,
            (
                Self::Priced {
                    rate_estimated: left,
                    estimated,
                },
                Self::Priced {
                    rate_estimated: right,
                    estimated: additional,
                },
            ) => Self::Priced {
                rate_estimated: left || right,
                estimated: estimated.saturating_add(additional),
            },
        }
    }

    fn into_parts(self) -> (Option<EstimatedUsdCost>, CostStatus) {
        match self {
            Self::Unreported => (None, CostStatus::UsageNotReported),
            Self::Unpriced => (None, CostStatus::Unpriced),
            Self::Priced {
                rate_estimated,
                estimated,
            } => {
                let status = if rate_estimated {
                    CostStatus::EstimatedFromUsage
                } else {
                    CostStatus::ReportedByProvider
                };
                (Some(estimated), status)
            }
        }
    }
}

impl UsageTotals {
    pub(super) fn add(
        &mut self,
        usage: &Usage,
        model: crate::client::Model,
        service_tier: ServiceTier,
    ) {
        self.input_tokens += usage.input_tokens;
        self.cached_input_tokens += usage
            .input_tokens_details
            .as_ref()
            .map_or(0, |details| details.cached_tokens);
        self.cache_write_input_tokens += usage
            .input_tokens_details
            .as_ref()
            .map_or(0, |details| details.cache_write_tokens);
        self.output_tokens += usage.output_tokens;
        self.reasoning_output_tokens += usage
            .output_tokens_details
            .as_ref()
            .map_or(0, |details| details.reasoning_tokens);
        self.total_tokens += usage.total_tokens;
        let estimate = try_estimate_for_model(usage, model, service_tier).or_else(|| {
            crate::sim::mutated(crate::sim::Mutation::UnpricedAsZero)
                .then(|| estimate_for_model(usage, model, service_tier))
        });
        let additional = match estimate {
            Some(estimated) => UsageCost::Priced {
                rate_estimated: usage.provider_cost().is_none(),
                estimated,
            },
            None => UsageCost::Unpriced,
        };
        self.cost = std::mem::take(&mut self.cost).merge(additional);
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct RunStats {
    pub(super) model_calls: u32,
    pub(super) steers: u32,
    pub(super) compactions: u32,
    pub(super) tool_calls: u32,
    pub(super) connection_attempts: u32,
    pub(super) websocket_reconnects: u32,
    pub(super) response_attempts: u32,
    pub(super) response_retries: u32,
    pub(super) connection_duration_ns: u64,
    pub(super) retry_backoff_duration_ns: u64,
    pub(super) model_duration_ns: u64,
    pub(super) compaction_duration_ns: u64,
    pub(super) warmup_duration_ns: u64,
    pub(super) tool_work_duration_ns: u64,
    pub(super) tool_wall_duration_ns: u64,
    pub(super) usage: UsageTotals,
    pub(super) warmup_usage: UsageTotals,
    pub(super) last_response_id: Option<String>,
    #[serde(default)]
    pub(super) hedge_input_tokens: u64,
}

impl RunStats {
    pub(super) const fn apply_transport(&mut self, delta: TransportStatsDelta) {
        self.connection_attempts += delta.connection_attempts;
        self.websocket_reconnects += delta.websocket_reconnects;
        self.response_attempts += delta.response_attempts;
        self.response_retries += delta.response_retries;
        self.connection_duration_ns += delta.connection_duration_ns;
        self.retry_backoff_duration_ns += delta.retry_backoff_duration_ns;
    }

    pub(super) fn turn_usage(&self) -> TurnUsage {
        let (estimated_cost, cost_status) = self
            .usage
            .cost
            .clone()
            .merge(self.warmup_usage.cost.clone())
            .into_parts();
        TurnUsage::from_reported(crate::usage::ReportedTurnUsage {
            input_tokens: self.usage.input_tokens + self.warmup_usage.input_tokens,
            cached_input_tokens: self.usage.cached_input_tokens
                + self.warmup_usage.cached_input_tokens,
            cache_write_input_tokens: self.usage.cache_write_input_tokens
                + self.warmup_usage.cache_write_input_tokens,
            output_tokens: self.usage.output_tokens + self.warmup_usage.output_tokens,
            reasoning_output_tokens: self.usage.reasoning_output_tokens
                + self.warmup_usage.reasoning_output_tokens,
            total_tokens: self.usage.total_tokens + self.warmup_usage.total_tokens,
            estimated_cost,
            cost_status,
        })
        .with_hedge_input_tokens(self.hedge_input_tokens)
    }
}

pub(super) fn terminal_payload<'a>(
    terminal_status: &'static str,
    elapsed: Duration,
    config: &'a ModelConfig,
    model: crate::client::Model,
    thinking: Thinking,
    stats: &'a RunStats,
    usage: &'a TurnUsage,
) -> TerminalPayload<'a> {
    TerminalPayload {
        status: terminal_status,
        model: model.as_str(),
        reasoning_mode: config.reasoning_mode.as_str(),
        effort: thinking.as_str(),
        transport: config.responses_transport.as_str(),
        orchestration: ModelConfig::orchestration(),
        duration_ms: duration_ms(elapsed),
        duration_ns: duration_ns(elapsed),
        stats,
        estimated_cost: usage.estimated_cost(),
        cost_usd: usage.estimated_cost().map(|cost| cost.amount().as_f64()),
        cost_status: usage.cost_status(),
    }
}

#[derive(Serialize)]
pub(super) struct RunStarted<'a> {
    pub(super) mode: &'static str,
    pub(super) model: &'a str,
    pub(super) reasoning_mode: &'static str,
    pub(super) effort: &'static str,
    pub(super) transport: &'static str,
    pub(super) orchestration: &'static str,
    pub(super) websocket_url: &'a str,
    pub(super) workspace: Option<&'a str>,
    pub(super) instruction_bytes: usize,
}

#[derive(Serialize)]
pub(super) struct RunSteered<'a> {
    pub(super) steer_index: u32,
    pub(super) instruction_bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) message_id: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct RunError<'a> {
    pub(super) message: &'a str,
}

#[derive(Serialize)]
pub(super) struct TerminalPayload<'a> {
    status: &'static str,
    model: &'a str,
    reasoning_mode: &'static str,
    effort: &'static str,
    transport: &'static str,
    orchestration: &'static str,
    duration_ms: u64,
    duration_ns: u64,
    #[serde(flatten)]
    stats: &'a RunStats,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_cost: Option<&'a crate::client::pricing::EstimatedUsdCost>,
    cost_usd: Option<f64>,
    cost_status: crate::client::pricing::CostStatus,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn elapsed_ns(started_at: Instant) -> u64 {
    duration_ns(started_at.elapsed())
}

fn duration_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

pub(super) fn display_endpoint(endpoint: &str) -> &str {
    endpoint.split_once('?').map_or(endpoint, |(base, _)| base)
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

fn contains_base64_marker(text: &str) -> bool {
    text.as_bytes()
        .windows(8)
        .any(|window| window.eq_ignore_ascii_case(b";base64,"))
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

#[derive(Serialize)]
struct RedactedInputImage {
    #[serde(rename = "type")]
    kind: &'static str,
    image_url: String,
    detail: nanocode_agent_core::input::ImageDetail,
    encoded_bytes: usize,
}

fn serialize_event_tool_output<S: Serializer>(
    output: &&ToolOutputBody,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match *output {
        ToolOutputBody::Text(text) => text.serialize(serializer),
        ToolOutputBody::Content(items) => {
            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items {
                match item {
                    ToolOutputContent::InputImage { image_url, detail } => {
                        if let Some((redacted, encoded_bytes)) = redact_base64_data_url(image_url) {
                            seq.serialize_element(&RedactedInputImage {
                                kind: "input_image",
                                image_url: redacted,
                                detail: *detail,
                                encoded_bytes,
                            })?;
                        } else {
                            seq.serialize_element(item)?;
                        }
                    }
                    _ => seq.serialize_element(item)?,
                }
            }
            seq.end()
        }
    }
}

fn serialize_event_value<S: Serializer>(value: &&Value, serializer: S) -> Result<S::Ok, S::Error> {
    if needs_event_sanitization(value) {
        let mut sanitized = (*value).clone();
        sanitize_event_value_in_place(&mut sanitized);
        sanitized.serialize(serializer)
    } else {
        value.serialize(serializer)
    }
}

fn serialize_event_metadata<S: Serializer>(
    metadata: &Option<&RawValue>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match metadata {
        None => serializer.serialize_none(),
        Some(raw) => {
            if raw.get().len() > 256
                && contains_base64_marker(raw.get())
                && let Ok(mut value) = serde_json::from_str::<Value>(raw.get())
                && sanitize_event_value_in_place(&mut value)
            {
                return value.serialize(serializer);
            }
            raw.serialize(serializer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanocode_agent_core::input::ImageDetail;
    use serde_json::{json, value::to_raw_value};

    #[test]
    fn tool_result_event_redacts_large_input_image_in_top_level_and_nested_results() {
        let payload = "C".repeat(765_000);
        let large_url = format!("data:image/png;base64,{payload}");
        let small_url = "data:image/png;base64,iVBORw0KGgo=".to_owned();
        let remote_url = "https://example.com/screen.png".to_owned();

        let output = ToolOutputBody::Content(vec![
            ToolOutputContent::InputText {
                text: "screenshot".to_owned(),
            },
            ToolOutputContent::InputImage {
                image_url: large_url.clone(),
                detail: ImageDetail::Auto,
            },
            ToolOutputContent::InputImage {
                image_url: small_url.clone(),
                detail: ImageDetail::Low,
            },
            ToolOutputContent::InputImage {
                image_url: remote_url.clone(),
                detail: ImageDetail::High,
            },
        ]);
        let structured = json!({
            "image_url": large_url.clone(),
            "content": [{
                "type": "input_image",
                "image_url": large_url.clone(),
                "detail": "auto",
            }],
        });
        let raw_meta = to_raw_value(&json!({
            "_nanocode_code": {
                "calls": [{
                    "output": [{
                        "type": "input_image",
                        "image_url": large_url.clone(),
                        "detail": "auto",
                    }]
                }]
            }
        }))
        .unwrap();

        let top_event = ToolResultEvent {
            call_id: "call_1",
            tool: "exec",
            status: "completed",
            duration_ns: 42,
            started_after_ns: None,
            result: &output,
            structured_result: &structured,
            metadata: Some(raw_meta.as_ref()),
            cell: None,
            truncated: false,
            original_bytes: None,
        };
        let top_val = serde_json::to_value(&top_event).unwrap();
        let top_str = serde_json::to_string(&top_val).unwrap();
        assert!(top_str.len() < 2048, "got {} bytes", top_str.len());
        assert!(!top_str.contains("CCCCCCCCCCCC"));
        assert_eq!(
            top_val["result"][1]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(top_val["result"][1]["encoded_bytes"], 765_000);
        assert_eq!(top_val["result"][2]["image_url"], small_url);
        assert!(top_val["result"][2].get("encoded_bytes").is_none());
        assert_eq!(top_val["result"][3]["image_url"], remote_url);
        assert!(top_val["result"][3].get("encoded_bytes").is_none());
        assert_eq!(
            top_val["structured_result"]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(top_val["structured_result"]["encoded_bytes"], 765_000);
        assert_eq!(
            top_val["structured_result"]["content"][0]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(
            top_val["metadata"]["_nanocode_code"]["calls"][0]["output"][0]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );

        let nested_event = ToolResultEvent {
            call_id: "call_1/nested_1",
            tool: "Read",
            status: "completed",
            duration_ns: 10,
            started_after_ns: Some(2),
            result: &output,
            structured_result: &structured,
            metadata: None,
            cell: None,
            truncated: true,
            original_bytes: Some(765_100),
        };
        let nested_val = serde_json::to_value(&nested_event).unwrap();
        let nested_str = serde_json::to_string(&nested_val).unwrap();
        assert!(nested_str.len() < 2048, "got {} bytes", nested_str.len());
        assert!(!nested_str.contains("CCCCCCCCCCCC"));
        assert_eq!(
            nested_val["result"][1]["image_url"],
            "data:image/png;base64,[omitted base64: 765000 bytes]"
        );
        assert_eq!(nested_val["result"][1]["encoded_bytes"], 765_000);

        let ToolOutputBody::Content(items) = &output else {
            unreachable!();
        };
        let ToolOutputContent::InputImage { image_url, .. } = &items[1] else {
            unreachable!();
        };
        assert_eq!(*image_url, large_url);
    }
}
