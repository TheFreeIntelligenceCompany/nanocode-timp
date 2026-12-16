use std::{borrow::Cow, sync::Arc};

use nanocode_http::layer::retry;

use super::RetryAfter;

use super::api_error::{
    api_error_has_code, api_error_is_checkpoint_missing, api_error_is_connection_expired,
    api_error_is_content_filter, api_error_is_terminal, api_error_throttle,
    invalid_tool_schema_path, retryable_api_error, retryable_api_error_received,
};

#[derive(Debug)]
pub enum ResponsesError {
    Authorization {
        detail: String,
    },

    HostUnavailable,

    InvalidUrl {
        detail: String,
    },

    InvalidAuthorization {
        detail: String,
    },

    InvalidSessionId {
        detail: String,
    },

    HandshakeTimeout {
        seconds: u64,
    },

    Handshake {
        detail: String,
        reconnectable: bool,
    },

    HandshakeRejected {
        status: u16,

        body: String,

        retry_after: Option<RetryAfter>,

        should_retry: Option<bool>,
    },

    Send {
        detail: String,
        reconnectable: bool,
    },

    SendTimeout {
        seconds: u64,
    },

    UnexpectedEnd,

    Receive {
        detail: String,
        reconnectable: bool,
    },

    ReceiveTimeout {
        seconds: u64,
    },

    InvalidJson(serde_json::Error),

    UnexpectedBinary,

    EncodeRequest(serde_json::Error),

    InvalidPayload {
        source: serde_json::Error,

        event: String,
    },

    Closed {
        detail: String,
    },

    MessageTooLarge {
        detail: String,
    },

    Api {
        event: String,

        retry_after: Option<RetryAfter>,
    },

    ContextWindowExceeded {
        event: String,
    },

    InvalidImageRequest {
        event: String,
    },

    InvalidToolSchema {
        source: Box<Self>,

        definition: Box<serde_json::Value>,
    },

    HttpRequest {
        detail: String,

        retryable: bool,

        timeout: bool,
    },

    HttpRejected {
        status: u16,

        body: String,

        retry_after: Option<RetryAfter>,

        should_retry: Option<bool>,
    },

    Interrupted {
        detail: String,
    },

    InvalidSseUtf8 {
        detail: String,
    },

    GatewayUnsupported {
        gateway: &'static str,

        operation: &'static str,
    },

    CrossVendorModel {
        model: String,

        host: String,

        auth: crate::client::OpenAiAuthMode,
    },
}

