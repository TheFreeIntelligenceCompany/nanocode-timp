use super::{RetryAfter, RetryReceipt};
use std::collections::HashMap;

use nanocode_http::layer::retry;
use serde::Deserialize;

pub(super) fn retryable_api_error(event: &str) -> Option<(&'static str, Option<RetryAfter>)> {
    retryable_api_error_received(event, RetryReceipt::now())
}

pub(super) fn retryable_api_error_received(
    event: &str,
    received: RetryReceipt,
) -> Option<(&'static str, Option<RetryAfter>)> {
    let raw_event = event;
    let event: ApiErrorEnvelope = serde_json::from_str(event).ok()?;
    let error = event.error();
    let code = event.code();
    let discriminator = code.or_else(|| error.and_then(|error| error.kind.as_deref()));

    if event.is_terminal() {
        return None;
    }
    if event.event_type.as_deref() == Some("response.incomplete")
        && event.incomplete_reason() == Some("max_output_tokens")
    {
        if super::error::is_empty_incomplete_event(raw_event)
            || super::error::cut_output_event(raw_event).is_some()
        {
            return None;
        }
        return Some(("incomplete_max_output_tokens", None));
    }
    let class = match (event.event_type.as_deref(), discriminator) {
        (Some("response.incomplete"), _) => "api_incomplete",
        (_, Some("server_is_overloaded" | "slow_down" | "policy_capacity_unavailable")) => {
            "api_overload"
        }
        (_, Some("rate_limit_exceeded")) => "api_rate_limit",
        (_, Some("turn_rate_limit_exceeded"))
            if !crate::sim::mutated(crate::sim::Mutation::TurnRateLimitUnclassified) =>
        {
            "api_rate_limit"
        }
        (_, Some("server_error" | "websocket_connection_limit_reached")) => "api_server",
        (Some("error"), _) if event.status.is_some_and(retry::retryable_status) => {
            match event.status {
                Some(429) => "api_rate_limit",
                Some(500..=599) => "api_server",
                _ => "api_error",
            }
        }
        (Some("response.failed"), _) => "api_failed",
        _ => return None,
    };

    let server_delay = error
        .and_then(|error| error.retry_after)
        .and_then(|seconds| std::time::Duration::try_from_secs_f64(seconds).ok())
        .and_then(|delay| RetryAfter::from_delay_received(delay, received))
        .or_else(|| retry_after_header(&event.headers, received))
        .or_else(|| {
            error
                .and_then(|error| error.message.as_deref())
                .and_then(parse_try_again_delay)
                .and_then(|delay| RetryAfter::from_delay_received(delay, received))
        });
    Some((class, server_delay))
}

pub(super) fn api_error_has_code(event: &str, expected: &str) -> bool {
    let Ok(event) = serde_json::from_str::<ApiErrorEnvelope>(event) else {
        return false;
    };
    event.code() == Some(expected)
}

pub(super) fn api_error_is_content_filter(event: &str) -> bool {
    serde_json::from_str::<ApiErrorEnvelope>(event)
        .ok()
        .is_some_and(|event| event.is_content_filter())
}

pub(super) fn api_error_throttle(event: &str) -> Option<Option<std::time::Duration>> {
    let event: ApiErrorEnvelope = serde_json::from_str(event).ok()?;
    let error = event.error();
    let throttled = [event.code(), error.and_then(|error| error.kind.as_deref())]
        .into_iter()
        .flatten()
        .any(|code| {
            matches!(
                code,
                "usage_limit_reached" | "rate_limit_exceeded" | "insufficient_quota"
            )
        });
    throttled.then(|| {
        error
            .and_then(|error| error.resets_in_seconds)
            .map(std::time::Duration::from_secs)
    })
}

pub(super) fn api_error_is_connection_expired(event: &str) -> bool {
    let Ok(event) = serde_json::from_str::<ApiErrorEnvelope>(event) else {
        return false;
    };
    event.event_type.as_deref() == Some("error")
        && !event.is_terminal()
        && event.code() == Some("websocket_connection_limit_reached")
}

pub(super) fn invalid_tool_schema_path(event: &str) -> Option<Vec<usize>> {
    let event: ApiErrorEnvelope = serde_json::from_str(event).ok()?;
    let (code, param) = if event.code.is_some() {
        (event.code.as_deref(), event.param.as_deref())
    } else {
        let error = event.error()?;
        (error.code.as_deref(), error.param.as_deref())
    };
    if code != Some("invalid_function_parameters") {
        return None;
    }
    let (input, mut rest) = path_index(param?.strip_prefix("input[")?)?;
    let mut indices = vec![input];
    while let Some(suffix) = rest.strip_prefix(".tools[") {
        let (index, suffix) = path_index(suffix)?;
        indices.push(index);
        rest = suffix;
    }
    let suffix = rest.strip_prefix(".parameters")?;
    (indices.len() >= 2
        && (suffix.is_empty() || suffix.starts_with('.') || suffix.starts_with('[')))
    .then_some(indices)
}

fn path_index(path: &str) -> Option<(usize, &str)> {
    let (index, rest) = path.split_once(']')?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((index.parse().ok()?, rest))
}

pub(super) fn api_error_is_checkpoint_missing(event: &str) -> bool {
    let Ok(event) = serde_json::from_str::<ApiErrorEnvelope>(event) else {
        return false;
    };
    let Some(error) = event.error() else {
        return false;
    };
    if error.code.as_deref() == Some("previous_response_not_found") {
        return true;
    }
    error.kind.as_deref() == Some("invalid_request_error")
        && error
            .message
            .as_deref()
            .is_some_and(|message| message.eq_ignore_ascii_case("Invalid `previous_response_id`."))
}