impl std::fmt::Display for ResponsesError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authorization { detail } => write!(
                formatter,
                "failed to resolve OpenAI authorization: {detail}"
            ),
            Self::HostUnavailable => {
                formatter.write_str("the Responses host transport is not configured")
            }
            Self::InvalidUrl { detail } => {
                write!(formatter, "invalid Responses WebSocket URL: {detail}")
            }
            Self::InvalidAuthorization { detail } => {
                write!(formatter, "invalid OpenAI authorization header: {detail}")
            }
            Self::InvalidSessionId { detail } => write!(
                formatter,
                "invalid Responses session identifier header: {detail}"
            ),
            Self::HandshakeTimeout { seconds } => write!(
                formatter,
                "Responses WebSocket handshake exceeded {seconds} seconds"
            ),
            Self::Handshake { detail, .. } => {
                write!(formatter, "Responses WebSocket handshake failed: {detail}")
            }
            Self::HandshakeRejected { status, body, .. } => write!(
                formatter,
                "Responses WebSocket handshake was rejected with HTTP {status}: {body}"
            ),
            Self::Send { detail, .. } => write!(
                formatter,
                "failed to send a Responses WebSocket frame: {detail}"
            ),
            Self::SendTimeout { seconds } => write!(
                formatter,
                "sending a Responses WebSocket frame exceeded {seconds} seconds"
            ),
            Self::UnexpectedEnd => {
                formatter.write_str("Responses WebSocket closed without a close frame")
            }
            Self::Receive { detail, .. } => write!(
                formatter,
                "failed to receive a Responses WebSocket frame: {detail}"
            ),
            Self::ReceiveTimeout { seconds } => write!(
                formatter,
                "the Responses WebSocket sent no frame for {seconds} seconds; the stream stalled"
            ),
            Self::InvalidJson(..) => {
                formatter.write_str("Responses WebSocket event was not valid JSON")
            }
            Self::UnexpectedBinary => formatter
                .write_str("Responses WebSocket returned a binary data frame; expected JSON text"),
            Self::EncodeRequest(..) => {
                formatter.write_str("failed to encode a Responses WebSocket request")
            }
            Self::InvalidPayload { event, .. } => write!(
                formatter,
                "Responses API event did not match its declared type: {event}"
            ),
            Self::Closed { detail } => write!(formatter, "Responses WebSocket closed {detail}"),
            Self::MessageTooLarge { detail } => write!(
                formatter,
                "Responses WebSocket request exceeds the server's message size limit: {detail}"
            ),
            Self::Api { event, .. } => {
                write!(formatter, "Responses API returned an error event: {event}")
            }
            Self::ContextWindowExceeded { .. } => {
                formatter.write_str("Responses input exceeded the model context window")
            }
            Self::InvalidImageRequest { event } => write!(
                formatter,
                "Responses API rejected invalid image data: {event}"
            ),
            Self::InvalidToolSchema { source, .. } => write!(formatter, "{source}"),
            Self::HttpRequest { detail, .. } => {
                write!(formatter, "Responses HTTPS request failed: {detail}")
            }
            Self::HttpRejected { status, body, .. } => write!(
                formatter,
                "Responses HTTPS request was rejected with HTTP {status}: {body}"
            ),
            Self::Interrupted { detail } => {
                write!(
                    formatter,
                    "the host stopped the Responses request: {detail}"
                )
            }
            Self::InvalidSseUtf8 { detail } => write!(
                formatter,
                "Responses HTTPS stream contained invalid UTF-8: {detail}"
            ),
            Self::GatewayUnsupported { gateway, operation } => write!(
                formatter,
                "the {gateway} Responses gateway does not document {operation}"
            ),
            Self::CrossVendorModel { model, host, auth } => write!(
                formatter,
                "{model} is an Anthropic model, and this OpenAI client for {host} holds {}, so the request was not sent: set ANTHROPIC_API_KEY (or ANTHROPIC_BASE_URL) or switch to the Claude harness",
                match auth {
                    crate::client::OpenAiAuthMode::ApiKey => "an OpenAI API key",
                    crate::client::OpenAiAuthMode::ChatGpt => "ChatGPT credentials",
                }
            ),
        }
    }
}

impl std::error::Error for ResponsesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidJson(value) => Some(value),
            Self::EncodeRequest(value) => Some(value),
            Self::InvalidPayload { source, .. } => Some(source),
            Self::InvalidToolSchema { source, .. } => Some(source),
            _ => None,
        }
    }
}

const INVALID_IMAGE_ERROR: &str = "The image data you provided does not represent a valid image";