pub(super) fn is_terminal_response_failure(code: &str) -> bool {
    matches!(
        code,
        "context_length_exceeded"
            | "insufficient_quota"
            | "usage_not_included"
            | "usage_limit_reached"
            | "credit_balance_exhausted"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded"
            | "flex_unavailable"
            | "content_policy_violation"
            | "inference_hook_denied"
            | "budget_reached"
            | "model_not_found"
            | "invalid_access_program"
            | "unsupported_access_program"
            | "access_program_not_enabled"
            | "cyber_policy"
            | "misalignment_policy_violation"
            | "invalid_prompt"
            | "bio_policy"
    )
}

pub(super) fn api_error_is_terminal(event: &str) -> bool {
    serde_json::from_str::<ApiErrorEnvelope>(event)
        .ok()
        .is_some_and(|event| event.is_terminal())
}

fn upstream_client_error(detail: &str) -> bool {
    detail
        .split_once(": ")
        .filter(|(code, _)| !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|(_, upstream)| serde_json::from_str::<UpstreamError>(upstream).ok())
        .is_some_and(|upstream| {
            matches!(upstream.code, 400..=499) && !retry::retryable_status(upstream.code)
        })
}

fn retry_after_header(
    headers: &HashMap<String, RetryAfterValue>,
    received: RetryReceipt,
) -> Option<RetryAfter> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| match value {
            RetryAfterValue::Number(seconds) => std::time::Duration::try_from_secs_f64(*seconds)
                .ok()
                .and_then(|delay| RetryAfter::from_delay_received(delay, received)),
            RetryAfterValue::String(value) => RetryAfter::from_header_received(value, received),
        })
}

fn parse_try_again_delay(message: &str) -> Option<std::time::Duration> {
    let lower = message.to_ascii_lowercase();
    let (_, rest) = lower.split_once("try again in ")?;
    let rest = rest.trim_start();
    let end = rest
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let amount: f64 = rest[..end].parse().ok()?;
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let unit = rest[end..].trim_start();
    if unit.starts_with("ms") || unit.starts_with("millisecond") {
        std::time::Duration::try_from_secs_f64(amount / 1000.0).ok()
    } else if unit.starts_with("min") {
        std::time::Duration::try_from_secs_f64(amount * 60.0).ok()
    } else if unit.starts_with('s') {
        std::time::Duration::try_from_secs_f64(amount).ok()
    } else {
        None
    }
}

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    #[serde(default, rename = "type")]
    event_type: Option<Box<str>>,
    #[serde(default, alias = "status_code")]
    status: Option<u16>,
    #[serde(default)]
    code: Option<Box<str>>,
    #[serde(default)]
    detail: Option<Box<str>>,
    #[serde(default)]
    param: Option<Box<str>>,
    #[serde(default)]
    error: Option<ApiErrorDetail>,
    #[serde(default)]
    response: Option<ApiErrorResponse>,
    #[serde(default)]
    headers: HashMap<String, RetryAfterValue>,
}

impl ApiErrorEnvelope {
    fn is_terminal(&self) -> bool {
        self.is_content_filter()
            || [self.code.as_deref(), self.event_type.as_deref()]
                .into_iter()
                .flatten()
                .any(is_terminal_response_failure)
            || [
                self.error.as_ref(),
                self.response
                    .as_ref()
                    .and_then(|response| response.error.as_ref()),
            ]
            .into_iter()
            .flatten()
            .any(|error| {
                [error.code.as_deref(), error.kind.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(is_terminal_response_failure)
            })
            || self.detail.as_deref().is_some_and(upstream_client_error)
            || [
                self.error.as_ref(),
                self.response
                    .as_ref()
                    .and_then(|response| response.error.as_ref()),
            ]
            .into_iter()
            .flatten()
            .filter_map(|error| error.message.as_deref())
            .any(upstream_client_error)
    }

    fn error(&self) -> Option<&ApiErrorDetail> {
        self.error
            .as_ref()
            .or_else(|| self.response.as_ref()?.error.as_ref())
    }

    fn code(&self) -> Option<&str> {
        self.code
            .as_deref()
            .or_else(|| self.error().and_then(|error| error.code.as_deref()))
    }

    fn incomplete_reason(&self) -> Option<&str> {
        self.response
            .as_ref()?
            .incomplete_details
            .as_ref()?
            .reason
            .as_deref()
    }

    fn is_content_filter(&self) -> bool {
        self.event_type.as_deref() == Some("response.incomplete")
            && self.incomplete_reason() == Some("content_filter")
    }
}

#[derive(Deserialize)]
struct ApiErrorResponse {
    #[serde(default)]
    error: Option<ApiErrorDetail>,
    #[serde(default)]
    incomplete_details: Option<ApiIncompleteDetails>,
}

#[derive(Deserialize)]
struct ApiIncompleteDetails {
    #[serde(default)]
    reason: Option<Box<str>>,
}

#[derive(Deserialize)]
struct ApiErrorDetail {
    #[serde(default, rename = "type")]
    kind: Option<Box<str>>,
    #[serde(default)]
    code: Option<Box<str>>,
    #[serde(default)]
    param: Option<Box<str>>,
    #[serde(default)]
    message: Option<Box<str>>,
    #[serde(default)]
    retry_after: Option<f64>,
    #[serde(default)]
    resets_in_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct UpstreamError {
    code: u16,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RetryAfterValue {
    Number(f64),
    String(Box<str>),
}