impl ResponsesError {
    #[must_use]
    pub fn retry_advice(&self) -> Option<RetryAdvice> {
        let (class, server_delay) = match self {
            Self::Handshake {
                reconnectable: true,
                ..
            } => ("handshake_transport", None),
            Self::HandshakeTimeout { .. } => ("handshake_timeout", None),

            Self::HandshakeRejected {
                status,
                body,
                retry_after,
                should_retry,
            } if should_retry.unwrap_or_else(|| {
                (*status == 403 || retry::retryable_status(*status)) && !api_error_is_terminal(body)
            }) =>
            {
                let class = match status {
                    403 => "handshake_forbidden",
                    429 => "handshake_rate_limit",
                    500..=599 => "handshake_server",
                    _ => "handshake_rejected",
                };
                (class, *retry_after)
            }
            Self::SendTimeout { .. } => ("send_timeout", None),
            Self::Send {
                reconnectable: true,
                ..
            } => ("send_transport", None),
            Self::Send { detail, .. } if is_transient_transport_detail(detail) => {
                ("send_transport", None)
            }
            Self::UnexpectedEnd | Self::Closed { .. } => ("premature_close", None),
            Self::Receive {
                reconnectable: true,
                ..
            } => ("receive_transport", None),
            Self::Receive { detail, .. } if is_transient_transport_detail(detail) => {
                ("receive_transport", None)
            }
            Self::ReceiveTimeout { .. } => ("receive_timeout", None),
            Self::Api { event, retry_after } => (retryable_api_error(event)?.0, *retry_after),

            Self::HttpRequest { detail, .. } if invalid_provider_stream(detail) => return None,
            Self::HttpRequest { timeout: true, .. } => ("https_timeout", None),
            Self::HttpRequest {
                retryable: true, ..
            } => ("https_transport", None),
            Self::HttpRequest { detail, .. } if is_transient_transport_detail(detail) => {
                ("https_transport", None)
            }
            Self::HttpRejected {
                status,
                body,
                retry_after,
                should_retry,
            } if should_retry.unwrap_or_else(|| {
                retry::retryable_status_with_body(*status, body) && !api_error_is_terminal(body)
            }) =>
            {
                let class = match status {
                    429 => "https_rate_limit",
                    500..=599 => "https_server",
                    _ => "https_rejected",
                };
                (class, *retry_after)
            }
            _ => return None,
        };
        Some(RetryAdvice {
            class,
            server_delay,
        })
    }

    pub(crate) fn is_stall(&self) -> bool {
        match self {
            Self::ReceiveTimeout { .. } => true,
            Self::HttpRequest {
                detail,
                timeout: true,
                ..
            } => detail.ends_with(super::idle::STALLED),
            _ => false,
        }
    }

    pub(crate) fn stalled_again(&mut self) {
        *self = match std::mem::replace(self, Self::UnexpectedEnd) {
            Self::ReceiveTimeout { seconds } => Self::Receive {
                detail: format!(
                    "the Responses WebSocket sent no frame for {seconds} seconds, twice in a row; the stream stalled"
                ),
                reconnectable: false,
            },
            Self::HttpRequest {
                detail,
                timeout: true,
                ..
            } => Self::HttpRequest {
                detail: format!("{detail}, twice in a row"),
                retryable: false,
                timeout: false,
            },
            error => error,
        };
    }

    pub(crate) fn throttled_for(&self) -> Option<Option<std::time::Duration>> {
        let hinted = self.retry_after().map(RetryAfter::remaining_delay);
        match self {
            Self::HttpRejected {
                status: 429, body, ..
            }
            | Self::HandshakeRejected {
                status: 429, body, ..
            } => Some(api_error_throttle(body).flatten().max(hinted)),
            Self::Api { event, .. } => api_error_throttle(event).map(|reset| reset.max(hinted)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn retry_after(&self) -> Option<RetryAfter> {
        match self {
            Self::Api { retry_after, .. }
            | Self::HttpRejected { retry_after, .. }
            | Self::HandshakeRejected { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub(crate) fn is_terminal_provider_error(&self) -> bool {
        match self {
            Self::Api { event, .. } => api_error_is_terminal(event),
            Self::HttpRejected {
                body, should_retry, ..
            }
            | Self::HandshakeRejected {
                body, should_retry, ..
            } => *should_retry != Some(true) && api_error_is_terminal(body),
            _ => false,
        }
    }

    pub(crate) fn is_patient(&self) -> bool {
        match self {
            Self::HttpRejected { status, .. } | Self::HandshakeRejected { status, .. } => {
                retry::patient_status(*status)
            }
            Self::Api { event, .. } => retryable_api_error(event)
                .is_some_and(|(class, _)| matches!(class, "api_rate_limit" | "api_overload")),
            _ => false,
        }
    }

    #[must_use]
    pub fn class(&self) -> &'static str {
        match self {
            Self::Authorization { .. } => "authorization",
            Self::HostUnavailable => "host_unavailable",
            Self::InvalidUrl { .. } => "invalid_url",
            Self::InvalidAuthorization { .. } => "invalid_authorization",
            Self::InvalidSessionId { .. } => "invalid_session_id",
            Self::HandshakeTimeout { .. } => "handshake_timeout",
            Self::Handshake { .. } => "handshake",
            Self::HandshakeRejected { .. } => "handshake_rejected",
            Self::Send { .. } => "send",
            Self::SendTimeout { .. } => "send_timeout",
            Self::UnexpectedEnd => "premature_close",
            Self::Receive { .. } => "receive",
            Self::ReceiveTimeout { .. } => "receive_timeout",
            Self::InvalidJson(_) => "invalid_json",
            Self::UnexpectedBinary => "unexpected_binary",
            Self::EncodeRequest(_) => "encode_request",
            Self::InvalidPayload { .. } => "invalid_payload",
            Self::Closed { .. } => "closed",
            Self::MessageTooLarge { .. } => "message_too_large",
            Self::Api { event, .. } if api_error_is_checkpoint_missing(event) => {
                "checkpoint_missing"
            }
            Self::Api { event, .. }
                if api_error_has_code(event, "misalignment_policy_violation") =>
            {
                "misalignment_policy_violation"
            }
            Self::Api { event, .. } if api_error_is_content_filter(event) => "content_filter",
            Self::Api { .. } => "api",
            Self::ContextWindowExceeded { .. } => "context_window_exceeded",
            Self::InvalidImageRequest { .. } => "invalid_image_request",
            Self::InvalidToolSchema { .. } => "invalid_tool_schema",
            Self::HttpRequest { detail, .. } if invalid_provider_stream(detail) => {
                "invalid_provider_stream"
            }
            Self::HttpRequest { timeout: true, .. } => "https_timeout",
            Self::HttpRequest { .. } => "https_transport",
            Self::HttpRejected { body, .. } if api_error_is_checkpoint_missing(body) => {
                "checkpoint_missing"
            }
            Self::HttpRejected { body, .. }
                if api_error_has_code(body, "misalignment_policy_violation") =>
            {
                "misalignment_policy_violation"
            }
            Self::HttpRejected { status: 429, .. } => "https_rate_limit",
            Self::HttpRejected { status, .. } if (500..=599).contains(status) => "https_server",
            Self::HttpRejected { .. } => "https_rejected",
            Self::Interrupted { .. } => "interrupted",
            Self::InvalidSseUtf8 { .. } => "invalid_sse_utf8",
            Self::GatewayUnsupported { .. } => "gateway_unsupported",
            Self::CrossVendorModel { .. } => "cross_vendor_model",
        }
    }

    #[must_use]
    pub const fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted { .. })
    }

    #[must_use]
    pub fn is_checkpoint_missing(&self) -> bool {
        match self {
            Self::Api { event, .. } => api_error_is_checkpoint_missing(event),
            Self::HttpRejected { body, .. } => api_error_is_checkpoint_missing(body),
            _ => false,
        }
    }

    #[must_use]
    pub fn is_content_filter(&self) -> bool {
        matches!(self, Self::Api { event, .. } if api_error_is_content_filter(event))
    }

    pub(crate) fn is_connection_expired(&self) -> bool {
        matches!(self, Self::Api { event, .. } if api_error_is_connection_expired(event))
    }

    #[must_use]
    pub const fn is_context_window_exceeded(&self) -> bool {
        matches!(self, Self::ContextWindowExceeded { .. })
    }

    #[must_use]
    pub fn is_empty_incomplete(&self) -> bool {
        let Self::Api { event, .. } = self else {
            return false;
        };
        is_empty_incomplete_event(event)
    }

    #[must_use]
    pub fn cut_output(&self) -> Option<Vec<crate::client::ResponseItem>> {
        let Self::Api { event, .. } = self else {
            return None;
        };
        cut_output_event(event)
    }

    #[must_use]
    pub fn invalid_tool_schema(&self) -> Option<&serde_json::Value> {
        match self {
            Self::InvalidToolSchema { definition, .. } => Some(definition),
            _ => None,
        }
    }

    pub(crate) fn with_request_input<'a>(
        self,
        mut input: impl Iterator<Item = &'a crate::client::ResponseItem>,
    ) -> Self {
        let event = match &self {
            Self::Api { event, .. } => event,
            Self::HttpRejected {
                status: 400, body, ..
            } => body,
            _ => return self,
        };
        let Some(indices) = invalid_tool_schema_path(event) else {
            return self;
        };
        let Some(crate::client::ResponseItem::ToolSearchOutput { tools, .. }) =
            input.nth(indices[0])
        else {
            return self;
        };
        let Some(tool) = tools.get(indices[1]) else {
            return self;
        };
        let mut definition = tool.as_value();
        for index in &indices[2..] {
            if definition["type"] != "namespace" {
                return self;
            }
            let Some(child) = definition
                .get("tools")
                .and_then(serde_json::Value::as_array)
                .and_then(|tools| tools.get(*index))
            else {
                return self;
            };
            definition = child;
        }
        if definition["type"] != "function" || !definition["parameters"].is_object() {
            return self;
        }
        Self::InvalidToolSchema {
            source: Box::new(self),
            definition: Box::new(definition.clone()),
        }
    }

    #[must_use]
    pub fn is_misalignment_policy_violation(&self) -> bool {
        match self {
            Self::Api { event, .. } => api_error_has_code(event, "misalignment_policy_violation"),
            Self::HttpRejected { body, .. } => {
                api_error_has_code(body, "misalignment_policy_violation")
            }
            _ => false,
        }
    }

    pub(crate) fn http_rejected(
        status: u16,
        body: String,
        retry_after: Option<RetryAfter>,
        should_retry: Option<bool>,
    ) -> Self {
        if status == 400 {
            let classified = Self::api_event(body.clone());
            if matches!(
                classified,
                Self::InvalidImageRequest { .. } | Self::ContextWindowExceeded { .. }
            ) {
                return classified;
            }
        }
        Self::HttpRejected {
            status,
            body,
            retry_after,
            should_retry,
        }
    }

    #[must_use]
    pub fn api_event(event: String) -> Self {
        Self::api_event_received(event, super::RetryReceipt::now())
    }

    pub(crate) fn api_event_received(event: String, received: super::RetryReceipt) -> Self {
        if [
            "misalignment_policy_violation",
            "cyber_policy",
            "bio_policy",
        ]
        .iter()
        .any(|code| api_error_has_code(&event, code))
        {
            return Self::Api {
                event,
                retry_after: None,
            };
        }

        let invalid_image_url = serde_json::from_str::<serde_json::Value>(&event)
            .ok()
            .is_some_and(|event| {
                let error = event
                    .get("error")
                    .or_else(|| event.pointer("/response/error"));
                error.is_some_and(|error| {
                    error.get("type").and_then(serde_json::Value::as_str)
                        == Some("invalid_request_error")
                        && error.get("code").and_then(serde_json::Value::as_str)
                            == Some("invalid_value")
                        && error
                            .get("param")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|param| {
                                param.starts_with("input[") && param.ends_with(".image_url")
                            })
                })
            });
        if invalid_image_url
            || api_error_has_code(&event, "invalid_image")
            || event.contains(INVALID_IMAGE_ERROR)
        {
            Self::InvalidImageRequest { event }
        } else if api_error_has_code(&event, "context_length_exceeded") {
            Self::ContextWindowExceeded { event }
        } else {
            let retry_after =
                retryable_api_error_received(&event, received).and_then(|(_, advice)| advice);
            Self::Api { event, retry_after }
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Credentials(Vec<Arc<str>>);

impl Credentials {
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn insert(&mut self, secret: &Arc<str>) {
        if secret.is_empty() || self.0.iter().any(|known| known == secret) {
            return;
        }
        self.0.push(Arc::clone(secret));
        self.0
            .sort_unstable_by_key(|known| std::cmp::Reverse(known.len()));
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        for secret in &other.0 {
            self.insert(secret);
        }
    }

    pub(crate) fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for secret in &self.0 {
            if text.contains(&**secret) {
                text = Cow::Owned(text.replace(&**secret, "[redacted]"));
            }
        }
        text
    }

    fn redact_in_place(&self, text: &mut String) {
        if let Cow::Owned(redacted) = self.redact(text) {
            *text = redacted;
        }
    }
}

impl ResponsesError {
    pub(crate) fn redact(&mut self, credentials: &Credentials) {
        match self {
            Self::Authorization { detail }
            | Self::InvalidUrl { detail }
            | Self::InvalidAuthorization { detail }
            | Self::InvalidSessionId { detail }
            | Self::Handshake { detail, .. }
            | Self::Send { detail, .. }
            | Self::Receive { detail, .. }
            | Self::Closed { detail }
            | Self::MessageTooLarge { detail }
            | Self::HttpRequest { detail, .. }
            | Self::Interrupted { detail }
            | Self::InvalidSseUtf8 { detail } => credentials.redact_in_place(detail),
            Self::HandshakeRejected { body, .. } | Self::HttpRejected { body, .. } => {
                credentials.redact_in_place(body);
            }
            Self::InvalidPayload { event, .. }
            | Self::Api { event, .. }
            | Self::ContextWindowExceeded { event }
            | Self::InvalidImageRequest { event } => credentials.redact_in_place(event),
            Self::InvalidToolSchema { source, .. } => source.redact(credentials),
            Self::HostUnavailable
            | Self::HandshakeTimeout { .. }
            | Self::SendTimeout { .. }
            | Self::ReceiveTimeout { .. }
            | Self::UnexpectedEnd
            | Self::InvalidJson(_)
            | Self::UnexpectedBinary
            | Self::EncodeRequest(_)
            | Self::GatewayUnsupported { .. }
            | Self::CrossVendorModel { .. } => {}
        }
    }
}

pub(super) fn is_empty_incomplete_event(event: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(event).is_ok_and(|event| {
        let response = &event["response"];
        event["type"] == "response.incomplete"
            && response["incomplete_details"]["reason"] == "max_output_tokens"
            && match response["usage"]["output_tokens"].as_u64() {
                Some(1) => true,
                Some(0) | None => !response["output"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(produced_output)),
                Some(_) => false,
            }
    })
}

pub(super) fn cut_output_event(event: &str) -> Option<Vec<crate::client::ResponseItem>> {
    if is_empty_incomplete_event(event) {
        return None;
    }
    let event = serde_json::from_str::<serde_json::Value>(event).ok()?;
    let response = &event["response"];
    if event["type"] != "response.incomplete"
        || response["incomplete_details"]["reason"] != "max_output_tokens"
    {
        return None;
    }
    let items = response["output"].as_array()?;
    if items
        .iter()
        .any(|item| !matches!(item["type"].as_str(), Some("reasoning" | "message")))
    {
        return None;
    }
    items
        .iter()
        .filter(|item| produced_output(item))
        .map(|item| serde_json::from_value(item.clone()).ok())
        .collect::<Option<Vec<_>>>()
        .filter(|items| !items.is_empty())
}

fn has_non_empty_parts(item: &serde_json::Value) -> bool {
    ["content", "summary"].iter().any(|key| {
        item[*key].as_array().is_some_and(|parts| {
            parts.iter().any(|part| {
                part["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
                    || part["refusal"]
                        .as_str()
                        .is_some_and(|text| !text.trim().is_empty())
            })
        })
    })
}

fn produced_output(item: &serde_json::Value) -> bool {
    match item["type"].as_str() {
        Some("reasoning") => {
            item["encrypted_content"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
                || has_non_empty_parts(item)
        }
        Some("message") => has_non_empty_parts(item),
        _ => true,
    }
}

fn invalid_provider_stream(detail: &str) -> bool {
    detail.lines().next().is_some_and(|line| {
        matches!(
            line.trim(),
            "Responses: invalid provider stream" | "Error: Responses: invalid provider stream"
        )
    })
}

fn is_transient_transport_detail(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("network connection lost")
        || lower.contains("connection closed: this durable object instance is no longer active")
        || lower.contains("container port connection closed unexpectedly")
        || lower.contains("connection reset by peer")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
}

#[derive(Clone, Copy, Debug)]
pub struct RetryAdvice {
    pub class: &'static str,

    pub server_delay: Option<RetryAfter>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_filter_incomplete_is_classified_and_non_retryable() {
        let event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#;
        let error = ResponsesError::api_event(event.to_owned());
        assert!(error.is_content_filter());
        assert_eq!(error.class(), "content_filter");
        assert!(error.retry_advice().is_none());
        assert!(error.is_terminal_provider_error());
        assert!(!error.is_empty_incomplete());
        assert!(error.cut_output().is_none());
    }

    #[test]
    fn truncated_tool_call_max_output_tokens_is_retryable() {
        let function_event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":42},"output":[{"type":"function_call","call_id":"call_1","name":"exec_command","arguments":"{\"cmd\":\"echo"}]}}"#;
        let function_error = ResponsesError::api_event(function_event.to_owned());
        assert!(!function_error.is_content_filter());
        assert!(!function_error.is_empty_incomplete());
        assert!(function_error.cut_output().is_none());
        let advice = function_error
            .retry_advice()
            .expect("truncated function_call should be retryable");
        assert_eq!(advice.class, "incomplete_max_output_tokens");
        assert!(advice.server_delay.is_none());

        let custom_event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":64},"output":[{"type":"custom_tool_call","call_id":"call_2","name":"exec","input":"const x ="}]}}"#;
        let custom_error = ResponsesError::api_event(custom_event.to_owned());
        assert!(!custom_error.is_empty_incomplete());
        assert!(custom_error.cut_output().is_none());
        let advice = custom_error
            .retry_advice()
            .expect("truncated custom_tool_call should be retryable");
        assert_eq!(advice.class, "incomplete_max_output_tokens");
        assert!(advice.server_delay.is_none());
    }

    #[test]
    fn resumable_and_empty_max_output_tokens_are_not_retried_by_middleware() {
        let resumable_event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"partial"}]}]}}"#;
        let resumable = ResponsesError::api_event(resumable_event.to_owned());
        assert!(resumable.cut_output().is_some());
        assert!(!resumable.is_empty_incomplete());
        assert!(resumable.retry_advice().is_none());

        let empty_event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":0},"output":[]}}"#;
        let empty = ResponsesError::api_event(empty_event.to_owned());
        assert!(empty.is_empty_incomplete());
        assert!(empty.cut_output().is_none());
        assert!(empty.retry_advice().is_none());
    }

    #[test]
    fn encrypted_only_reasoning_incomplete_is_resumable_cut_output() {
        let event = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"output_tokens":128000},"output":[{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"gAAAA_encrypted_reasoning_blob"}]}}"#;
        let error = ResponsesError::api_event(event.to_owned());
        assert!(!error.is_empty_incomplete());
        assert!(error.retry_advice().is_none());
        let items = error
            .cut_output()
            .expect("encrypted-only reasoning item must be preserved as cut output");
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            crate::client::ResponseItem::Reasoning {
                encrypted_content: Some(blob),
                ..
            } if blob.as_ref() == "gAAAA_encrypted_reasoning_blob"
        ));
    }
}
