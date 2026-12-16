#[cfg(all(target_family = "wasm", not(target_os = "unknown")))]
compile_error!(
    "nanocode-backend-claude-client supports native targets and hosted wasm*-unknown-unknown targets; WASI is not yet supported"
);

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Waker},
    time::Duration,
};

use nanocode_agent_types::{ClaudeTokens, EstimatedUsdCost, UsdAmount};
use nanocode_sync::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

mod admission;
mod auth;
#[cfg(not(target_family = "wasm"))]
mod claude_code;
#[cfg(not(target_family = "wasm"))]
mod federation;
#[cfg(not(target_family = "wasm"))]
mod home;
pub mod openai_responses;
mod pool;
mod root_region;
pub mod sim;
mod subscription_identity;
#[doc(hidden)]
pub mod subscription_wire;
pub mod transport;
pub use subscription_wire::{SessionDigest, SubscriptionIdentity};
use transport::{HttpClient, HttpError, HttpResponse, layer::retry};
pub mod subscription;
pub mod thread;
mod wire_cache;
mod wire_plan;
pub use auth::{
    ClaudeAccessToken, ClaudeAuthOrKey, ClaudeFall, ClaudeTokenSource, RefreshingClaudeAuth,
};
#[cfg(not(target_family = "wasm"))]
pub use federation::{ClaudeIdentityTokenSource, ClaudeTokenCache, ClaudeWorkloadIdentity};
#[cfg(not(target_family = "wasm"))]
pub use home::ClaudeHomeLogin;
pub use openai_responses::is_openai_model;
pub use pool::ClaudeAuthPool;
pub use root_region::{RegionError, RootRegion, checksum as root_region_checksum};
pub use thread::{
    CreateReason, MESSAGE_THREADS_BETA, MessageThread, THREAD_IDLE_EXPIRY, ThreadErrorCode,
    ThreadMode, ThreadParam, ThreadRecovery, ThreadTurn,
};
pub use wire_cache::{ExternalChunk, WireBodySection, WireCache, WireChunkStore, WireStamp};
pub use wire_plan::{Hold, PlannedMessage, RecordBatch, RecordSource, Splice, spliced};

pub const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";

pub const ANTHROPIC_SUBSCRIPTION_MESSAGES_URL: &str =
    "https://api.anthropic.com/v1/messages?beta=true";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

pub const HEDGE_HEADER: &str = "x-nanocode-hedge";

#[cfg(not(target_family = "wasm"))]
pub const MESSAGES_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub const MESSAGES_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub const MESSAGES_HEAD_TIMEOUT: Duration = Duration::from_secs(600);

const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const EFFORT_UPDATES_BETA: &str = "per-turn-control-2026-07-01";
const COMPACTION_BETA: &str = "compact-2026-09-04";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const STRUCTURED_OUTPUTS_BETA: &str = "structured-outputs-2025-12-15";
pub const ASYNC_WAIT_TOOL_TYPE: &str = "wait_20261101";
pub const ASYNC_WAIT_TOOL_NAME: &str = "wait";
const TOOL_RESULT_STATUS: &str = "status";
const FIRST_PARTY_HOST: &str = "api.anthropic.com";
const GZIP_MIN_BODY_BYTES: usize = 4096;
const INVALID_JSON_MESSAGES: [&str; 2] = [
    "The request body is not valid JSON",
    "Failed to parse request: could not parse request body as JSON",
];

const TRANSIENT_PAYMENT_PROBLEMS: [&str; 3] = [
    "/reference#description/payment-failed",
    "https://paymentauth.org/problems/verification-failed",
    "https://paymentauth.org/problems/session/delta-too-small",
];

#[derive(Debug)]
pub enum ClaudeError {
    Http {
        status: u16,
        body: String,

        retry_after: Option<Duration>,

        should_retry: Option<bool>,
    },
    Transport(HttpError),
    Json(serde_json::Error),
    StreamError {
        kind: String,
        message: String,
    },
    Protocol(String),
    IncompleteStream,
    AuthUnavailable(ClaudeAuthUnavailable),
}

impl std::fmt::Display for ClaudeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { status, body, .. } => write!(formatter, "Messages HTTP {status}: {body}"),
            Self::Transport(value) => write!(formatter, "Messages transport: {value}"),
            Self::Json(value) => write!(formatter, "Messages JSON: {value}"),
            Self::StreamError { kind, message } => {
                write!(formatter, "Messages stream error {kind}: {message}")
            }
            Self::Protocol(value) => write!(formatter, "Messages protocol: {value}"),
            Self::IncompleteStream => {
                formatter.write_str("Messages stream ended before message_stop")
            }
            Self::AuthUnavailable(value) => std::fmt::Display::fmt(value, formatter),
        }
    }
}

impl std::error::Error for ClaudeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(value) => Some(value),
            Self::Json(value) => Some(value),
            Self::AuthUnavailable(value) => std::error::Error::source(value),
            _ => None,
        }
    }
}

impl From<HttpError> for ClaudeError {
    fn from(source: HttpError) -> Self {
        Self::Transport(source)
    }
}

impl From<serde_json::Error> for ClaudeError {
    fn from(source: serde_json::Error) -> Self {
        Self::Json(source)
    }
}

impl From<ClaudeAuthUnavailable> for ClaudeError {
    fn from(source: ClaudeAuthUnavailable) -> Self {
        Self::AuthUnavailable(source)
    }
}

impl ClaudeError {
    #[doc(hidden)]
    pub fn is_throttled(&self) -> bool {
        match self {
            Self::Http { status, .. } => matches!(status, 429 | 529),
            Self::StreamError { kind, .. } => {
                matches!(kind.as_str(), "rate_limit_error" | "overloaded_error")
            }
            _ => false,
        }
    }

    #[doc(hidden)]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Http {
                status,
                body,
                should_retry,
                ..
            } => should_retry.unwrap_or_else(|| {
                (retry::retryable_status_with_body(*status, body)
                    || (*status == 402 && transient_payment(body)))
                    && !upstream_rejected(body)
            }),
            Self::Transport(error) => transport::is_transient(error),
            Self::StreamError { kind, message } => {
                matches!(
                    kind.as_str(),
                    "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error"
                ) && !upstream_client_error(message)
            }
            Self::IncompleteStream => true,
            Self::Json(_) | Self::Protocol(_) | Self::AuthUnavailable(_) => false,
        }
    }
}

impl nanocode_agent_types::BackendFailure for ClaudeError {
    fn retryable(&self) -> bool {
        self.is_transient()
            && !matches!(
                self,
                Self::Http {
                    status: 402,
                    should_retry: None,
                    ..
                }
            )
    }

    fn rejected(&self) -> bool {
        !self.retryable()
            && match self {
                Self::Http { status, .. } => {
                    (400..500).contains(status) && !matches!(status, 408 | 409 | 425 | 429)
                }
                Self::StreamError { kind, .. } => kind == "invalid_request_error",
                _ => false,
            }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub(crate) fn retry_after(headers: &nanocode_http::types::header::HeaderMap) -> Option<Duration> {
    if let Some(delay) = retry::retry_after_ms(headers) {
        return Some(delay);
    }
    let value = headers
        .get(nanocode_http::types::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let deadline = nanocode_platform::parse_http_date(value)
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let now = nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .ok()?;
    Some(deadline.saturating_sub(now))
}

fn transient_payment(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|value| {
        value["type"]
            .as_str()
            .is_some_and(|kind| TRANSIENT_PAYMENT_PROBLEMS.contains(&kind))
    })
}

fn upstream_rejected(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|value| {
        [&value["detail"], &value["error"]["message"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(upstream_client_error)
    })
}

fn upstream_client_error(detail: &str) -> bool {
    detail
        .split_once(": ")
        .filter(|(code, _)| !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|(_, upstream)| serde_json::from_str::<Value>(upstream).ok())
        .and_then(|upstream| upstream["code"].as_u64())
        .and_then(|code| u16::try_from(code).ok())
        .is_some_and(|code| matches!(code, 400..=499) && !retry::retryable_status(code))
}

fn rejects_gzip(status: u16, from_anthropic: bool, body: &str) -> bool {
    matches!(status, 400 | 403 | 415)
        && !retry::is_cloudflare_waf_html(body)
        && (!from_anthropic || (status == 400 && invalid_json(body)))
}

fn invalid_json(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return bad_json(body.trim_end());
    };
    if value["type"] == "error"
        && let Some(message) = value["error"]["message"].as_str()
    {
        return INVALID_JSON_MESSAGES
            .iter()
            .any(|prefix| message.starts_with(prefix));
    }
    value["reason"] == "bad_json" && value["error"].as_str().is_some_and(bad_json)
}

fn bad_json(text: &str) -> bool {
    text.strip_prefix("bad json: ").is_some_and(|detail| {
        detail.starts_with("invalid character ")
            || matches!(
                detail,
                "unexpected EOF" | "unexpected end of JSON input" | "EOF"
            )
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    System,
}

/// Tool input JSON kept as raw bytes: serializes without a parsed-tree peak.
/// Wire-identical to serde_json::Value for JSON objects. A restored input shares the bytes of the
/// record it was read from rather than holding a copy.
const RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

#[derive(Clone)]
pub struct RawInput(Repr);

#[derive(Clone)]
enum Repr {
    Owned(Arc<Box<RawValue>>),
    Shared(nanocode_sync::SharedStr),
}

impl RawInput {
    pub fn get(&self) -> &str {
        match &self.0 {
            Repr::Owned(raw) => raw.get(),
            Repr::Shared(shared) => shared.as_str(),
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::from_str(self.get()).unwrap_or(Value::Null)
    }

    /// The value's compact encoding, written once into a buffer of its exact length: a large
    /// input is held as the value and its encoding, not through a doubling buffer as well.
    pub fn from_value(v: &Value) -> Self {
        struct Counted(usize);
        impl std::io::Write for Counted {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counted = Counted(0);
        serde_json::to_writer(&mut counted, v).expect("a Value serializes to JSON");
        let mut bytes = Vec::with_capacity(counted.0);
        serde_json::to_writer(&mut bytes, v).expect("a Value serializes to JSON");
        let text = String::from_utf8(bytes).expect("JSON is UTF-8");
        Self(Repr::Owned(Arc::new(
            RawValue::from_string(text).expect("a Value serializes to JSON"),
        )))
    }

    pub fn from_string(s: String) -> Result<Self, serde_json::Error> {
        RawValue::from_string(s).map(|raw| Self(Repr::Owned(Arc::new(raw))))
    }

    /// The input as bytes that another owner, such as a response record, already holds.
    pub fn shared(shared: nanocode_sync::SharedStr) -> Result<Self, serde_json::Error> {
        serde_json::from_str::<&RawValue>(shared.as_str())?;
        Ok(Self(Repr::Shared(shared)))
    }

    pub fn empty_object() -> Self {
        Self(Repr::Owned(Arc::new(
            RawValue::from_string("{}".to_owned()).expect("valid JSON"),
        )))
    }

    pub fn is_object(&self) -> bool {
        self.get().as_bytes().first() == Some(&b'{')
    }
}

impl std::fmt::Debug for RawInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RawInput").field(&self.get()).finish()
    }
}

impl PartialEq for RawInput {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Default for RawInput {
    fn default() -> Self {
        Self::empty_object()
    }
}

impl std::fmt::Display for RawInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.get())
    }
}

impl Serialize for RawInput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct(RAW_VALUE_TOKEN, 1)?;
        state.serialize_field(RAW_VALUE_TOKEN, self.get())?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for RawInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RawInputVisitor;

        impl<'de> serde::de::Visitor<'de> for RawInputVisitor {
            type Value = RawInput;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::Bool(value)))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::Number(value.into())))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::Number(value.into())))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(
                    &serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number),
                ))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::String(value.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::String(value)))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::Null))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawInput::from_value(&Value::Null))
            }

            fn visit_newtype_struct<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                Value::deserialize(deserializer).map(|v| RawInput::from_value(&v))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Value>()? {
                    items.push(item);
                }
                Ok(RawInput::from_value(&Value::Array(items)))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let Some(first_key) = map.next_key::<String>()? else {
                    return Ok(RawInput::empty_object());
                };
                if first_key == RAW_VALUE_TOKEN {
                    let raw: String = map.next_value()?;
                    return RawInput::from_string(raw).map_err(serde::de::Error::custom);
                }
                let mut object = serde_json::Map::new();
                object.insert(first_key, map.next_value::<Value>()?);
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    object.insert(key, value);
                }
                Ok(RawInput::from_value(&Value::Object(object)))
            }
        }

        deserializer.deserialize_newtype_struct(RAW_VALUE_TOKEN, RawInputVisitor)
    }
}

impl From<Value> for RawInput {
    fn from(v: Value) -> Self {
        Self::from_value(&v)
    }
}

impl From<Box<RawValue>> for RawInput {
    fn from(raw: Box<RawValue>) -> Self {
        Self(Repr::Owned(Arc::new(raw)))
    }
}

#[cfg(not(target_family = "wasm"))]
fn empty_raw_input() -> RawInput {
    RawInput::empty_object()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(not(target_family = "wasm"), derive(Deserialize))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Image {
        source: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Document {
        source: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Text {
        text: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolUse {
        id: String,
        name: String,
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ServerToolUse {
        id: String,
        name: String,
        #[serde(default = "empty_raw_input")]
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    WebFetchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolSearchToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    CodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    BashCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    TextEditorCodeExecutionToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolUse {
        id: String,
        name: String,
        server_name: String,
        #[serde(default = "empty_raw_input")]
        input: RawInput,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolResult {
        tool_use_id: String,
        content: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    McpToolListing {
        mcp_server_name: String,
        tools: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    RedactedThinking {
        data: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    Compaction {
        content: String,
        signature: String,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolAddition {
        tool: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
    ToolRemoval {
        tool: Value,
        #[serde(flatten)]
        extra: BTreeMap<String, Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(not(target_family = "wasm"), derive(Deserialize))]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<Value>),
}

#[cfg(target_family = "wasm")]
impl<'de> Deserialize<'de> for ToolResultContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(text) => Ok(Self::Text(text)),
            Value::Array(blocks) => Ok(Self::Blocks(blocks)),
            _ => Err(serde::de::Error::custom(
                "data did not match any variant of untagged enum ToolResultContent",
            )),
        }
    }
}

#[cfg(target_family = "wasm")]
struct Fields(serde_json::Map<String, Value>);

#[cfg(target_family = "wasm")]
impl Fields {
    fn value(&mut self, name: &'static str) -> Result<Value, serde_json::Error> {
        self.0
            .remove(name)
            .ok_or_else(|| serde::de::Error::missing_field(name))
    }

    fn take<T: serde::de::DeserializeOwned>(
        &mut self,
        name: &'static str,
    ) -> Result<T, serde_json::Error> {
        serde_json::from_value(self.value(name)?)
    }

    fn string(&mut self, name: &'static str) -> Result<String, serde_json::Error> {
        String::deserialize(self.value(name)?)
    }

    fn index(&mut self, name: &'static str) -> Result<usize, serde_json::Error> {
        usize::deserialize(self.value(name)?)
    }

    fn fields(&mut self, name: &'static str) -> Result<Self, serde_json::Error> {
        serde_json::Map::deserialize(self.value(name)?).map(Self)
    }

    fn defaulted_string(&mut self, name: &'static str) -> Result<String, serde_json::Error> {
        self.0
            .remove(name)
            .map_or_else(|| Ok(String::new()), String::deserialize)
    }

    fn object(&mut self, name: &'static str) -> Value {
        self.0.remove(name).unwrap_or_else(empty_object)
    }

    fn extra(self) -> BTreeMap<String, Value> {
        let mut extra = BTreeMap::new();
        for (key, value) in self.0 {
            extra.insert(key, value);
        }
        extra
    }
}

#[cfg(target_family = "wasm")]
const CONTENT_BLOCK_TYPES: &[&str] = &[
    "image",
    "document",
    "text",
    "tool_use",
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "tool_search_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "mcp_tool_use",
    "mcp_tool_result",
    "mcp_tool_listing",
    "tool_result",
    "thinking",
    "redacted_thinking",
    "compaction",
    "tool_addition",
    "tool_removal",
];

#[cfg(target_family = "wasm")]
impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = Fields(serde_json::Map::deserialize(deserializer)?);
        Self::from_fields(fields).map_err(serde::de::Error::custom)
    }
}

#[cfg(target_family = "wasm")]
impl ContentBlock {
    fn from_fields(mut fields: Fields) -> Result<Self, serde_json::Error> {
        let kind = fields.string("type")?;
        Ok(match kind.as_str() {
            "image" => Self::Image {
                source: fields.value("source")?,
                extra: fields.extra(),
            },
            "document" => Self::Document {
                source: fields.value("source")?,
                extra: fields.extra(),
            },
            "text" => Self::Text {
                text: fields.string("text")?,
                extra: fields.extra(),
            },
            "tool_use" => Self::ToolUse {
                id: fields.string("id")?,
                name: fields.string("name")?,
                input: RawInput::from_value(&fields.value("input")?),
                extra: fields.extra(),
            },
            "server_tool_use" => Self::ServerToolUse {
                id: fields.string("id")?,
                name: fields.string("name")?,
                input: RawInput::from_value(&fields.object("input")),
                extra: fields.extra(),
            },
            "web_search_tool_result" => Self::WebSearchToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "web_fetch_tool_result" => Self::WebFetchToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "tool_search_tool_result" => Self::ToolSearchToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "code_execution_tool_result" => Self::CodeExecutionToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "bash_code_execution_tool_result" => Self::BashCodeExecutionToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "text_editor_code_execution_tool_result" => Self::TextEditorCodeExecutionToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "mcp_tool_use" => Self::McpToolUse {
                id: fields.string("id")?,
                name: fields.string("name")?,
                server_name: fields.string("server_name")?,
                input: RawInput::from_value(&fields.object("input")),
                extra: fields.extra(),
            },
            "mcp_tool_result" => Self::McpToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: fields.value("content")?,
                extra: fields.extra(),
            },
            "mcp_tool_listing" => Self::McpToolListing {
                mcp_server_name: fields.string("mcp_server_name")?,
                tools: fields.value("tools")?,
                extra: fields.extra(),
            },
            "tool_result" => Self::ToolResult {
                tool_use_id: fields.string("tool_use_id")?,
                content: ToolResultContent::deserialize(fields.value("content")?)?,
                is_error: fields
                    .0
                    .remove("is_error")
                    .map_or(Ok(None), Option::<bool>::deserialize)?,
                extra: fields.extra(),
            },
            "thinking" => Self::Thinking {
                thinking: fields.string("thinking")?,
                signature: fields.defaulted_string("signature")?,
                extra: fields.extra(),
            },
            "redacted_thinking" => Self::RedactedThinking {
                data: fields.string("data")?,
                extra: fields.extra(),
            },
            "compaction" => Self::Compaction {
                content: fields.string("content")?,
                signature: fields.string("signature")?,
                extra: fields.extra(),
            },
            "tool_addition" => Self::ToolAddition {
                tool: fields.value("tool")?,
                extra: fields.extra(),
            },
            "tool_removal" => Self::ToolRemoval {
                tool: fields.value("tool")?,
                extra: fields.extra(),
            },
            _ => {
                return Err(serde::de::Error::unknown_variant(
                    &kind,
                    CONTENT_BLOCK_TYPES,
                ));
            }
        })
    }
}

#[cfg(target_family = "wasm")]
fn empty_object() -> Value {
    serde_json::json!({})
}

fn is_false(value: &bool) -> bool {
    !value
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            extra: BTreeMap::new(),
        }
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse {
            id: id.into(),
            name: name.into(),
            input: RawInput::from_value(&input),
            extra: BTreeMap::new(),
        }
    }

    pub fn tool_result(id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content: ToolResultContent::Text(content.into()),
            is_error: is_error.then_some(true),
            extra: BTreeMap::new(),
        }
    }

    pub fn tool_result_content(
        id: impl Into<String>,
        content: ToolResultContent,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content,
            is_error: is_error.then_some(true),
            extra: BTreeMap::new(),
        }
    }

    pub fn tool_result_blocks(id: impl Into<String>, blocks: Vec<Value>, is_error: bool) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content: ToolResultContent::Blocks(blocks),
            is_error: is_error.then_some(true),
            extra: BTreeMap::new(),
        }
    }

    pub fn tool_result_with_status(
        id: impl Into<String>,
        content: ToolResultContent,
        status: ToolResultStatus,
    ) -> Self {
        Self::ToolResult {
            tool_use_id: id.into(),
            content,
            is_error: None,
            extra: BTreeMap::from([(TOOL_RESULT_STATUS.into(), Value::from(status.as_str()))]),
        }
    }

    pub fn tool_result_status(&self) -> Option<ToolResultStatus> {
        match self {
            Self::ToolResult { extra, .. } => extra
                .get(TOOL_RESULT_STATUS)
                .and_then(Value::as_str)
                .and_then(ToolResultStatus::parse),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolResultStatus {
    Running,
    Completed,
    Failed,
}

impl ToolResultStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: vec![ContentBlock::text(text)],
            output_config: None,
        }
    }

    pub const fn tool_results(content: Vec<ContentBlock>) -> Self {
        Self {
            role: Role::User,
            content,
            output_config: None,
        }
    }

    pub const fn effort(effort: Effort) -> Self {
        Self {
            role: Role::System,
            content: Vec::new(),
            output_config: Some(OutputConfig {
                effort: Some(effort),
                format: None,
            }),
        }
    }

    pub const fn is_effort_update(&self) -> bool {
        matches!(self.role, Role::System) && self.output_config.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: std::sync::Arc<str>,
    pub input_schema: nanocode_types_core::responses::JsonSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub defer_loading: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerToolDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(flatten)]
    pub options: BTreeMap<String, Value>,
}
impl ServerToolDefinition {
    pub fn tool_search_bm25() -> Self {
        Self {
            kind: "tool_search_tool_bm25_20251119".into(),
            name: "tool_search_tool_bm25".into(),
            options: BTreeMap::new(),
        }
    }
    pub fn tool_search_regex() -> Self {
        Self {
            kind: "tool_search_tool_regex_20251119".into(),
            name: "tool_search_tool_regex".into(),
            options: BTreeMap::new(),
        }
    }
    pub fn web_search_basic(max_uses: u32) -> Self {
        Self {
            kind: "web_search_20250305".into(),
            name: "web_search".into(),
            options: BTreeMap::from([("max_uses".into(), Value::from(max_uses))]),
        }
    }

    pub fn web_search_current(max_uses: u32) -> Self {
        Self {
            kind: "web_search_20260318".into(),
            name: "web_search".into(),
            options: BTreeMap::from([("max_uses".into(), Value::from(max_uses))]),
        }
    }

    pub fn web_fetch_current(max_uses: u32) -> Self {
        Self {
            kind: "web_fetch_20260318".into(),
            name: "web_fetch".into(),
            options: BTreeMap::from([("max_uses".into(), Value::from(max_uses))]),
        }
    }

    pub fn async_wait(max_wait_seconds: Option<u32>) -> Self {
        Self {
            kind: ASYNC_WAIT_TOOL_TYPE.into(),
            name: ASYNC_WAIT_TOOL_NAME.into(),
            options: max_wait_seconds
                .map(|seconds| BTreeMap::from([("max_wait_seconds".into(), Value::from(seconds))]))
                .unwrap_or_default(),
        }
    }

    pub fn code_execution_current() -> Self {
        Self {
            kind: "code_execution_20260521".into(),
            name: "code_execution".into(),
            options: BTreeMap::new(),
        }
    }
    pub fn web_fetch_basic(max_uses: u32) -> Self {
        Self {
            kind: "web_fetch_20250910".into(),
            name: "web_fetch".into(),
            options: BTreeMap::from([("max_uses".into(), Value::from(max_uses))]),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClaudeToolSpec {
    Client(ToolDefinition),
    Server(ServerToolDefinition),
}
impl From<ToolDefinition> for ClaudeToolSpec {
    fn from(value: ToolDefinition) -> Self {
        Self::Client(value)
    }
}
impl From<ServerToolDefinition> for ClaudeToolSpec {
    fn from(value: ServerToolDefinition) -> Self {
        Self::Server(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: CacheType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
}
impl CacheControl {
    pub const fn ephemeral() -> Self {
        Self {
            kind: CacheType::Ephemeral,
            ttl: None,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheType {
    Ephemeral,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Standard,
    Fast,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<Speed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<std::sync::Arc<Value>>,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ClaudeToolSpec>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub effort_updates: bool,
}

impl CacheControl {
    const fn effective_ttl(&self) -> CacheTtl {
        match self.ttl {
            Some(ttl) => ttl,
            None => CacheTtl::FiveMinutes,
        }
    }
}

const CACHE_BREAKPOINTS: usize = 4;

const INELIGIBLE_CACHE_TARGET: &str = "cache_control cannot target thinking or empty text blocks";
const INVALID_CACHE_CONTROL: &str = "invalid cache_control type or TTL";

const CACHE_SHORT_TTL: u8 = 1 << 0;
const CACHE_LONG_TTL: u8 = 1 << 1;
const CACHE_LONG_AFTER_SHORT: u8 = 1 << 2;
const CACHE_LAST_SHIFT: u8 = 3;
const CACHE_LAST_MASK: u8 = 0b11 << CACHE_LAST_SHIFT;
const CACHE_LAST_NONE: u8 = 0 << CACHE_LAST_SHIFT;
const CACHE_LAST_UNMARKED: u8 = 1 << CACHE_LAST_SHIFT;
const CACHE_LAST_FIVE_MIN: u8 = 2 << CACHE_LAST_SHIFT;
const CACHE_LAST_ONE_HOUR: u8 = 3 << CACHE_LAST_SHIFT;
const CACHE_INVALID_SHIFT: u8 = 5;
const CACHE_INVALID_MASK: u8 = 0b11 << CACHE_INVALID_SHIFT;
const CACHE_INVALID_NONE: u8 = 0 << CACHE_INVALID_SHIFT;
const CACHE_INVALID_INELIGIBLE: u8 = 1 << CACHE_INVALID_SHIFT;
const CACHE_INVALID_CONTROL: u8 = 2 << CACHE_INVALID_SHIFT;
const CACHE_TOOL_CHANGES: u8 = 1 << 7;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CacheLayout {
    breakpoints: u16,
    bits: u8,
}

impl CacheLayout {
    const fn encode_last(ttl: Option<CacheTtl>) -> u8 {
        match ttl {
            None => CACHE_LAST_UNMARKED,
            Some(CacheTtl::FiveMinutes) => CACHE_LAST_FIVE_MIN,
            Some(CacheTtl::OneHour) => CACHE_LAST_ONE_HOUR,
        }
    }

    const fn last_eligible(self) -> Option<Option<CacheTtl>> {
        match self.bits & CACHE_LAST_MASK {
            CACHE_LAST_UNMARKED => Some(None),
            CACHE_LAST_FIVE_MIN => Some(Some(CacheTtl::FiveMinutes)),
            CACHE_LAST_ONE_HOUR => Some(Some(CacheTtl::OneHour)),
            _ => None,
        }
    }

    const fn invalid_message(self) -> Option<&'static str> {
        match self.bits & CACHE_INVALID_MASK {
            CACHE_INVALID_INELIGIBLE => Some(INELIGIBLE_CACHE_TARGET),
            CACHE_INVALID_CONTROL => Some(INVALID_CACHE_CONTROL),
            _ => None,
        }
    }

    const fn push(&mut self, ttl: CacheTtl) {
        self.breakpoints = self.breakpoints.saturating_add(1);
        match ttl {
            CacheTtl::FiveMinutes => self.bits |= CACHE_SHORT_TTL,
            CacheTtl::OneHour => {
                if self.bits & CACHE_SHORT_TTL != 0 {
                    self.bits |= CACHE_LONG_AFTER_SHORT;
                }
                self.bits |= CACHE_LONG_TTL;
            }
        }
    }

    const fn marked(&mut self, ttl: Option<CacheTtl>) {
        if let Some(ttl) = ttl {
            self.push(ttl);
        }
        self.bits = (self.bits & !CACHE_LAST_MASK) | Self::encode_last(ttl);
    }

    fn block(&mut self, control: Option<&Value>, eligible: bool) {
        if self.bits & CACHE_INVALID_MASK != CACHE_INVALID_NONE {
            return;
        }
        let ttl = match control {
            None => None,
            Some(_) if !eligible => {
                self.bits = (self.bits & !CACHE_INVALID_MASK) | CACHE_INVALID_INELIGIBLE;
                return;
            }
            Some(value) => match CacheControl::deserialize(value) {
                Ok(control) => Some(control.effective_ttl()),
                Err(_) => {
                    self.bits = (self.bits & !CACHE_INVALID_MASK) | CACHE_INVALID_CONTROL;
                    return;
                }
            },
        };
        if let Some(ttl) = ttl {
            self.push(ttl);
        }
        if eligible {
            self.bits = (self.bits & !CACHE_LAST_MASK) | Self::encode_last(ttl);
        }
    }

    fn message(message: &Message) -> Self {
        let mut layout = Self::default();
        for block in &message.content {
            let (control, eligible) = block.cache_slot();
            layout.block(control, eligible);
        }
        layout
    }

    const fn then(self, next: Self) -> Self {
        if self.bits & CACHE_INVALID_MASK != CACHE_INVALID_NONE {
            return self;
        }
        let mut bits =
            (self.bits | next.bits) & (CACHE_SHORT_TTL | CACHE_LONG_TTL | CACHE_LONG_AFTER_SHORT);
        if (self.bits & CACHE_SHORT_TTL != 0) && (next.bits & CACHE_LONG_TTL != 0) {
            bits |= CACHE_LONG_AFTER_SHORT;
        }
        let last = if next.bits & CACHE_LAST_MASK != CACHE_LAST_NONE {
            next.bits & CACHE_LAST_MASK
        } else {
            self.bits & CACHE_LAST_MASK
        };
        bits |= last | (next.bits & CACHE_INVALID_MASK);
        Self {
            breakpoints: self.breakpoints.saturating_add(next.breakpoints),
            bits,
        }
    }

    fn validate(mut self, automatic: Option<&CacheControl>) -> Result<usize, ClaudeError> {
        if let Some(invalid) = self.invalid_message() {
            return Err(ClaudeError::Protocol(invalid.into()));
        }
        if let (Some(automatic), Some(last)) = (automatic, self.last_eligible()) {
            let ttl = automatic.effective_ttl();
            if let Some(explicit) = last {
                if explicit != ttl {
                    return Err(ClaudeError::Protocol(
                        "automatic cache TTL conflicts with the final cache breakpoint".into(),
                    ));
                }
            } else {
                self.push(ttl);
            }
        }
        if usize::from(self.breakpoints) > CACHE_BREAKPOINTS {
            return Err(ClaudeError::Protocol(
                "at most four cache breakpoints are allowed".into(),
            ));
        }
        if self.bits & CACHE_LONG_AFTER_SHORT != 0 {
            return Err(ClaudeError::Protocol(
                "1h cache breakpoints must precede 5m cache breakpoints".into(),
            ));
        }
        Ok(usize::from(self.breakpoints))
    }
}

pub const LAYOUT_BYTES: usize = 6;

#[doc(hidden)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageLayout {
    cache: CacheLayout,
    system_message: bool,
}

fn has_layout_marker(json: &str) -> bool {
    const MARKERS: [&[u8]; 5] = [
        b"\"cache_control\"",
        b"\"thinking\"",
        b"\"redacted_thinking\"",
        b"\"text\":\"\"",
        b"\"text\": ",
    ];
    let bytes = json.as_bytes();
    memchr::memchr_iter(b'"', bytes).any(|at| {
        let rest = &bytes[at..];
        MARKERS.iter().any(|marker| rest.starts_with(marker))
    })
}

impl MessageLayout {
    #[must_use]
    pub const fn plain_eligible() -> Self {
        Self {
            cache: CacheLayout {
                breakpoints: 0,
                bits: CACHE_LAST_UNMARKED,
            },
            system_message: false,
        }
    }

    const fn tool_changes(self) -> bool {
        self.cache.bits & CACHE_TOOL_CHANGES != 0
    }

    const fn has_system_message(self) -> bool {
        self.system_message
    }

    #[must_use]
    pub fn from_json(role: Role, json: &str) -> Option<Self> {
        let prefix_ok = match role {
            Role::User => json.starts_with("{\"role\":\"user\",\"content\":[{"),
            Role::Assistant => json.starts_with("{\"role\":\"assistant\",\"content\":[{"),
            Role::System => false,
        };
        if prefix_ok && !has_layout_marker(json) {
            return Some(Self::plain_eligible());
        }
        None
    }

    pub(crate) fn message(message: &Message) -> Self {
        let mut cache = CacheLayout::message(message);
        if message.role == Role::System
            && message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolAddition { .. } | ContentBlock::ToolRemoval { .. }
                )
            })
        {
            cache.bits |= CACHE_TOOL_CHANGES;
        }
        Self {
            cache,
            system_message: message.role == Role::System,
        }
    }

    pub(crate) const fn then(self, next: Self) -> Self {
        let mut cache = self.cache.then(next.cache);
        cache.bits |= (self.cache.bits | next.cache.bits) & CACHE_TOOL_CHANGES;
        Self {
            cache,
            system_message: self.system_message || next.system_message,
        }
    }

    #[must_use]
    pub fn packed(&self) -> Option<[u8; LAYOUT_BYTES]> {
        if self.cache.invalid_message().is_some() {
            return None;
        }
        let breakpoints = u32::try_from(self.cache.breakpoints).ok()?;
        let last = match self.cache.last_eligible() {
            None => 0,
            Some(None) => 1,
            Some(Some(CacheTtl::FiveMinutes)) => 2,
            Some(Some(CacheTtl::OneHour)) => 3,
        };
        let flags = u8::from(self.cache.bits & CACHE_SHORT_TTL != 0)
            | u8::from(self.cache.bits & CACHE_LONG_TTL != 0) << 1
            | u8::from(self.cache.bits & CACHE_LONG_AFTER_SHORT != 0) << 2
            | u8::from(self.tool_changes()) << 3
            | u8::from(self.system_message) << 4;
        let mut packed = [0; LAYOUT_BYTES];
        packed[..4].copy_from_slice(&breakpoints.to_le_bytes());
        packed[4] = last;
        packed[5] = flags;
        Some(packed)
    }

    #[must_use]
    pub fn unpacked(packed: [u8; LAYOUT_BYTES]) -> Option<Self> {
        let [b0, b1, b2, b3, last, flags] = packed;
        let last_bits = match last {
            0 => CACHE_LAST_NONE,
            1 => CACHE_LAST_UNMARKED,
            2 => CACHE_LAST_FIVE_MIN,
            3 => CACHE_LAST_ONE_HOUR,
            _ => return None,
        };
        if flags >> 5 != 0 {
            return None;
        }
        let breakpoints = u16::try_from(u32::from_le_bytes([b0, b1, b2, b3])).ok()?;
        let mut bits = last_bits;
        if flags & 1 != 0 {
            bits |= CACHE_SHORT_TTL;
        }
        if flags & 2 != 0 {
            bits |= CACHE_LONG_TTL;
        }
        if flags & 4 != 0 {
            bits |= CACHE_LONG_AFTER_SHORT;
        }
        if flags & 8 != 0 {
            bits |= CACHE_TOOL_CHANGES;
        }
        let cache = CacheLayout { breakpoints, bits };
        Some(Self {
            cache,
            system_message: flags & 16 != 0,
        })
    }

    #[must_use]
    pub fn of<M: WireMessage>(messages: &[M]) -> Self {
        messages.iter().fold(Self::default(), |layout, message| {
            layout.then(message.layout())
        })
    }
}

#[doc(hidden)]
pub enum Encoded<'a> {
    Borrowed(&'a str),
    Shared(Arc<str>),
    Slice(nanocode_sync::SharedStr),
    Owned(String),
}

impl std::ops::Deref for Encoded<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(json) => json,
            Self::Shared(json) => json,
            Self::Slice(json) => json.as_str(),
            Self::Owned(json) => json,
        }
    }
}

#[doc(hidden)]
pub enum MessageView<'a> {
    Borrowed(&'a Message),
    Shared(Arc<Message>),
}

impl std::ops::Deref for MessageView<'_> {
    type Target = Message;

    fn deref(&self) -> &Message {
        match self {
            Self::Borrowed(message) => message,
            Self::Shared(message) => message,
        }
    }
}

#[doc(hidden)]
pub trait WireMessage {
    fn message(&self) -> MessageView<'_>;

    fn wire_id(&self) -> Option<u64> {
        None
    }

    fn append_cold_run(
        _messages: &[Self],
        _at: usize,
        _out: &mut String,
        _ranges: &mut Vec<std::ops::Range<usize>>,
    ) -> usize
    where
        Self: Sized,
    {
        0
    }

    fn layout(&self) -> MessageLayout {
        MessageLayout::message(&self.message())
    }

    fn encoded<'a>(
        &'a self,
        _subscription: bool,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        encode(&self.message()).map(Encoded::Owned)
    }

    fn digests(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        Ok(MessageDigests::of(&self.encoded(false, encode)?))
    }

    fn wire_check(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<u64, ClaudeError> {
        self.encoded(false, encode).map(|json| message_check(&json))
    }

    fn planned(&self) -> Option<PlannedMessage> {
        None
    }

    fn compacted(&self) -> bool {
        self.message()
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Compaction { .. }))
    }

    fn shared_wire(&self) -> Option<nanocode_sync::SharedStr> {
        None
    }

    fn external_wire(&self) -> Option<(Arc<ExternalChunk>, std::ops::Range<usize>)> {
        None
    }

    fn adopt_wire(&self, _slice: nanocode_sync::SharedStr) {}

    fn adopt_wire_external(
        &self,
        _chunk: Arc<ExternalChunk>,
        _range: std::ops::Range<usize>,
        _json: &str,
    ) {
    }
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct MessageDigests {
    sent: nanocode_digest::Hash,
    read: nanocode_digest::Hash,
    check: u64,
}

impl MessageDigests {
    #[must_use]
    pub const fn sent(&self) -> nanocode_digest::Hash {
        self.sent
    }

    pub(crate) fn marked(&self) -> bool {
        self.read != self.sent
    }

    #[must_use]
    pub fn of(json: &str) -> Self {
        let sent = nanocode_digest::blake3(json.as_bytes());
        let mut read = nanocode_digest::Blake3::new();
        let mut rest = json;
        let mut marked = false;
        while let Some((kept, after)) = cache_marker(rest) {
            read.update(kept.as_bytes());
            rest = after;
            marked = true;
        }
        let read = if marked {
            read.update(rest.as_bytes());
            read.finalize()
        } else {
            sent
        };
        Self {
            sent,
            read,
            check: message_check(json),
        }
    }
}

impl WireMessage for Message {
    fn message(&self) -> MessageView<'_> {
        MessageView::Borrowed(self)
    }
}

impl<T: WireMessage + ?Sized> WireMessage for &T {
    fn message(&self) -> MessageView<'_> {
        (**self).message()
    }

    #[inline]
    fn wire_id(&self) -> Option<u64> {
        (**self).wire_id()
    }

    fn layout(&self) -> MessageLayout {
        (**self).layout()
    }

    fn encoded<'a>(
        &'a self,
        subscription: bool,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<Encoded<'a>, ClaudeError> {
        (**self).encoded(subscription, encode)
    }

    fn digests(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<MessageDigests, ClaudeError> {
        (**self).digests(encode)
    }

    fn wire_check(
        &self,
        encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
    ) -> Result<u64, ClaudeError> {
        (**self).wire_check(encode)
    }

    fn planned(&self) -> Option<PlannedMessage> {
        (**self).planned()
    }

    fn compacted(&self) -> bool {
        (**self).compacted()
    }

    fn shared_wire(&self) -> Option<nanocode_sync::SharedStr> {
        (**self).shared_wire()
    }

    fn external_wire(&self) -> Option<(Arc<ExternalChunk>, std::ops::Range<usize>)> {
        (**self).external_wire()
    }

    fn adopt_wire(&self, slice: nanocode_sync::SharedStr) {
        (**self).adopt_wire(slice);
    }

    fn adopt_wire_external(
        &self,
        chunk: Arc<ExternalChunk>,
        range: std::ops::Range<usize>,
        json: &str,
    ) {
        (**self).adopt_wire_external(chunk, range, json);
    }
}

impl WireMessage for std::borrow::Cow<'_, Message> {
    fn message(&self) -> MessageView<'_> {
        MessageView::Borrowed(self)
    }
}

fn validate_cache_layout(
    tools: &[ClaudeToolSpec],
    system: Option<&Value>,
    messages: MessageLayout,
    automatic: Option<&CacheControl>,
) -> Result<usize, ClaudeError> {
    let mut layout = CacheLayout::default();
    for tool in tools {
        match tool {
            ClaudeToolSpec::Client(tool) => {
                layout.marked(tool.cache_control.as_ref().map(CacheControl::effective_ttl));
            }
            ClaudeToolSpec::Server(tool) => {
                layout.block(tool.options.get("cache_control"), true);
            }
        }
    }
    match system {
        Some(Value::String(text)) => layout.block(None, !text.is_empty()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                layout.block(block.get("cache_control"), cacheable_json_block(block));
            }
        }
        _ => {}
    }
    layout.then(messages.cache).validate(automatic)
}

pub fn fingerprint(value: &impl Serialize) -> String {
    fingerprint_bytes(&serde_json::to_vec(value).unwrap_or_default())
}

#[doc(hidden)]
pub fn fingerprint_bytes(bytes: &[u8]) -> String {
    format!("{:016x}", nanocode_digest::xxh64(bytes, 0))
}

#[doc(hidden)]
pub fn cache_tail<M: WireMessage>(messages: &[M]) -> Option<(usize, usize)> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            message
                .message()
                .content
                .iter()
                .rposition(|block| block.cache_slot().1)
                .map(|block| (index, block))
        })
}

fn mark_system_tail(system: Option<&mut Value>, marker: Value) {
    if let Some(Value::Array(blocks)) = system
        && let Some(block) = blocks
            .iter_mut()
            .rev()
            .find(|block| cacheable_json_block(block))
        && let Some(block) = block.as_object_mut()
    {
        block.entry("cache_control").or_insert(marker);
    }
}

impl MessagesRequest {
    fn head(&self) -> Self {
        let Self {
            model,
            max_tokens,
            cache_control,
            output_config,
            speed,
            tool_choice,
            thinking,
            context_management,
            compaction,
            diagnostics,
            system,
            messages: _,
            container,
            tools,
            effort_updates,
        } = self;
        Self {
            model: model.clone(),
            max_tokens: *max_tokens,
            cache_control: cache_control.clone(),
            output_config: output_config.clone(),
            speed: *speed,
            tool_choice: tool_choice.clone(),
            thinking: thinking.clone(),
            context_management: context_management.clone(),
            compaction: compaction.clone(),
            diagnostics: diagnostics.clone(),
            system: system.clone(),
            messages: Vec::new(),
            container: container.clone(),
            tools: tools.clone(),
            effort_updates: *effort_updates,
        }
    }

    pub fn apply_cache_ttl(&mut self) {
        let ttl = self.cache_control.as_ref().and_then(|control| control.ttl);
        let ttl_value = ttl.map(|ttl| serde_json::to_value(ttl).expect("cache TTL serializes"));
        if let Some(Value::Array(blocks)) = self.system.as_deref() {
            let stale = blocks
                .iter()
                .filter_map(|block| block.get("cache_control"))
                .filter_map(Value::as_object)
                .any(|control| control.get("ttl") != ttl_value.as_ref());
            if stale
                && let Some(Value::Array(blocks)) =
                    self.system.as_mut().map(std::sync::Arc::make_mut)
            {
                for control in blocks
                    .iter_mut()
                    .filter_map(|block| block.get_mut("cache_control"))
                    .filter_map(Value::as_object_mut)
                {
                    match &ttl_value {
                        Some(value) => {
                            control.insert("ttl".to_owned(), value.clone());
                        }
                        None => {
                            control.remove("ttl");
                        }
                    }
                }
            }
        }
        for tool in &mut self.tools {
            match tool {
                ClaudeToolSpec::Client(tool) => {
                    if let Some(control) = tool.cache_control.as_mut() {
                        control.ttl = ttl;
                    }
                }
                ClaudeToolSpec::Server(tool) => {
                    if let Some(control) = tool
                        .options
                        .get_mut("cache_control")
                        .and_then(Value::as_object_mut)
                    {
                        match &ttl_value {
                            Some(value) => {
                                control.insert("ttl".to_owned(), value.clone());
                            }
                            None => {
                                control.remove("ttl");
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn validate_cache_control(&self) -> Result<(), ClaudeError> {
        self.validate_cache_with(MessageLayout::of(&self.messages))
    }

    fn validate_cache_with(&self, messages: MessageLayout) -> Result<(), ClaudeError> {
        self.cache_breakpoints_with(messages).map(drop)
    }

    fn cache_breakpoints_with(&self, messages: MessageLayout) -> Result<usize, ClaudeError> {
        validate_cache_layout(
            &self.tools,
            self.system.as_deref(),
            messages,
            self.cache_control.as_ref(),
        )
    }

    pub fn cache_system_prefix(&mut self) -> Result<(), ClaudeError> {
        let layout = MessageLayout::of(&self.messages);
        self.cache_system_tail_with(layout, false)?;
        self.cache_tools_tail_with(layout, false, CACHE_BREAKPOINTS - 1)
    }

    #[doc(hidden)]
    pub fn cache_system_prefix_with<M: WireMessage>(
        &mut self,
        messages: &[M],
    ) -> Result<(), ClaudeError> {
        self.cache_system_prefix_for(messages, false)
    }

    #[doc(hidden)]
    pub fn cache_system_prefix_for<M: WireMessage>(
        &mut self,
        messages: &[M],
        subscription: bool,
    ) -> Result<(), ClaudeError> {
        let layout = MessageLayout::of(messages);
        self.cache_system_tail_with(layout, subscription)?;
        self.cache_tools_tail_with(layout, subscription, CACHE_BREAKPOINTS - 1)
    }

    #[doc(hidden)]
    pub fn cache_prefix_with(
        &mut self,
        messages: MessageLayout,
        subscription: bool,
    ) -> Result<(), ClaudeError> {
        self.cache_system_tail_with(messages, subscription)?;
        self.cache_tools_tail_with(messages, subscription, CACHE_BREAKPOINTS)
    }

    fn wire_cache_breakpoints_with(
        &self,
        messages: MessageLayout,
        subscription: bool,
    ) -> Result<usize, ClaudeError> {
        self.cache_breakpoints_with(messages).map(|used| {
            used + if subscription {
                subscription_wire::added_breakpoints(self.system.as_deref())
            } else {
                0
            }
        })
    }

    fn cache_tools_tail_with(
        &mut self,
        messages: MessageLayout,
        subscription: bool,
        limit: usize,
    ) -> Result<(), ClaudeError> {
        let Some(control) = self.cache_control.clone() else {
            return Ok(());
        };
        if self.tools.iter().any(|tool| match tool {
            ClaudeToolSpec::Client(tool) => tool.cache_control.is_some(),
            ClaudeToolSpec::Server(tool) => tool.options.contains_key("cache_control"),
        }) {
            return Ok(());
        }
        let Some(at) = self
            .tools
            .iter()
            .rposition(|tool| !matches!(tool, ClaudeToolSpec::Client(tool) if tool.defer_loading))
        else {
            return Ok(());
        };
        let marker = serde_json::to_value(&control)?;
        match &mut self.tools[at] {
            ClaudeToolSpec::Client(tool) => tool.cache_control = Some(control),
            ClaudeToolSpec::Server(tool) => {
                tool.options.insert("cache_control".to_owned(), marker);
            }
        }
        if !self
            .wire_cache_breakpoints_with(messages, subscription)
            .is_ok_and(|count| count <= limit)
        {
            match &mut self.tools[at] {
                ClaudeToolSpec::Client(tool) => tool.cache_control = None,
                ClaudeToolSpec::Server(tool) => {
                    tool.options.remove("cache_control");
                }
            }
        }
        Ok(())
    }

    fn cache_system_tail_with(
        &mut self,
        messages: MessageLayout,
        subscription: bool,
    ) -> Result<(), ClaudeError> {
        self.validate_cache_with(messages)?;
        let Some(control) = self.cache_control.as_ref() else {
            return Ok(());
        };
        let mut blocks = match self.system.as_deref() {
            Some(Value::String(text)) if !text.is_empty() => {
                vec![serde_json::json!({"type":"text","text":text})]
            }
            Some(Value::Array(blocks))
                if blocks
                    .iter()
                    .any(|block| block.get("cache_control").is_some()) =>
            {
                return Ok(());
            }
            Some(Value::Array(blocks)) => blocks.clone(),
            _ => return Ok(()),
        };
        let Some(block) = blocks.iter_mut().rev().find(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
        }) else {
            return Ok(());
        };
        block["cache_control"] = serde_json::to_value(control)?;
        let previous = self
            .system
            .replace(std::sync::Arc::new(Value::Array(blocks)));
        if !self
            .wire_cache_breakpoints_with(messages, subscription)
            .is_ok_and(|count| count <= CACHE_BREAKPOINTS)
        {
            self.system = previous;
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn cache_floors_with<M: WireMessage>(
        &mut self,
        layout: MessageLayout,
        messages: &mut [M],
        floors: [Option<usize>; 2],
        subscription: bool,
        owned: impl Fn(&mut M) -> &mut Message,
    ) -> Result<(), ClaudeError> {
        self.cache_floors_editing(layout, messages, floors, subscription, |message, edit| {
            edit(owned(message))
        })
    }

    #[doc(hidden)]
    pub fn cache_floors_editing<M: WireMessage>(
        &mut self,
        layout: MessageLayout,
        messages: &mut [M],
        floors: [Option<usize>; 2],
        subscription: bool,
        edit: impl Fn(
            &mut M,
            &mut dyn FnMut(&mut Message) -> Result<(), ClaudeError>,
        ) -> Result<(), ClaudeError>,
    ) -> Result<(), ClaudeError> {
        let Some(control) = self.cache_control.clone() else {
            return Ok(());
        };
        let mut blocks = Vec::new();
        for floor in floors.into_iter().flatten() {
            if let Some(at) = cache_tail(&messages[..floor])
                && !blocks.contains(&at)
                && messages[at.0].message().content[at.1]
                    .cache_slot()
                    .0
                    .is_none()
            {
                blocks.push(at);
            }
        }
        let room = |request: &Self| {
            let used = request.wire_cache_breakpoints_with(layout, subscription)?;
            CACHE_BREAKPOINTS.checked_sub(used).ok_or_else(|| {
                ClaudeError::Protocol("at most four cache breakpoints are allowed".into())
            })
        };
        let mut spare = match room(self) {
            Ok(spare) => spare,
            Err(err) => {
                if self.release_tools_marker()
                    && let Ok(spare) = room(self)
                {
                    spare
                } else {
                    let system = self.system.clone();
                    if self.release_system_marker_for(subscription) {
                        room(self)?
                    } else {
                        self.system = system;
                        return Err(err);
                    }
                }
            }
        };
        while blocks.len() > spare && self.release_tools_marker() {
            let next = room(self)?;
            if next > spare {
                spare = next;
            } else {
                break;
            }
        }
        if blocks.len() > spare {
            let system = self.system.clone();
            if self.release_system_marker_for(subscription) && room(self)? > spare {
                spare += 1;
            } else {
                self.system = system;
            }
        }
        for (message, block) in blocks.into_iter().take(spare) {
            edit(&mut messages[message], &mut |message| {
                message.content[block].set_cache_control(&control)
            })?;
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn release_tools_marker(&mut self) -> bool {
        for tool in self.tools.iter_mut().rev() {
            let removed = match tool {
                ClaudeToolSpec::Client(tool) => tool.cache_control.take().is_some(),
                ClaudeToolSpec::Server(tool) => tool.options.remove("cache_control").is_some(),
            };
            if removed {
                return true;
            }
        }
        false
    }

    #[doc(hidden)]
    pub fn release_system_marker(&mut self) -> bool {
        self.release_system_marker_for(true)
    }

    #[doc(hidden)]
    pub fn release_system_marker_for(&mut self, subscription: bool) -> bool {
        let marked = match self.system.as_deref() {
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|block| block.get("cache_control").is_some())
                .count(),
            _ => 0,
        };
        if marked == 0 {
            return false;
        }
        if let Some(Value::Array(blocks)) = self.system.as_mut().map(std::sync::Arc::make_mut) {
            let block = if !subscription && marked >= 2 {
                blocks
                    .iter_mut()
                    .filter_map(Value::as_object_mut)
                    .find(|block| block.contains_key("cache_control"))
            } else {
                blocks
                    .iter_mut()
                    .rev()
                    .filter_map(Value::as_object_mut)
                    .find(|block| block.contains_key("cache_control"))
            };
            if let Some(block) = block {
                block.remove("cache_control");
            }
        }
        true
    }

    pub fn explicit_cache_tail(&mut self) -> Result<(), ClaudeError> {
        self.validate_cache_control()?;
        let Some(control) = self.cache_control.take() else {
            return Ok(());
        };
        let marker = serde_json::to_value(&control)?;
        match cache_tail(&self.messages) {
            Some((index, block)) => {
                self.messages[index].content[block]
                    .extra_mut()
                    .entry("cache_control".to_owned())
                    .or_insert(marker);
            }
            None => mark_system_tail(self.system.as_mut().map(std::sync::Arc::make_mut), marker),
        }
        Ok(())
    }
}

impl ContentBlock {
    #[doc(hidden)]
    pub fn set_cache_control(&mut self, control: &CacheControl) -> Result<(), ClaudeError> {
        self.extra_mut()
            .insert("cache_control".to_owned(), serde_json::to_value(control)?);
        Ok(())
    }

    #[doc(hidden)]
    pub fn clear_cache_control(&mut self) -> bool {
        self.extra_mut().remove("cache_control").is_some()
    }

    #[doc(hidden)]
    #[must_use]
    pub fn has_cache_control(&self) -> bool {
        self.cache_slot().0.is_some()
    }

    fn cache_slot(&self) -> (Option<&Value>, bool) {
        match self {
            Self::Text { text, extra } => (extra.get("cache_control"), !text.is_empty()),
            Self::Thinking { extra, .. } | Self::RedactedThinking { extra, .. } => {
                (extra.get("cache_control"), false)
            }
            Self::Image { extra, .. }
            | Self::Document { extra, .. }
            | Self::ToolResult { extra, .. }
            | Self::ToolUse { extra, .. }
            | Self::ServerToolUse { extra, .. }
            | Self::WebSearchToolResult { extra, .. }
            | Self::WebFetchToolResult { extra, .. }
            | Self::ToolSearchToolResult { extra, .. }
            | Self::CodeExecutionToolResult { extra, .. }
            | Self::BashCodeExecutionToolResult { extra, .. }
            | Self::TextEditorCodeExecutionToolResult { extra, .. }
            | Self::McpToolUse { extra, .. }
            | Self::McpToolResult { extra, .. }
            | Self::McpToolListing { extra, .. }
            | Self::Compaction { extra, .. }
            | Self::ToolAddition { extra, .. }
            | Self::ToolRemoval { extra, .. } => (extra.get("cache_control"), true),
        }
    }
    const fn extra_mut(&mut self) -> &mut BTreeMap<String, Value> {
        match self {
            Self::Image { extra, .. }
            | Self::Document { extra, .. }
            | Self::Text { extra, .. }
            | Self::ToolUse { extra, .. }
            | Self::ServerToolUse { extra, .. }
            | Self::WebSearchToolResult { extra, .. }
            | Self::WebFetchToolResult { extra, .. }
            | Self::ToolSearchToolResult { extra, .. }
            | Self::CodeExecutionToolResult { extra, .. }
            | Self::BashCodeExecutionToolResult { extra, .. }
            | Self::TextEditorCodeExecutionToolResult { extra, .. }
            | Self::McpToolUse { extra, .. }
            | Self::McpToolResult { extra, .. }
            | Self::McpToolListing { extra, .. }
            | Self::ToolResult { extra, .. }
            | Self::Thinking { extra, .. }
            | Self::RedactedThinking { extra, .. }
            | Self::Compaction { extra, .. }
            | Self::ToolAddition { extra, .. }
            | Self::ToolRemoval { extra, .. } => extra,
        }
    }
}

fn cacheable_json_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.is_empty()),
        _ => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    ToolUse,
    PauseTurn,
    Refusal,
    ModelContextWindowExceeded,
    Compaction,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "no_tokens")]
    pub reasoning_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
    #[serde(
        default,
        with = "nanocode_agent_types::usage::usd_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost: Option<UsdAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<EstimatedUsdCost>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iterations: Vec<UsageIteration>,
    #[serde(default, skip_serializing_if = "no_tokens")]
    pub hedge_input_tokens: u64,
}

const fn no_tokens(tokens: &u64) -> bool {
    *tokens == 0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheCreation {
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
}

impl Usage {
    fn count_iterations(&mut self) {
        let iterations = std::mem::take(&mut self.iterations);
        if self.input_tokens
            + self.cache_read_input_tokens
            + self.cache_creation_input_tokens
            + self.output_tokens
            > 0
        {
            return;
        }
        for iteration in iterations {
            self.input_tokens += iteration.input_tokens;
            self.cache_read_input_tokens += iteration.cache_read_input_tokens;
            self.cache_creation_input_tokens += iteration.cache_creation_input_tokens;
            self.output_tokens += iteration.output_tokens;
            if let Some(created) = iteration.cache_creation {
                let total = self.cache_creation.get_or_insert_default();
                total.ephemeral_5m_input_tokens += created.ephemeral_5m_input_tokens;
                total.ephemeral_1h_input_tokens += created.ephemeral_1h_input_tokens;
            }
        }
    }

    #[must_use]
    pub const fn tokens(&self, requested_ttl: Option<CacheTtl>) -> ClaudeTokens {
        let (cache_write_5m_input_tokens, cache_write_1h_input_tokens) =
            match (self.cache_creation, requested_ttl) {
                (Some(created), _) => (
                    created.ephemeral_5m_input_tokens,
                    created.ephemeral_1h_input_tokens,
                ),
                (None, Some(CacheTtl::OneHour)) => (0, self.cache_creation_input_tokens),
                (None, _) => (self.cache_creation_input_tokens, 0),
            };
        ClaudeTokens {
            input_tokens: self.input_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cache_write_5m_input_tokens,
            cache_write_1h_input_tokens,
            output_tokens: self.output_tokens,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageResponse {
    pub id: String,
    pub role: Role,
    pub model: String,
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_details: Option<Value>,
    pub usage: Usage,
    #[serde(default)]
    pub container: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct UsageDelta {
    pub input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(default, with = "nanocode_agent_types::usage::usd_number")]
    pub cost: Option<UsdAmount>,
    #[serde(default)]
    pub iterations: Vec<UsageIteration>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageIteration {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    not(target_family = "wasm"),
    derive(Deserialize),
    serde(tag = "type", rename_all = "snake_case")
)]
pub enum ContentDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    CitationsDelta {
        citation: Value,
    },
    #[cfg_attr(not(target_family = "wasm"), serde(other))]
    Other,
}

#[cfg(target_family = "wasm")]
impl<'de> Deserialize<'de> for ContentDelta {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = Fields(serde_json::Map::deserialize(deserializer)?);
        Self::from_fields(fields).map_err(serde::de::Error::custom)
    }
}

#[cfg(target_family = "wasm")]
impl ContentDelta {
    fn from_fields(mut fields: Fields) -> Result<Self, serde_json::Error> {
        Ok(match fields.string("type")?.as_str() {
            "text_delta" => Self::TextDelta {
                text: fields.string("text")?,
            },
            "input_json_delta" => Self::InputJsonDelta {
                partial_json: fields.string("partial_json")?,
            },
            "thinking_delta" => Self::ThinkingDelta {
                thinking: fields.string("thinking")?,
            },
            "signature_delta" => Self::SignatureDelta {
                signature: fields.string("signature")?,
            },
            "citations_delta" => Self::CitationsDelta {
                citation: fields.value("citation")?,
            },
            _ => Self::Other,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ApiError {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    not(target_family = "wasm"),
    derive(Deserialize),
    serde(tag = "type", rename_all = "snake_case")
)]
pub enum StreamEvent {
    MessageStart {
        message: MessageResponse,
    },
    ContentBlockStart {
        index: usize,
        content_block: ContentBlock,
    },
    ContentBlockDelta {
        index: usize,
        delta: ContentDelta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: MessageChange,
        usage: UsageDelta,
    },
    MessageStop,
    Ping,
    Error {
        error: ApiError,
    },
    #[cfg_attr(not(target_family = "wasm"), serde(other))]
    Other,
}

#[cfg(target_family = "wasm")]
impl<'de> Deserialize<'de> for StreamEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = Fields(serde_json::Map::deserialize(deserializer)?);
        Self::from_fields(fields).map_err(serde::de::Error::custom)
    }
}

#[cfg(target_family = "wasm")]
impl StreamEvent {
    fn from_fields(mut fields: Fields) -> Result<Self, serde_json::Error> {
        Ok(match fields.string("type")?.as_str() {
            "message_start" => Self::MessageStart {
                message: fields.take("message")?,
            },
            "content_block_start" => Self::ContentBlockStart {
                index: fields.index("index")?,
                content_block: ContentBlock::from_fields(fields.fields("content_block")?)?,
            },
            "content_block_delta" => Self::ContentBlockDelta {
                index: fields.index("index")?,
                delta: ContentDelta::from_fields(fields.fields("delta")?)?,
            },
            "content_block_stop" => Self::ContentBlockStop {
                index: fields.index("index")?,
            },
            "message_delta" => Self::MessageDelta {
                delta: fields.take("delta")?,
                usage: fields.take("usage")?,
            },
            "message_stop" => Self::MessageStop,
            "ping" => Self::Ping,
            "error" => Self::Error {
                error: fields.take("error")?,
            },
            _ => Self::Other,
        })
    }
}

#[derive(Deserialize)]
struct DeltaFrame<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    index: usize,
    #[serde(borrow)]
    delta: DeltaPart<'a>,
}

#[derive(Deserialize)]
struct DeltaPart<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: Option<String>,
    thinking: Option<String>,
    partial_json: Option<String>,
    signature: Option<String>,
}

impl DeltaPart<'_> {
    fn into_delta(self) -> Option<ContentDelta> {
        match self.kind {
            "text_delta" => self.text.map(|text| ContentDelta::TextDelta { text }),
            "thinking_delta" => self
                .thinking
                .map(|thinking| ContentDelta::ThinkingDelta { thinking }),
            "input_json_delta" => self
                .partial_json
                .map(|partial_json| ContentDelta::InputJsonDelta { partial_json }),
            "signature_delta" => self
                .signature
                .map(|signature| ContentDelta::SignatureDelta { signature }),
            _ => None,
        }
    }
}

fn decode_stream_event(data: &str, event_name: Option<&str>) -> Result<StreamEvent, ClaudeError> {
    if event_name == Some("content_block_delta")
        && let Ok(frame) = serde_json::from_str::<DeltaFrame<'_>>(data)
        && frame.kind == "content_block_delta"
        && let Some(delta) = frame.delta.into_delta()
    {
        return Ok(StreamEvent::ContentBlockDelta {
            index: frame.index,
            delta,
        });
    }
    if let Ok(event) = serde_json::from_str::<StreamEvent>(data) {
        let kind = match &event {
            StreamEvent::MessageStart { .. } => Some("message_start"),
            StreamEvent::ContentBlockStart { .. } => Some("content_block_start"),
            StreamEvent::ContentBlockDelta { .. } => Some("content_block_delta"),
            StreamEvent::ContentBlockStop { .. } => Some("content_block_stop"),
            StreamEvent::MessageDelta { .. } => Some("message_delta"),
            StreamEvent::MessageStop => Some("message_stop"),
            StreamEvent::Ping => Some("ping"),
            StreamEvent::Error { .. } => Some("error"),
            StreamEvent::Other => None,
        };
        if let Some(kind) = kind {
            if event_name.is_some_and(|name| name != kind) {
                return Err(ClaudeError::Protocol(
                    "SSE event name disagrees with data type".into(),
                ));
            }
            return Ok(event);
        }
    }
    let value = serde_json::from_str::<Value>(data)?;
    if event_name.is_some_and(|name| value.get("type").and_then(Value::as_str) != Some(name)) {
        return Err(ClaudeError::Protocol(
            "SSE event name disagrees with data type".into(),
        ));
    }
    serde_json::from_value(value).map_err(ClaudeError::from)
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct MessageChange {
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    #[serde(default)]
    pub stop_details: Option<Value>,
    #[serde(default)]
    pub container: Option<Value>,
}

#[cfg(not(target_family = "wasm"))]
pub type ClaudeAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_family = "wasm")]
pub type ClaudeAuthFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait ClaudeAuthProvider: Send + Sync {
    fn headers(
        &self,
    ) -> ClaudeAuthFuture<'_, Result<nanocode_http::types::header::HeaderMap, ClaudeAuthUnavailable>>;

    fn recover_unauthorized<'a>(
        &'a self,
        _rejected: &'a nanocode_http::types::header::HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async { Ok(false) })
    }

    fn recover_throttled<'a>(
        &'a self,
        _rejected: &'a nanocode_http::types::header::HeaderMap,
        _response: &'a nanocode_http::types::header::HeaderMap,
    ) -> ClaudeAuthFuture<'a, Result<bool, ClaudeAuthUnavailable>> {
        Box::pin(async { Ok(false) })
    }
}

#[derive(Debug)]
pub struct ClaudeAuthUnavailable {
    reason: std::borrow::Cow<'static, str>,
}

impl std::fmt::Display for ClaudeAuthUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { reason } = self;
        write!(formatter, "Claude authentication unavailable: {reason}")
    }
}

impl std::error::Error for ClaudeAuthUnavailable {}

impl ClaudeAuthUnavailable {
    pub fn new(reason: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
}

#[derive(Clone)]
enum ClientAuth {
    ApiKey(Arc<str>),
    Headers(nanocode_http::types::header::HeaderMap),
    Provider(Arc<dyn ClaudeAuthProvider>),
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct FrozenWireProfile {
    #[doc(hidden)]
    pub enabled: bool,
    identity: SubscriptionIdentity,
    session: String,

    #[serde(default, skip_serializing_if = "is_false")]
    cache_tail: bool,
}

impl std::fmt::Debug for FrozenWireProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrozenWireProfile")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

impl FrozenWireProfile {
    #[doc(hidden)]
    #[must_use]
    pub fn for_sim(enabled: bool, session: String) -> Self {
        Self {
            enabled,
            identity: SubscriptionIdentity::default(),
            session,
            cache_tail: true,
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn view(&self) -> WireProfile<'_> {
        WireProfile {
            subscription: self.enabled,
            identity: &self.identity,
            session: &self.session,
            cache_tail: self.cache_tail,
        }
    }
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct WireProfile<'a> {
    subscription: bool,
    identity: &'a SubscriptionIdentity,
    session: &'a str,
    cache_tail: bool,
}

impl WireProfile<'_> {
    #[must_use]
    pub const fn uses_subscription(self) -> bool {
        self.subscription
    }

    #[doc(hidden)]
    pub fn prepare_cached_wire<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
    ) -> Result<PreparedWire, ClaudeError> {
        self.prepare_cached_wire_stamped(head, messages, streaming, cache, None)
    }

    #[doc(hidden)]
    pub fn prepare_cached_wire_stamped<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
        stamp: Option<WireStamp>,
    ) -> Result<PreparedWire, ClaudeError> {
        let layout = cache.map_or_else(
            || MessageLayout::of(messages),
            |cache| cache.layout_stamped(messages, stamp),
        );
        let openai = openai_responses::is_openai_model(&head.model);
        let subscription = self.subscription && !openai;
        if !subscription && !openai {
            head.validate_cache_with(layout)?;
        }
        let wire = self.wire_body(head, messages, streaming, cache, stamp)?;
        Ok(PreparedWire {
            body: wire.body,
            messages: wire.messages,
            system: wire.system,
            tools: wire.tools,
            digests: wire.digests,
            thread: None,
            openai,
            model: head.model.clone(),
            subscription,
            streaming,
            agent: !head.tools.is_empty() || head.thinking.is_some(),
            thinking: head.thinking.is_some(),
            thinking_updates: head
                .thinking
                .as_ref()
                .and_then(|thinking| thinking.get("display"))
                .and_then(Value::as_str)
                == Some("updates"),
            thinking_binding: head
                .thinking
                .as_ref()
                .is_some_and(|thinking| thinking.get("block_binding").is_some()),
            context_management: head.context_management.is_some(),
            compaction: head.compaction.is_some()
                || messages.first().is_some_and(WireMessage::compacted),
            tool_changes: layout.tool_changes(),
            mid_conversation_system: layout.has_system_message(),
            speed: head.speed.is_some(),
            effort_updates: head.effort_updates,
            structured_outputs: head
                .output_config
                .as_ref()
                .is_some_and(|config| config.format.is_some()),
            cache_keepalive: head.max_tokens == 0,
        })
    }

    fn wire_body<M: WireMessage>(
        self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
        stamp: Option<WireStamp>,
    ) -> Result<WireBody, ClaudeError> {
        if self.subscription && !openai_responses::is_openai_model(&head.model) {
            let (body, messages) = subscription_wire::wire(
                head,
                messages,
                streaming,
                self.identity,
                self.session,
                self.cache_tail,
            )?;
            Ok(WireBody {
                body: WireBytes::Whole(Arc::new(body)),
                messages,
                system: None,
                tools: None,
                digests: None,
            })
        } else {
            let metadata = self.identity.api_metadata(self.session)?;
            api_body(head, messages, streaming, None, cache, stamp, &metadata)
        }
    }
}

#[derive(Clone)]
enum HttpConnection {
    Client(HttpClient),
    Transport(Arc<dyn transport::HttpTransport>),
}

#[derive(Clone)]
pub struct ClaudeClient {
    admission: Arc<admission::Admission>,
    http: HttpConnection,
    endpoint: Arc<str>,
    auth: ClientAuth,
    subscription_compatibility: bool,
    subscription_identity: Arc<SubscriptionIdentity>,
    subscription_session: Arc<str>,
    prompt_cache_key: Option<Arc<str>>,

    subscription_cache_tail: bool,
    gzip_rejected: Arc<std::sync::atomic::AtomicBool>,
    http_layer: Option<Arc<dyn transport::Layer>>,
    root: Option<Arc<Root>>,
}

struct Root {
    prefetch: nanocode_sync::Slot<Prefetch>,
    session: String,
    sink: Arc<dyn RootRegion>,
}

type Buffered = Result<
    (
        nanocode_http::types::StatusCode,
        nanocode_http::types::header::HeaderMap,
        Result<Vec<u8>, HttpError>,
    ),
    HttpError,
>;

struct Prefetch {
    #[expect(dead_code, reason = "dropping the handle aborts the prefetch")]
    abort: Abort,
    body: u64,
    claim: nanocode_sync::oneshot::Sender<()>,
    response: nanocode_sync::oneshot::Receiver<Buffered>,
}

pub struct ArmedRoot {
    body: u64,
    checksum: u64,
    client: ClaudeClient,
    headers: nanocode_http::types::header::HeaderMap,
    region: root_region::Region,
    root: Arc<Root>,
}

struct Abort(nanocode_sync::future::AbortHandle);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ClaudeClient {
    pub fn new(http: HttpClient, endpoint: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            admission: Arc::default(),
            http: HttpConnection::Client(http),
            endpoint: Arc::from(endpoint.into()),
            auth: ClientAuth::ApiKey(Arc::from(api_key.into())),
            subscription_compatibility: false,
            subscription_identity: Arc::default(),
            subscription_session: Arc::from(nanocode_platform::uuid_v4().to_string()),
            prompt_cache_key: None,
            subscription_cache_tail: true,
            gzip_rejected: Arc::default(),
            http_layer: None,
            root: None,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn http_client() -> HttpClient {
        nanocode_tls::install_default_rustls_crypto_provider();
        nanocode_http::Client::builder()
            .connect_timeout(MESSAGES_CONNECT_TIMEOUT)
            .read_timeout(MESSAGES_STREAM_IDLE_TIMEOUT)
            .head_timeout(MESSAGES_HEAD_TIMEOUT)
            .default_headers(nanocode_http::accept_encoding(
                nanocode_http::header::HeaderMap::new(),
            ))
            .build()
            .expect("the Claude HTTP client builds")
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn messages_api(
        base_url: &str,
        api_key: impl Into<String>,
        connect_timeout: Duration,
        idle_timeout: Duration,
    ) -> Result<Self, nanocode_http::Error> {
        nanocode_tls::install_default_rustls_crypto_provider();
        let http = nanocode_http::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(idle_timeout)
            .default_headers(nanocode_http::accept_encoding(
                nanocode_http::header::HeaderMap::new(),
            ))
            .build()?;
        let endpoint = format!("{}/messages", base_url.trim_end_matches('/'));
        Ok(Self::new(http, endpoint, api_key))
    }

    pub fn with_auth_headers(
        http: HttpClient,
        endpoint: impl Into<String>,
        headers: nanocode_http::types::header::HeaderMap,
    ) -> Self {
        Self {
            admission: Arc::default(),
            http: HttpConnection::Client(http),
            endpoint: Arc::from(endpoint.into()),
            auth: ClientAuth::Headers(headers),
            subscription_compatibility: false,
            subscription_identity: Arc::default(),
            subscription_session: Arc::from(nanocode_platform::uuid_v4().to_string()),
            prompt_cache_key: None,
            subscription_cache_tail: true,
            gzip_rejected: Arc::default(),
            http_layer: None,
            root: None,
        }
    }

    pub fn with_auth_provider(
        http: HttpClient,
        endpoint: impl Into<String>,
        provider: Arc<dyn ClaudeAuthProvider>,
    ) -> Self {
        Self {
            admission: Arc::default(),
            http: HttpConnection::Client(http),
            endpoint: Arc::from(endpoint.into()),
            auth: ClientAuth::Provider(provider),
            subscription_compatibility: false,
            subscription_identity: Arc::default(),
            subscription_session: Arc::from(nanocode_platform::uuid_v4().to_string()),
            prompt_cache_key: None,
            subscription_cache_tail: true,
            gzip_rejected: Arc::default(),
            http_layer: None,
            root: None,
        }
    }

    #[must_use]
    pub fn with_transport(mut self, transport: impl transport::HttpTransport) -> Self {
        self.http = HttpConnection::Transport(Arc::new(transport));
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_prompt_cache_key(mut self, key: &str) -> Self {
        self.prompt_cache_key = (!key.trim().is_empty()).then(|| Arc::from(key));
        self
    }

    #[must_use]
    pub fn with_http_layer(mut self, layer: impl transport::Layer) -> Self {
        self.http_layer = Some(Arc::new(layer));
        self
    }

    #[must_use]
    pub fn with_root_region(mut self, session: impl Into<String>, sink: impl RootRegion) -> Self {
        self.root = Some(Arc::new(Root {
            prefetch: nanocode_sync::Slot::default(),
            session: session.into(),
            sink: Arc::new(sink),
        }));
        self
    }

    #[must_use]
    pub fn for_session(mut self, session: &str) -> Self {
        if self
            .root
            .as_ref()
            .is_some_and(|root| root.session != session)
        {
            self.root = None;
        }
        self
    }

    pub fn clear_root_region(&self) {
        if let Some(root) = &self.root {
            root.sink.store(None);
        }
    }

    pub async fn prefetch_root_region(&self, region: &[u8]) -> Result<(), ClaudeError> {
        match self.arm_root_region(region).await? {
            Some(armed) => {
                armed.fire();
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub async fn arm_root_region(&self, region: &[u8]) -> Result<Option<ArmedRoot>, ClaudeError> {
        let Some(root) = self.root.clone() else {
            return Ok(None);
        };
        let checksum = root_region::checksum(region)
            .map_err(|error| ClaudeError::Protocol(error.to_string()))?;
        let region = root_region::decode(region)
            .map_err(|error| ClaudeError::Protocol(error.to_string()))?;
        let mut headers = self.auth_headers().await?;
        for name in region.headers.keys() {
            headers.remove(name);
        }
        for (name, value) in &region.headers {
            headers.append(name, value.clone());
        }

        let mut client = self.clone();
        client.root = None;
        Ok(Some(ArmedRoot {
            body: nanocode_digest::xxh64(region.body.as_bytes(), 0),
            checksum,
            client,
            headers,
            region,
            root,
        }))
    }

    async fn adopt_root_region(
        &self,
        body: &transport::layer::RequestBody,
    ) -> Option<Result<HttpResponse, HttpError>> {
        let root = self.root.as_ref()?;
        let prefetch = root.prefetch.take()?;
        let Some(bytes) = body.as_bytes() else {
            root.sink.adopted(false);
            nanocode_trace::warn!("mapped root request skipped for a streamed body");
            return None;
        };
        let fresh = prefetch.body == nanocode_digest::xxh64(bytes, 0);
        root.sink.adopted(fresh);
        if !fresh {
            nanocode_trace::warn!("mapped root request stale");
            return None;
        }
        let _claimed = prefetch.claim.send(());
        match prefetch.response.await {
            Ok(buffered) => Some(buffered.map(|(status, headers, bytes)| {
                HttpResponse::new(status, headers, Box::pin(stream::iter([bytes])))
            })),
            Err(_) => {
                nanocode_trace::warn!("mapped root request dropped before its response");
                None
            }
        }
    }

    async fn auth_headers(&self) -> Result<nanocode_http::types::HeaderMap, ClaudeError> {
        Ok(match &self.auth {
            ClientAuth::ApiKey(key) => {
                let mut headers = nanocode_http::types::header::HeaderMap::new();
                let mut value =
                    nanocode_http::types::header::HeaderValue::from_str(key).map_err(|_| {
                        ClaudeAuthUnavailable::new(
                            "the Claude API key is not a valid HTTP header value",
                        )
                    })?;
                value.set_sensitive(true);
                headers.insert("x-api-key", value);
                headers
            }
            ClientAuth::Headers(headers) => headers.clone(),
            ClientAuth::Provider(provider) => provider.headers().await?,
        })
    }

    pub fn official(http: HttpClient, api_key: impl Into<String>) -> Self {
        Self::new(http, ANTHROPIC_MESSAGES_URL, api_key)
    }

    pub fn subscription(http: HttpClient, provider: Arc<dyn ClaudeAuthProvider>) -> Self {
        Self::with_auth_provider(http, ANTHROPIC_SUBSCRIPTION_MESSAGES_URL, provider)
            .subscription_compatibility()
    }

    #[must_use]
    pub const fn uses_subscription(&self) -> bool {
        self.subscription_compatibility
    }

    #[cfg_attr(target_family = "wasm", allow(clippy::missing_const_for_fn))]
    pub fn subscription_compatibility(mut self) -> Self {
        self.subscription_compatibility = true;
        #[cfg(not(target_family = "wasm"))]
        if let Ok(version) = std::env::var("PI_AI_CLAUDE_CODE_VERSION")
            && !version.is_empty()
        {
            Arc::make_mut(&mut self.subscription_identity).version = Some(version);
        }
        self
    }

    pub fn with_subscription_identity(mut self, identity: SubscriptionIdentity) -> Self {
        self.subscription_identity = Arc::new(identity);
        self
    }
    #[must_use]
    pub fn with_install_id(mut self, install: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.subscription_identity).install_id = Some(install.into());
        self
    }
    pub fn session_digest(&self) -> Option<SessionDigest> {
        self.subscription_identity.session_digest()
    }
    #[doc(hidden)]
    pub fn bind_subscription_session(mut self, session: &str) -> Self {
        self.subscription_session = Arc::from(session);
        self
    }

    #[doc(hidden)]
    pub fn freeze_wire_profile(&self, automatic_cache: bool) -> FrozenWireProfile {
        let mut identity = SubscriptionIdentity::clone(&self.subscription_identity);
        identity.version = Some(identity.version().to_owned());
        identity
            .install_id
            .get_or_insert_with(|| self.subscription_session.to_string());
        if identity.platform.is_none() {
            identity.platform = Some(
                if cfg!(target_os = "macos") {
                    "darwin"
                } else if cfg!(target_os = "windows") {
                    "win32"
                } else {
                    "linux"
                }
                .into(),
            );
        }
        if identity.arch.is_none() {
            identity.arch = Some(
                if cfg!(target_arch = "aarch64") {
                    "arm64"
                } else if cfg!(target_arch = "x86") {
                    "ia32"
                } else {
                    "x64"
                }
                .into(),
            );
        }
        FrozenWireProfile {
            enabled: self.subscription_compatibility,
            identity,
            session: self.subscription_session.to_string(),

            cache_tail: self.subscription_compatibility
                && self.subscription_cache_tail
                && automatic_cache,
        }
    }
    #[doc(hidden)]
    pub fn restore_wire_profile(&self, profile: Option<&FrozenWireProfile>) -> Self {
        let mut client = self.clone();

        client.subscription_compatibility = profile.is_some_and(|p| p.enabled);
        client.subscription_cache_tail = profile.is_some_and(|p| p.cache_tail);
        if let Some(profile) = profile {
            client.subscription_identity = Arc::new(profile.identity.clone());
            client.subscription_session = Arc::from(profile.session.as_str());
        }
        client
    }

    pub fn prepare_request(&self, request: &mut MessagesRequest) {
        if self.subscription_compatibility && !openai_responses::is_openai_model(&request.model) {
            subscription_wire::prepare(request, &self.subscription_identity);
        }
    }

    pub fn request_body(
        &self,
        request: &MessagesRequest,
        streaming: bool,
    ) -> Result<String, ClaudeError> {
        self.wire_profile()
            .wire_body(request, &request.messages, streaming, None, None)
            .map(|wire| wire.body.whole().to_owned())
    }

    #[doc(hidden)]
    pub fn encode_record(&self, record: &str) -> Result<String, ClaudeError> {
        if self.subscription_compatibility {
            subscription_wire::encode_record(record)
        } else {
            Ok(record.to_owned())
        }
    }

    #[doc(hidden)]
    pub fn encode_message(&self, message: &Message) -> Result<String, ClaudeError> {
        if self.subscription_compatibility {
            subscription_wire::encode_message(message)
        } else {
            Ok(serde_json::to_string(message)?)
        }
    }

    #[doc(hidden)]
    pub fn prepare_wire<M: WireMessage>(
        &self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
    ) -> Result<PreparedWire, ClaudeError> {
        self.prepare_cached_wire(head, messages, streaming, None)
    }

    #[doc(hidden)]
    pub fn prepare_cached_wire<M: WireMessage>(
        &self,
        head: &MessagesRequest,
        messages: &[M],
        streaming: bool,
        cache: Option<&WireCache>,
    ) -> Result<PreparedWire, ClaudeError> {
        self.wire_profile()
            .prepare_cached_wire(head, messages, streaming, cache)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn wire_profile(&self) -> WireProfile<'_> {
        WireProfile {
            subscription: self.subscription_compatibility,
            identity: &self.subscription_identity,
            session: &self.subscription_session,
            cache_tail: self.subscription_cache_tail,
        }
    }

    /// Gives wire the body turn sends: the whole conversation to create a thread, planned from
    /// stored records through cache when it plans bodies, or only the new messages to continue
    /// one, which the caller has loaded.
    pub fn attach_thread<M: WireMessage>(
        &self,
        wire: &mut PreparedWire,
        head: &MessagesRequest,
        messages: &[M],
        turn: &ThreadTurn,
        cache: Option<&WireCache>,
    ) -> Result<(), ClaudeError> {
        let Some(param) = turn.param() else {
            wire.thread = None;
            return Ok(());
        };
        if self.subscription_compatibility {
            return Err(ClaudeError::Protocol(
                "message threads need the Messages API wire, not the subscription wire".into(),
            ));
        }
        let metadata = self
            .subscription_identity
            .api_metadata(&self.subscription_session)?;
        let cache = cache.filter(|_| matches!(param, ThreadParam::Create));
        wire.thread = Some(
            api_body(
                head,
                turn.new_messages(messages),
                wire.streaming,
                Some(param),
                cache,
                None,
                &metadata,
            )?
            .body,
        );
        Ok(())
    }

    const fn decode_block(&self, block: &mut ContentBlock) {
        if self.subscription_compatibility
            && let ContentBlock::ToolUse { name, .. } = block
        {
            subscription_wire::strip(name);
        }
    }

    async fn post(&self, wire: &PreparedWire) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let permit = self.admission.admit().await;
        self.post_with_permit(wire, permit, false).await
    }

    async fn post_with_permit(
        &self,
        wire: &PreparedWire,
        permit: admission::Permit,
        hedge: bool,
    ) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let posted = self.post_admitted(wire, hedge).await;
        match &posted {
            Ok(_) => permit.accepted(),
            Err(error @ ClaudeError::Http { retry_after, .. }) if error.is_throttled() => {
                permit.throttled(*retry_after);
            }
            Err(_) => drop(permit),
        }
        posted
    }

    #[doc(hidden)]
    pub async fn admit(&self) -> AdmissionPermit {
        AdmissionPermit(self.admission.admit().await)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn try_admit(&self) -> Option<AdmissionPermit> {
        self.admission.try_admit().map(AdmissionPermit)
    }

    #[doc(hidden)]
    pub async fn stream_admitted(
        &self,
        wire: &PreparedWire,
        permit: AdmissionPermit,
    ) -> Result<ClaudeStream, ClaudeError> {
        let (response, credentials) = self.post_with_permit(wire, permit.0, false).await?;
        self.stream_response_for(wire, response, credentials)
    }

    #[doc(hidden)]
    pub async fn stream_hedge(
        &self,
        wire: &PreparedWire,
        permit: AdmissionPermit,
    ) -> Result<ClaudeStream, ClaudeError> {
        let (response, credentials) = self.post_with_permit(wire, permit.0, true).await?;
        self.stream_response_for(wire, response, credentials)
    }

    pub fn wire_headers(
        &self,
        headers: nanocode_http::types::header::HeaderMap,
        wire: &PreparedWire,
        hedge: bool,
    ) -> Result<nanocode_http::types::header::HeaderMap, ClaudeError> {
        if wire.openai {
            return openai_responses::wire_headers(headers, hedge);
        }
        messages_headers(
            headers,
            wire,
            self.subscription_compatibility
                .then_some(&*self.subscription_identity),
            &self.subscription_session,
            hedge,
        )
    }

    async fn post_admitted(
        &self,
        wire: &PreparedWire,
        hedge: bool,
    ) -> Result<(HttpResponse, Vec<String>), ClaudeError> {
        let mut retried = false;
        let mut throttled = Vec::new();

        let endpoint = if wire.openai {
            std::borrow::Cow::Owned(openai_responses::endpoint_url(
                &self.endpoint,
                &wire.model,
                self.subscription_compatibility,
            )?)
        } else {
            std::borrow::Cow::Borrowed(&*self.endpoint)
        };
        let openai_body = if wire.openai {
            let resolved = if wire.planned() {
                Some(wire.resolved().await?)
            } else {
                None
            };
            let active = resolved.as_ref().unwrap_or(wire);
            let cache_key = self
                .prompt_cache_key
                .as_deref()
                .unwrap_or(&self.subscription_session);
            Some(openai_responses::build_request_body(
                active.sent_body().as_bytes(),
                cache_key,
                true,
            )?)
        } else {
            None
        };
        let mut credentials = Vec::<String>::new();
        loop {
            let mut provider_headers = None;
            let headers = match &self.auth {
                ClientAuth::ApiKey(key) => {
                    let mut headers = nanocode_http::types::header::HeaderMap::new();
                    let mut value = nanocode_http::types::header::HeaderValue::from_str(key)
                        .map_err(|_| {
                            ClaudeAuthUnavailable::new(
                                "the Claude API key is not a valid HTTP header value",
                            )
                        })?;
                    value.set_sensitive(true);
                    headers.insert("x-api-key", value);
                    headers
                }
                ClientAuth::Headers(headers) => headers.clone(),
                ClientAuth::Provider(provider) => {
                    let headers = provider.headers().await?;
                    provider_headers = Some(headers.clone());
                    headers
                }
            };

            let headers = self.wire_headers(headers, wire, hedge)?;
            for (name, value) in &headers {
                if name == nanocode_http::types::header::AUTHORIZATION
                    || name == "x-api-key"
                    || value.is_sensitive()
                {
                    let value = String::from_utf8_lossy(value.as_bytes());
                    if !value.is_empty() && !credentials.iter().any(|item| item == &value) {
                        credentials.push(value.to_string());
                    }
                    if name == nanocode_http::types::header::AUTHORIZATION
                        && let Some((_, token)) = value.split_once(' ')
                        && !token.trim().is_empty()
                        && !credentials.iter().any(|item| item == token.trim())
                    {
                        credentials.push(token.trim().to_owned());
                    }
                }
            }
            let body = if let Some(bytes) = &openai_body {
                transport::layer::RequestBody::from(bytes.clone())
            } else if self.root.is_some() || self.gzip_request_body(wire.sent_len()) {
                wire.contiguous_request_body()
            } else {
                wire.request_body()
            };
            let adopted = if wire.openai || hedge || retried || !wire.streaming {
                None
            } else {
                self.adopt_root_region(&body).await
            };
            if let Some(root) = self.root.as_ref().filter(|_| {
                !wire.openai && wire.agent && wire.streaming && !hedge && adopted.is_none()
            }) && let Some(bytes) = body.as_bytes()
            {
                let mut kept = headers.clone();
                for name in [
                    nanocode_http::types::header::AUTHORIZATION.as_str(),
                    "x-api-key",
                ] {
                    kept.remove(name);
                }
                let sensitive = kept
                    .iter()
                    .filter(|(_, value)| value.is_sensitive())
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                for name in sensitive {
                    kept.remove(name);
                }
                root.sink
                    .store(Some(root_region::encode(&self.endpoint, &kept, bytes)));
            }
            let gzip = !wire.openai
                && body
                    .as_bytes()
                    .is_some_and(|bytes| self.gzip_request_body(bytes.len()));
            let anthropic_version = !wire.openai;
            let layer = self.http_layer.as_deref();
            let response = match adopted {
                Some(response) => response?,
                None => match &self.http {
                    HttpConnection::Client(client) => {
                        transport::post(
                            client,
                            endpoint.as_ref(),
                            headers,
                            body,
                            gzip,
                            anthropic_version,
                            layer,
                        )
                        .await?
                    }
                    HttpConnection::Transport(transport) => {
                        transport::post_with(
                            transport.as_ref(),
                            endpoint.as_ref(),
                            headers,
                            body,
                            anthropic_version,
                            layer,
                        )
                        .await?
                    }
                },
            };

            if response.status() == nanocode_http::types::StatusCode::UNAUTHORIZED
                && !retried
                && let (ClientAuth::Provider(provider), Some(headers)) =
                    (&self.auth, provider_headers.as_ref())
                && provider.recover_unauthorized(headers).await?
            {
                retried = true;
                continue;
            }
            if response.status() == nanocode_http::types::StatusCode::TOO_MANY_REQUESTS
                && let (ClientAuth::Provider(provider), Some(headers)) =
                    (&self.auth, provider_headers.as_ref())
                && let Some(credential) = pool::credential(headers)
                && (!throttled.contains(credential)
                    || sim::mutated(sim::Mutation::RetriesThrottled))
                && provider
                    .recover_throttled(headers, response.headers())
                    .await?
            {
                throttled.push(credential.clone());
                continue;
            }
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let retry_after = retry_after(response.headers());
                let should_retry = retry::should_retry(response.headers());
                let from_anthropic = response
                    .headers()
                    .get("request-id")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|id| id.starts_with("req_"))
                    || response.headers().contains_key("cf-ray");
                let mut body = response.text().await?;
                if gzip && rejects_gzip(status, from_anthropic, &body) {
                    self.gzip_rejected
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    nanocode_trace::warn!(
                        target: "nanocode_claude",
                        status,
                        from_anthropic,
                        "Claude Messages rejected a gzip request body; resending it and later requests uncompressed"
                    );
                    continue;
                }
                nanocode_sync::sort::insertion_by(&mut credentials, |a, b| b.len().cmp(&a.len()));
                for credential in &credentials {
                    body = body.replace(credential, "[redacted]");
                }
                return Err(ClaudeError::Http {
                    status,
                    body,
                    retry_after,
                    should_retry,
                });
            }
            nanocode_sync::sort::insertion_by(&mut credentials, |a, b| b.len().cmp(&a.len()));
            return Ok((response, credentials));
        }
    }

    fn gzip_request_body(&self, bytes: usize) -> bool {
        cfg!(not(target_family = "wasm"))
            && matches!(self.http, HttpConnection::Client(_))
            && bytes >= GZIP_MIN_BODY_BYTES
            && !self
                .gzip_rejected
                .load(std::sync::atomic::Ordering::Relaxed)
            && nanocode_url::Url::parse(&self.endpoint)
                .is_ok_and(|endpoint| endpoint.host_str() == Some(FIRST_PARTY_HOST))
    }

    pub fn can_preconnect(&self) -> bool {
        matches!(
            (&self.http, &self.http_layer),
            (HttpConnection::Client(_), None)
        )
    }

    pub async fn preconnect(&self) -> Result<(), ClaudeError> {
        match (&self.http, &self.http_layer) {
            (HttpConnection::Client(client), None) => transport::preconnect(client, &self.endpoint)
                .await
                .map_err(ClaudeError::Transport),
            _ => Ok(()),
        }
    }

    pub async fn create(&self, request: &MessagesRequest) -> Result<MessageResponse, ClaudeError> {
        let wire = self.prepare_wire(request, &request.messages, false)?;
        self.create_prepared(&wire).await
    }

    #[doc(hidden)]
    pub async fn create_prepared(
        &self,
        wire: &PreparedWire,
    ) -> Result<MessageResponse, ClaudeError> {
        if wire.openai {
            let (response, credentials) = self.post(wire).await?;
            let mut stream =
                openai_responses::stream_response(response, credentials, wire.model.clone())?;
            let first = stream
                .next()
                .await
                .transpose()?
                .ok_or(ClaudeError::IncompleteStream)?;
            let mut message = collect_stream(first, stream).await?;
            message.usage.count_iterations();
            return Ok(message);
        }
        let mut response: MessageResponse = self.post(wire).await?.0.json().await?;
        for block in &mut response.content {
            self.decode_block(block);
        }
        response.usage.count_iterations();
        Ok(response)
    }

    pub async fn stream(&self, request: &MessagesRequest) -> Result<ClaudeStream, ClaudeError> {
        let wire = self.prepare_wire(request, &request.messages, true)?;
        self.stream_prepared(&wire).await
    }

    #[doc(hidden)]
    pub async fn stream_prepared(&self, wire: &PreparedWire) -> Result<ClaudeStream, ClaudeError> {
        let (response, credentials) = self.post(wire).await?;
        self.stream_response_for(wire, response, credentials)
    }

    fn stream_response_for(
        &self,
        wire: &PreparedWire,
        response: HttpResponse,
        credentials: Vec<String>,
    ) -> Result<ClaudeStream, ClaudeError> {
        if wire.openai {
            return openai_responses::stream_response(response, credentials, wire.model.clone());
        }
        self.stream_response(response, credentials)
    }

    fn stream_response(
        &self,
        mut response: HttpResponse,
        credentials: Vec<String>,
    ) -> Result<ClaudeStream, ClaudeError> {
        let events = response.take_events();

        let is_sse = response
            .headers()
            .get(nanocode_http::types::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            return Err(ClaudeError::Protocol(
                "expected text/event-stream response".into(),
            ));
        }
        let response = response.bytes_stream();
        let decode_subscription = self.subscription_compatibility;
        Ok(Box::pin(stream::unfold(
            Some(SseState::new(response, credentials, events)),
            move |state| async move {
                let mut state = state?;
                loop {
                    let frame = match state.pop_frame() {
                        Ok(frame) => frame,
                        Err(error) => {
                            return Some((Err(redact_error(error, &state.credentials)), None));
                        }
                    };
                    if let Some(frame) = frame {
                        let handled = match state.handled_event(&frame) {
                            Ok(handled) => handled,
                            Err(error) => {
                                return Some((Err(redact_error(error, &state.credentials)), None));
                            }
                        };
                        if let Some(handled) = handled {
                            if let Err(error) = handled.await {
                                return Some((Err(ClaudeError::Transport(error.into())), None));
                            }
                            continue;
                        }
                        let parsed = state.decode(&frame);
                        let event = match parsed {
                            Ok(StreamEvent::Error { error }) => Err(ClaudeError::StreamError {
                                kind: error.kind,
                                message: error.message,
                            }),
                            other => other,
                        };
                        match event {
                            Ok(StreamEvent::Other | StreamEvent::Ping) => continue,
                            Ok(StreamEvent::MessageStop) => {
                                let mut response = state.response;
                                nanocode_platform::spawn(async move {
                                    while let Some(Ok(_)) = response.next().await {}
                                });
                                return Some((Ok(StreamEvent::MessageStop), None));
                            }
                            Err(error) => {
                                return Some((Err(redact_error(error, &state.credentials)), None));
                            }
                            Ok(mut event) => {
                                if decode_subscription {
                                    match &mut event {
                                        StreamEvent::ContentBlockStart {
                                            content_block: ContentBlock::ToolUse { name, .. },
                                            ..
                                        } => subscription_wire::strip(name),
                                        StreamEvent::MessageStart { message } => {
                                            for block in &mut message.content {
                                                if let ContentBlock::ToolUse { name, .. } = block {
                                                    subscription_wire::strip(name);
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                return Some((Ok(event), Some(state)));
                            }
                        }
                    }
                    match state.response.next().await {
                        Some(Ok(chunk)) => {
                            state.push(&chunk);
                        }
                        None => {
                            return Some((Err(ClaudeError::IncompleteStream), None));
                        }
                        Some(Err(error)) => {
                            return Some((Err(ClaudeError::Transport(error)), None));
                        }
                    }
                }
            },
        )))
    }
}

impl ArmedRoot {
    #[must_use]
    pub const fn checksum(&self) -> u64 {
        self.checksum
    }

    pub fn fire(self) {
        let Self {
            body,
            checksum: _,
            client,
            headers,
            region,
            root,
        } = self;
        let (sender, response) = nanocode_sync::oneshot::channel();
        let (claim, claimed) = nanocode_sync::oneshot::channel::<()>();
        let (posting, abort) = nanocode_sync::future::abortable(async move {
            let layer = client.http_layer.as_deref();
            let posted = match &client.http {
                HttpConnection::Client(http) => {
                    transport::post(
                        http,
                        &region.endpoint,
                        headers,
                        region.body.into(),
                        false,
                        true,
                        layer,
                    )
                    .await
                }
                HttpConnection::Transport(transport) => {
                    transport::post_with(
                        transport.as_ref(),
                        &region.endpoint,
                        headers,
                        region.body.into(),
                        true,
                        layer,
                    )
                    .await
                }
            };
            let buffered = match posted {
                Ok(response) => {
                    let status = response.status();
                    let headers = response.headers().clone();
                    let mut body = response.bytes_stream();
                    let mut bytes = Ok(Vec::new());
                    while let Some(chunk) = body.next().await {
                        match (chunk, &mut bytes) {
                            (Ok(chunk), Ok(bytes)) => bytes.extend(chunk),
                            (Err(error), _) => {
                                bytes = Err(error);
                                break;
                            }
                            (Ok(_), Err(_)) => break,
                        }
                    }
                    Ok((status, headers, bytes))
                }
                Err(error) => Err(error),
            };
            if claimed.await.is_ok() {
                drop(sender.send(buffered));
            }
        });
        root.prefetch.put(Prefetch {
            abort: Abort(abort),
            body,
            claim,
            response,
        });
        let mut posting = Box::pin(posting);
        if posting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
        {
            nanocode_platform::spawn(async move {
                let _aborted = posting.await;
            });
        }
    }
}

#[doc(hidden)]
pub struct AdmissionPermit(admission::Permit);

#[doc(hidden)]
pub fn messages_headers(
    mut headers: nanocode_http::types::header::HeaderMap,
    wire: &PreparedWire,
    subscription: Option<&SubscriptionIdentity>,
    session: &str,
    hedge: bool,
) -> Result<nanocode_http::types::header::HeaderMap, ClaudeError> {
    let mut betas = Vec::new();
    for value in headers.get_all("anthropic-beta") {
        for beta in value
            .to_str()
            .map_err(|_| {
                ClaudeAuthUnavailable::new(
                    "the Claude authentication anthropic-beta header is not visible ASCII",
                )
            })?
            .split(',')
            .map(str::trim)
            .filter(|beta| !beta.is_empty())
        {
            if !betas.contains(&beta) {
                betas.push(beta);
            }
        }
    }
    if subscription.is_some() {
        let agent = wire.agent;
        let defaults: &[&str] = if agent {
            &[
                "claude-code-20250219",
                "oauth-2025-04-20",
                "interleaved-thinking-2025-05-14",
                "thinking-token-count-2026-05-13",
                "context-management-2025-06-27",
                "prompt-caching-scope-2026-01-05",
                "mid-conversation-system-2026-04-07",
            ]
        } else {
            &[
                "oauth-2025-04-20",
                "interleaved-thinking-2025-05-14",
                "thinking-token-count-2026-05-13",
                "context-management-2025-06-27",
                "prompt-caching-scope-2026-01-05",
                STRUCTURED_OUTPUTS_BETA,
            ]
        };
        let extras = std::mem::take(&mut betas);
        betas.extend_from_slice(defaults);
        if agent && wire.thinking && !betas.contains(&"effort-2025-11-24") {
            betas.push("effort-2025-11-24");
        }
        if agent && !betas.contains(&"fallback-credit-2026-06-01") {
            betas.push("fallback-credit-2026-06-01");
        }
        for beta in extras {
            if !betas.contains(&beta) {
                betas.push(beta);
            }
        }
    }
    if wire.thinking {
        for beta in [
            "interleaved-thinking-2025-05-14",
            "thinking-token-count-2026-05-13",
            "effort-2025-11-24",
        ] {
            if !betas.contains(&beta) {
                betas.push(beta);
            }
        }
    }
    if wire.context_management && !betas.contains(&"context-management-2025-06-27") {
        betas.push("context-management-2025-06-27");
    }

    const THINKING_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
    if wire.thinking_updates && !betas.contains(&THINKING_UPDATES_BETA) {
        betas.push(THINKING_UPDATES_BETA);
    }
    if wire.thinking_binding && !betas.contains(&THINKING_BINDING_BETA) {
        betas.push(THINKING_BINDING_BETA);
    }
    if wire.speed && !betas.contains(&FAST_MODE_BETA) {
        betas.push(FAST_MODE_BETA);
    }
    if wire.effort_updates && !betas.contains(&EFFORT_UPDATES_BETA) {
        betas.push(EFFORT_UPDATES_BETA);
    }
    if wire.compaction && !betas.contains(&COMPACTION_BETA) {
        betas.push(COMPACTION_BETA);
    }
    if wire.tool_changes && !betas.contains(&INLINE_TOOLS_BETA) {
        betas.push(INLINE_TOOLS_BETA);
    }
    const MID_CONVERSATION_SYSTEM_BETA: &str = "mid-conversation-system-2026-04-07";
    if wire.mid_conversation_system && !betas.contains(&MID_CONVERSATION_SYSTEM_BETA) {
        betas.push(MID_CONVERSATION_SYSTEM_BETA);
    }
    if wire.structured_outputs && !betas.contains(&STRUCTURED_OUTPUTS_BETA) {
        betas.push(STRUCTURED_OUTPUTS_BETA);
    }
    const CACHE_KEEPALIVE_BETA: &str = "cache-keepalive-2026-09-03";
    if wire.cache_keepalive && !betas.contains(&CACHE_KEEPALIVE_BETA) {
        betas.push(CACHE_KEEPALIVE_BETA);
    }
    if wire.thread.is_some() && !betas.contains(&MESSAGE_THREADS_BETA) {
        betas.push(MESSAGE_THREADS_BETA);
    }
    if !betas.is_empty() {
        let value = nanocode_http::types::header::HeaderValue::from_str(&betas.join(",")).map_err(
            |_| ClaudeAuthUnavailable::new("the combined anthropic-beta header is invalid"),
        )?;
        headers.insert("anthropic-beta", value);
    }
    if let Some(identity) = subscription {
        for (name, value) in [
            (
                "user-agent",
                format!("claude-cli/{} (external, cli)", identity.version()),
            ),
            ("x-app", "cli".into()),
            ("x-stainless-lang", "js".into()),
            ("x-stainless-runtime", "node".into()),
            ("x-stainless-runtime-version", "v26.12.1".into()),
            (
                "x-stainless-package-version",
                subscription_wire::CLAUDE_CODE_SDK_VERSION.into(),
            ),
            ("x-stainless-retry-count", "0".into()),
            (
                "x-stainless-timeout",
                MESSAGES_HEAD_TIMEOUT.as_secs().to_string(),
            ),
            ("x-stainless-os", identity.os()),
            ("x-stainless-arch", identity.arch()),
            ("x-claude-code-session-id", session.to_owned()),
            ("accept", "application/json".into()),
            ("accept-encoding", "gzip, deflate, br, zstd".into()),
            ("connection", "keep-alive".into()),
            ("anthropic-dangerous-direct-browser-access", "true".into()),
        ] {
            headers.insert(
                name,
                nanocode_http::types::header::HeaderValue::from_str(&value).map_err(|_| {
                    ClaudeError::Protocol("invalid subscription wire header".into())
                })?,
            );
        }
        headers.remove("x-claude-code-request-class");
    } else {
        headers.insert(
            "x-claude-code-session-id",
            nanocode_http::types::header::HeaderValue::from_str(session)
                .map_err(|_| ClaudeError::Protocol("invalid Claude Code session header".into()))?,
        );
    }
    if hedge {
        headers.insert(
            HEDGE_HEADER,
            nanocode_http::types::header::HeaderValue::from_static("1"),
        );
    }
    Ok(headers)
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SplicedWire {
    pub agent: bool,
    pub compaction: bool,
    pub context_management: bool,
    pub effort_updates: bool,
    pub mid_conversation_system: bool,
    pub structured_outputs: bool,
    pub thinking: bool,
    pub thinking_binding: bool,
    pub thinking_updates: bool,
}

#[derive(Clone, Debug)]
pub struct PreparedWire {
    body: WireBytes,
    messages: std::ops::Range<usize>,
    system: Option<Encoding>,
    tools: Option<Encoding>,
    digests: Option<(nanocode_digest::Hash, nanocode_digest::Hash)>,
    thread: Option<WireBytes>,
    openai: bool,
    model: String,
    subscription: bool,
    streaming: bool,
    agent: bool,
    thinking: bool,
    thinking_updates: bool,
    thinking_binding: bool,
    context_management: bool,
    compaction: bool,
    tool_changes: bool,
    mid_conversation_system: bool,
    speed: bool,
    effort_updates: bool,
    structured_outputs: bool,
    cache_keepalive: bool,
}

#[derive(Clone, Debug)]
enum WireBytes {
    Whole(Arc<String>),
    Joined(Arc<Joined>),
    Plan(Arc<wire_plan::Plan>),
}

#[derive(Debug)]
struct Joined {
    head: String,
    sealed: Arc<[wire_cache::SealedChunk]>,
    messages_tail: Arc<String>,
    messages_len: usize,
    tail: String,
    whole: std::sync::OnceLock<String>,
}

impl Joined {
    fn len(&self) -> usize {
        self.head.len() + self.messages_len + self.tail.len()
    }

    fn concat(&self) -> String {
        let mut out = String::with_capacity(self.len());
        out.push_str(&self.head);
        for (index, chunk) in self.sealed.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            match chunk {
                wire_cache::SealedChunk::Plain(_, text) => out.push_str(text),
                wire_cache::SealedChunk::External(ext) => {
                    out.push_str(&ext.read().expect("an external wire chunk is readable"));
                }
            }
        }
        if !self.messages_tail.is_empty() {
            if !self.sealed.is_empty() {
                out.push(',');
            }
            out.push_str(&self.messages_tail);
        }
        out.push_str(&self.tail);
        assert_eq!(
            out.len(),
            self.len(),
            "a joined body concatenates to its length"
        );
        out
    }

    fn push_message_pieces<'a>(&'a self, pieces: &mut Vec<(&'a str, wire_plan::Kind)>) {
        if self
            .sealed
            .iter()
            .any(|chunk| matches!(chunk, wire_cache::SealedChunk::External(_)))
        {
            let messages = self.head.len();
            pieces.push((
                &WireBytes::joined_whole(self)[messages..messages + self.messages_len],
                wire_plan::Kind::Message,
            ));
            return;
        }
        for (index, chunk) in self.sealed.iter().enumerate() {
            if index > 0 {
                pieces.push((",", wire_plan::Kind::Message));
            }
            if let wire_cache::SealedChunk::Plain(_, text) = chunk {
                pieces.push((text, wire_plan::Kind::Message));
            }
        }
        if !self.messages_tail.is_empty() {
            if !self.sealed.is_empty() {
                pieces.push((",", wire_plan::Kind::Message));
            }
            pieces.push((&self.messages_tail, wire_plan::Kind::Message));
        }
    }

    fn slice(&self, range: std::ops::Range<usize>) -> &str {
        let messages = self.head.len();
        let tail = messages + self.messages_len;
        if range.end <= messages {
            return &self.head[range];
        }
        if range.start >= messages && range.end <= tail {
            if self.sealed.is_empty() {
                return &self.messages_tail[range.start - messages..range.end - messages];
            }
            return &WireBytes::joined_whole(self)[range];
        }
        assert!(
            range.start >= tail,
            "a joined body's spans stay inside its parts"
        );
        &self.tail[range.start - tail..range.end - tail]
    }
}

enum JoinedChunk {
    Head(Arc<Joined>),
    Sealed(Arc<str>),
    MessagesTail(Arc<String>),
    Tail(Arc<Joined>),
}

impl AsRef<[u8]> for JoinedChunk {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Head(joined) => joined.head.as_bytes(),
            Self::Sealed(chunk) => chunk.as_bytes(),
            Self::MessagesTail(tail) => tail.as_bytes(),
            Self::Tail(joined) => joined.tail.as_bytes(),
        }
    }
}

struct JoinedWhole(Arc<Joined>);

impl AsRef<[u8]> for JoinedWhole {
    fn as_ref(&self) -> &[u8] {
        WireBytes::joined_whole(&self.0).as_bytes()
    }
}

struct JoinedSource(Arc<Joined>);

const BODY_PIECE: usize = 16 * 1024;

struct ScratchBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for ScratchBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

struct JoinedParts {
    joined: Arc<Joined>,
    step: usize,
    at: usize,
    by_ref: bool,
    scratch: Arc<Vec<u8>>,
    decoder: nanocode_zstd::StreamingDecoder,
}

type PartPoll =
    std::task::Poll<Option<Result<transport::layer::BodyPart, transport::layer::Error>>>;

fn ready_part(bytes: nanocode_bytes::Bytes, cache_id: Option<u64>) -> PartPoll {
    std::task::Poll::Ready(Some(Ok(transport::layer::BodyPart { bytes, cache_id })))
}

impl JoinedParts {
    fn new(joined: Arc<Joined>, by_ref: bool) -> Self {
        Self {
            joined,
            step: 0,
            at: 0,
            by_ref,
            scratch: Arc::new(Vec::new()),
            decoder: nanocode_zstd::StreamingDecoder::default(),
        }
    }

    fn read_external(&mut self, ext: &wire_cache::ExternalChunk) -> nanocode_bytes::Bytes {
        if Arc::get_mut(&mut self.scratch).is_none() {
            self.scratch = Arc::new(Vec::new());
        }
        let buf = Arc::make_mut(&mut self.scratch);
        if let Some(blob) = ext.spilled_blob() {
            let end = blob.len().min(self.at + BODY_PIECE);
            wire_cache::sized(buf, end - self.at);
            assert!(
                blob.read_at(self.at, buf),
                "a spilled wire chunk is readable"
            );
            if end < blob.len() {
                self.at = end;
                self.step -= 1;
            } else {
                self.at = 0;
            }
        } else {
            assert!(
                ext.read_bytes_into_with(buf, &mut self.decoder),
                "an external wire chunk is readable"
            );
        }
        nanocode_bytes::Bytes::from_owner(ScratchBytes(Arc::clone(&self.scratch)))
    }
}

impl nanocode_sync::Stream for JoinedParts {
    type Item = Result<transport::layer::BodyPart, transport::layer::Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> PartPoll {
        let this = self.get_mut();
        let joined = Arc::clone(&this.joined);
        let sealed_steps = joined.sealed.len() * 2;
        loop {
            let step = this.step;
            this.step += 1;
            if step == 0 {
                if !joined.head.is_empty() {
                    return ready_part(
                        nanocode_bytes::Bytes::from_owner(JoinedChunk::Head(Arc::clone(&joined))),
                        None,
                    );
                }
                continue;
            }
            let rel = step - 1;
            if rel < sealed_steps {
                let index = rel / 2;
                if rel.is_multiple_of(2) {
                    if index > 0 {
                        return ready_part(nanocode_bytes::Bytes::from_static(b","), None);
                    }
                    continue;
                }
                return match &joined.sealed[index] {
                    wire_cache::SealedChunk::Plain(id, text) => ready_part(
                        nanocode_bytes::Bytes::from_owner(JoinedChunk::Sealed(Arc::clone(text))),
                        Some(*id),
                    ),
                    wire_cache::SealedChunk::External(ext)
                        if this.by_ref && ext.is_wire_store() =>
                    {
                        ready_part(nanocode_bytes::Bytes::new(), Some(ext.id()))
                    }
                    wire_cache::SealedChunk::External(ext) => {
                        ready_part(this.read_external(ext), None)
                    }
                };
            }
            match rel - sealed_steps {
                0 => {
                    if !joined.messages_tail.is_empty() && !joined.sealed.is_empty() {
                        return ready_part(nanocode_bytes::Bytes::from_static(b","), None);
                    }
                }
                1 => {
                    if !joined.messages_tail.is_empty() {
                        return ready_part(
                            nanocode_bytes::Bytes::from_owner(JoinedChunk::MessagesTail(
                                Arc::clone(&joined.messages_tail),
                            )),
                            None,
                        );
                    }
                }
                2 => {
                    if !joined.tail.is_empty() {
                        return ready_part(
                            nanocode_bytes::Bytes::from_owner(JoinedChunk::Tail(Arc::clone(
                                &joined,
                            ))),
                            None,
                        );
                    }
                }
                _ => return std::task::Poll::Ready(None),
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn spawn_joined_pipeline(
    joined: Arc<Joined>,
) -> Option<nanocode_sync::mpsc::Receiver<nanocode_bytes::Bytes>> {
    let section_count = joined
        .sealed
        .iter()
        .filter(|chunk| {
            matches!(chunk, wire_cache::SealedChunk::External(ext) if ext.section_frame().is_some() && ext.spilled_blob().is_none())
        })
        .count();
    if section_count < 4 {
        return None;
    }
    enum PrefetchItem {
        SectionBatch {
            start_idx: usize,
            exts: Vec<Arc<wire_cache::ExternalChunk>>,
            frames: Vec<nanocode_sync::FrameSlice>,
        },
        Single(usize),
    }
    struct WorkerTask {
        frames: Arc<Vec<nanocode_sync::FrameSlice>>,
        exts: Arc<Vec<Arc<wire_cache::ExternalChunk>>>,
        lo: usize,
        hi: usize,
        reply: nanocode_sync::oneshot::Sender<Vec<Vec<u8>>>,
    }
    let (tx, rx) = nanocode_sync::mpsc::channel::<nanocode_bytes::Bytes>(16);
    std::thread::Builder::new()
        .name("nanocode-wire-stream".to_owned())
        .spawn(move || {
            let send = |bytes: nanocode_bytes::Bytes| tx.blocking_send(bytes).is_ok();
            if !joined.head.is_empty()
                && !send(nanocode_bytes::Bytes::from_owner(JoinedChunk::Head(
                    Arc::clone(&joined),
                )))
            {
                return;
            }
            let workers = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(12)
                .max(1);
            let batch_limit = 64_usize;
            let (batch_tx, mut batch_rx) = nanocode_sync::mpsc::channel::<PrefetchItem>(1);
            let reader_joined = Arc::clone(&joined);
            let reader_handle = std::thread::Builder::new()
                .name("nanocode-wire-read".to_owned())
                .spawn(move || {
                    let sealed = &reader_joined.sealed;
                    let mut i = 0_usize;
                    let mut carry: Option<(usize, Arc<Vec<u8>>)> = None;
                    let mut last_section: Option<nanocode_sync::SectionBytes> = None;
                    while i < sealed.len() {
                        if let wire_cache::SealedChunk::External(ext0) = &sealed[i]
                            && ext0.spilled_blob().is_none()
                            && let Some((section, _)) = ext0.section_frame()
                        {
                            let same_prev =
                                last_section
                                    .as_ref()
                                    .is_some_and(|prev| match (prev, &section) {
                                        (
                                            nanocode_sync::SectionBytes::Paged(a),
                                            nanocode_sync::SectionBytes::Paged(b),
                                        ) => Arc::ptr_eq(a, b),
                                        (
                                            nanocode_sync::SectionBytes::Whole(a),
                                            nanocode_sync::SectionBytes::Whole(b),
                                        ) => Arc::ptr_eq(a, b),
                                        _ => false,
                                    });
                            if !same_prev {
                                carry = None;
                                last_section = Some(section.clone());
                            }
                            let start_idx = i;
                            let mut ranges = Vec::with_capacity(batch_limit);
                            let mut exts = Vec::with_capacity(batch_limit);
                            while i < sealed.len() && ranges.len() < batch_limit {
                                let wire_cache::SealedChunk::External(ext) = &sealed[i] else {
                                    break;
                                };
                                if ext.spilled_blob().is_some() {
                                    break;
                                }
                                let Some((sec, range)) = ext.section_frame() else {
                                    break;
                                };
                                let same = match (&section, &sec) {
                                    (
                                        nanocode_sync::SectionBytes::Paged(a),
                                        nanocode_sync::SectionBytes::Paged(b),
                                    ) => Arc::ptr_eq(a, b),
                                    (
                                        nanocode_sync::SectionBytes::Whole(a),
                                        nanocode_sync::SectionBytes::Whole(b),
                                    ) => Arc::ptr_eq(a, b),
                                    _ => false,
                                };
                                if !same {
                                    break;
                                }
                                ranges.push(range);
                                exts.push(Arc::clone(ext));
                                i += 1;
                            }
                            let frames = section
                                .read_ranges_cached(&ranges, &mut carry)
                                .expect("section wire frames are readable");
                            if batch_tx
                                .blocking_send(PrefetchItem::SectionBatch {
                                    start_idx,
                                    exts,
                                    frames,
                                })
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                        if batch_tx.blocking_send(PrefetchItem::Single(i)).is_err() {
                            return;
                        }
                        i += 1;
                    }
                })
                .ok();
            let mut pool_txs: Vec<nanocode_sync::mpsc::Sender<WorkerTask>> = Vec::new();
            let mut pool_handles = Vec::new();
            if workers > 1 {
                pool_txs.reserve(workers);
                pool_handles.reserve(workers);
                for _ in 0..workers {
                    let (wtx, mut wrx) = nanocode_sync::mpsc::channel::<WorkerTask>(2);
                    if let Ok(h) = std::thread::Builder::new()
                        .name("nanocode-wire-dec".to_owned())
                        .spawn(move || {
                            let mut dec = nanocode_zstd::StreamingDecoder::default();
                            while let Some(task) = wrx.blocking_recv() {
                                let mut local = Vec::with_capacity(task.hi - task.lo);
                                for idx in task.lo..task.hi {
                                    let ext = &task.exts[idx];
                                    let mut plain = Vec::with_capacity(ext.len());
                                    assert!(
                                        wire_cache::inflate_with(
                                            task.frames[idx].as_slice(),
                                            ext.len(),
                                            &mut plain,
                                            &mut dec,
                                        ),
                                        "an external wire chunk is readable"
                                    );
                                    ext.record_section_hit(&plain);
                                    local.push(plain);
                                }
                                let _ = task.reply.send(local);
                            }
                        })
                    {
                        pool_txs.push(wtx);
                        pool_handles.push(h);
                    }
                }
            }
            let sealed = &joined.sealed;
            let mut fallback_decoder = nanocode_zstd::StreamingDecoder::default();
            let mut alive = true;
            while alive && let Some(item) = batch_rx.blocking_recv() {
                match item {
                    PrefetchItem::SectionBatch {
                        start_idx,
                        exts,
                        frames,
                    } => {
                        let count = frames.len();
                        if !pool_txs.is_empty() && count >= 4 {
                            let frames_arc = Arc::new(frames);
                            let exts_arc = Arc::new(exts);
                            let w = pool_txs.len().min(count);
                            let per = count.div_ceil(w);
                            let mut replies = Vec::with_capacity(w);
                            for (wid, wtx) in pool_txs.iter().take(w).enumerate() {
                                let lo = wid * per;
                                if lo >= count {
                                    break;
                                }
                                let hi = (lo + per).min(count);
                                let (rtx, rrx) = nanocode_sync::oneshot::channel();
                                let _ = wtx.blocking_send(WorkerTask {
                                    frames: Arc::clone(&frames_arc),
                                    exts: Arc::clone(&exts_arc),
                                    lo,
                                    hi,
                                    reply: rtx,
                                });
                                replies.push(rrx);
                            }
                            let mut offset = 0_usize;
                            for rrx in replies {
                                if let Ok(chunk_vec) = rrx.blocking_recv() {
                                    for plain in chunk_vec {
                                        if start_idx + offset > 0
                                            && !send(nanocode_bytes::Bytes::from_static(b","))
                                        {
                                            alive = false;
                                            break;
                                        }
                                        if !send(nanocode_bytes::Bytes::from(plain)) {
                                            alive = false;
                                            break;
                                        }
                                        offset += 1;
                                    }
                                }
                                if !alive {
                                    break;
                                }
                            }
                        } else {
                            for (offset, (frame, ext)) in frames.iter().zip(exts.iter()).enumerate()
                            {
                                let mut plain = Vec::with_capacity(ext.len());
                                assert!(
                                    wire_cache::inflate_with(
                                        frame.as_slice(),
                                        ext.len(),
                                        &mut plain,
                                        &mut fallback_decoder,
                                    ),
                                    "an external wire chunk is readable"
                                );
                                ext.record_section_hit(&plain);
                                if start_idx + offset > 0
                                    && !send(nanocode_bytes::Bytes::from_static(b","))
                                {
                                    alive = false;
                                    break;
                                }
                                if !send(nanocode_bytes::Bytes::from(plain)) {
                                    alive = false;
                                    break;
                                }
                            }
                        }
                    }
                    PrefetchItem::Single(i) => {
                        if i > 0 && !send(nanocode_bytes::Bytes::from_static(b",")) {
                            alive = false;
                            break;
                        }
                        let bytes = match &sealed[i] {
                            wire_cache::SealedChunk::Plain(_, text) => {
                                nanocode_bytes::Bytes::from_owner(JoinedChunk::Sealed(Arc::clone(
                                    text,
                                )))
                            }
                            wire_cache::SealedChunk::External(ext) => {
                                let mut plain = Vec::with_capacity(ext.len());
                                assert!(
                                    ext.read_bytes_into_with(&mut plain, &mut fallback_decoder),
                                    "an external wire chunk is readable"
                                );
                                nanocode_bytes::Bytes::from(plain)
                            }
                        };
                        if !send(bytes) {
                            alive = false;
                            break;
                        }
                    }
                }
            }
            drop(pool_txs);
            drop(batch_rx);
            if let Some(h) = reader_handle {
                let _ = h.join();
            }
            for h in pool_handles {
                let _ = h.join();
            }
            if !alive {
                return;
            }
            if !joined.messages_tail.is_empty() {
                if !sealed.is_empty() && !send(nanocode_bytes::Bytes::from_static(b",")) {
                    return;
                }
                if !send(nanocode_bytes::Bytes::from_owner(
                    JoinedChunk::MessagesTail(Arc::clone(&joined.messages_tail)),
                )) {
                    return;
                }
            }
            if !joined.tail.is_empty() {
                let _ = send(nanocode_bytes::Bytes::from_owner(JoinedChunk::Tail(
                    Arc::clone(&joined),
                )));
            }
        })
        .ok()?;
    Some(rx)
}

impl transport::layer::BodySource for JoinedSource {
    fn length(&self) -> u64 {
        self.0.len() as u64
    }

    fn open(&self) -> transport::layer::BodyChunks {
        #[cfg(not(target_family = "wasm"))]
        if let Some(rx) = spawn_joined_pipeline(Arc::clone(&self.0)) {
            struct PipedStream(nanocode_sync::mpsc::Receiver<nanocode_bytes::Bytes>);
            impl nanocode_sync::Stream for PipedStream {
                type Item = Result<nanocode_bytes::Bytes, transport::layer::Error>;
                fn poll_next(
                    self: std::pin::Pin<&mut Self>,
                    context: &mut std::task::Context<'_>,
                ) -> std::task::Poll<Option<Self::Item>> {
                    match self.get_mut().0.poll_recv(context) {
                        std::task::Poll::Ready(Some(bytes)) => {
                            std::task::Poll::Ready(Some(Ok(bytes)))
                        }
                        std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                }
            }
            return Box::pin(PipedStream(rx));
        }
        Box::pin(
            JoinedParts::new(Arc::clone(&self.0), false).map(|part| part.map(|part| part.bytes)),
        )
    }

    fn open_parts(&self) -> transport::layer::BodyParts {
        Box::pin(JoinedParts::new(Arc::clone(&self.0), true))
    }
}

impl WireBytes {
    fn len(&self) -> usize {
        match self {
            Self::Whole(body) => body.len(),
            Self::Joined(joined) => joined.len(),
            Self::Plan(plan) => plan.length(),
        }
    }

    fn joined_whole(joined: &Joined) -> &str {
        joined.whole.get_or_init(|| joined.concat())
    }

    fn whole(&self) -> &str {
        match self {
            Self::Whole(body) => body,
            Self::Joined(joined) => Self::joined_whole(joined),
            Self::Plan(plan) => plan.whole(),
        }
    }

    fn slice(&self, range: std::ops::Range<usize>) -> &str {
        match self {
            Self::Whole(body) => &body[range],
            Self::Joined(joined) => joined.slice(range),
            Self::Plan(plan) => &plan.whole()[range],
        }
    }
}

struct SharedBody(Arc<String>);

impl AsRef<[u8]> for SharedBody {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl PreparedWire {
    #[doc(hidden)]
    #[must_use]
    pub fn planned(&self) -> bool {
        matches!(&self.body, WireBytes::Plan(plan) if !plan.resolved())
    }

    #[doc(hidden)]
    pub async fn resolved(&self) -> Result<Self, ClaudeError> {
        let WireBytes::Plan(plan) = &self.body else {
            return Ok(self.clone());
        };
        let body = plan.collected().await?;
        assert_eq!(
            body.len(),
            plan.length(),
            "a resolved plan keeps its length"
        );
        Ok(Self {
            body: WireBytes::Whole(Arc::new(body)),
            ..self.clone()
        })
    }

    #[doc(hidden)]
    #[must_use]
    pub fn spliced(body: String, flags: SplicedWire) -> Self {
        let model = (!body.is_empty())
            .then(|| {
                serde_json::from_str::<Value>(&body).ok().and_then(|value| {
                    value
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
            })
            .flatten()
            .unwrap_or_default();
        let openai = openai_responses::is_openai_model(&model);
        Self {
            body: WireBytes::Whole(Arc::new(body)),
            messages: 0..0,
            system: None,
            tools: None,
            digests: None,
            thread: None,
            openai,
            model,
            subscription: false,
            streaming: true,
            agent: flags.agent,
            thinking: flags.thinking,
            thinking_updates: flags.thinking_updates,
            thinking_binding: flags.thinking_binding,
            context_management: flags.context_management,
            compaction: flags.compaction,
            tool_changes: false,
            mid_conversation_system: flags.mid_conversation_system,
            speed: false,
            effort_updates: flags.effort_updates,
            structured_outputs: flags.structured_outputs,
            cache_keepalive: false,
        }
    }

    pub fn body(&self) -> &str {
        self.body.whole()
    }

    pub const fn wire_digests(&self) -> Option<(nanocode_digest::Hash, nanocode_digest::Hash)> {
        self.digests
    }

    pub fn sent_body(&self) -> &str {
        self.thread.as_ref().unwrap_or(&self.body).whole()
    }

    fn sent_len(&self) -> usize {
        self.thread.as_ref().unwrap_or(&self.body).len()
    }

    #[must_use]
    pub fn request_body(&self) -> transport::layer::RequestBody {
        let body = match self.thread.as_ref().unwrap_or(&self.body) {
            WireBytes::Whole(body) => Arc::clone(body),
            WireBytes::Joined(joined) => {
                return transport::layer::RequestBody::shared(Arc::new(JoinedSource(Arc::clone(
                    joined,
                ))));
            }
            WireBytes::Plan(plan) => {
                return transport::layer::RequestBody::shared(Arc::new(wire_plan::Source::from(
                    Arc::clone(plan),
                )));
            }
        };
        nanocode_bytes::Bytes::from_owner(SharedBody(body)).into()
    }

    fn contiguous_request_body(&self) -> transport::layer::RequestBody {
        match self.thread.as_ref().unwrap_or(&self.body) {
            WireBytes::Joined(joined) => {
                if joined.whole.get().is_some() {
                    nanocode_bytes::Bytes::from_owner(JoinedWhole(Arc::clone(joined))).into()
                } else {
                    nanocode_bytes::Bytes::from(joined.concat()).into()
                }
            }
            _ => self.request_body(),
        }
    }

    fn pieces(&self) -> Box<dyn Iterator<Item = (&str, wire_plan::Kind)> + '_> {
        let body = match &self.body {
            WireBytes::Plan(plan) => return Box::new(plan.pieces()),
            body => body,
        };
        let mut cuts = vec![(self.messages.clone(), wire_plan::Kind::Message)];
        cuts.extend(
            self.system
                .iter()
                .map(|span| (span.range.clone(), wire_plan::Kind::System)),
        );
        cuts.extend(
            self.tools
                .iter()
                .map(|span| (span.range.clone(), wire_plan::Kind::Tools)),
        );
        nanocode_sync::sort::insertion_by(&mut cuts, |a, b| a.0.start.cmp(&b.0.start));
        let mut pieces = Vec::with_capacity(cuts.len() * 2 + 1);
        let mut from = 0;
        for (range, kind) in cuts {
            assert!(from <= range.start, "a body's spans do not overlap");
            pieces.push((body.slice(from..range.start), wire_plan::Kind::Literal));
            from = range.end;
            if kind == wire_plan::Kind::Message
                && let WireBytes::Joined(joined) = body
                && range == (joined.head.len()..joined.head.len() + joined.messages_len)
            {
                joined.push_message_pieces(&mut pieces);
            } else {
                pieces.push((body.slice(range), kind));
            }
        }
        pieces.push((body.slice(from..body.len()), wire_plan::Kind::Literal));
        assert_eq!(
            pieces.iter().map(|(piece, _)| piece.len()).sum::<usize>(),
            body.len(),
            "a body's pieces cover it"
        );
        Box::new(pieces.into_iter())
    }

    pub fn durable_input(&self) -> Result<Box<serde_json::value::RawValue>, ClaudeError> {
        #[derive(Serialize)]
        struct Digest<'a> {
            wire: &'a str,
            digest: String,
            bytes: usize,
            conversation: String,
            prefix: String,
        }
        let (conversation, sent) = self.digests.unwrap_or_else(|| self.stream_digests());
        let prefix = self.prefix_digest();
        let mut whole = nanocode_digest::Blake3::new();
        whole
            .update(prefix.as_bytes())
            .update(conversation.as_bytes())
            .update(sent.as_bytes());
        Ok(serde_json::value::to_raw_value(&Digest {
            wire: self.wire_name(),
            digest: whole.finalize().to_hex().to_string(),
            bytes: self.body.len(),
            conversation: conversation.to_hex().to_string(),
            prefix: prefix.to_hex().to_string(),
        })?)
    }

    fn prefix_digest(&self) -> nanocode_digest::Hash {
        let mut literal = nanocode_digest::Blake3::new();
        let mut parts = nanocode_digest::Blake3::new();
        let mut at = 0_u64;
        let items: Box<dyn Iterator<Item = (&str, wire_plan::Kind)> + '_> = match &self.body {
            WireBytes::Plan(plan) => Box::new(plan.literal_pieces()),
            _ => self.pieces(),
        };
        for (piece, kind) in items {
            let span = match kind {
                wire_plan::Kind::Literal => {
                    literal.update(piece.as_bytes());
                    at += piece.len() as u64;
                    continue;
                }
                wire_plan::Kind::Message => continue,
                wire_plan::Kind::System => self.system.as_ref(),
                wire_plan::Kind::Tools => self.tools.as_ref(),
            };
            let digest = span
                .and_then(|span| span.digest)
                .unwrap_or_else(|| nanocode_digest::blake3(piece.as_bytes()));
            parts.update(&at.to_le_bytes()).update(digest.as_bytes());
        }
        let mut prefix = nanocode_digest::Blake3::new();
        prefix
            .update(literal.finalize().as_bytes())
            .update(parts.finalize().as_bytes());
        prefix.finalize()
    }

    #[must_use]
    pub fn same_conversation(&self, recorded: &str) -> bool {
        #[derive(Deserialize)]
        struct Digest {
            wire: String,
            conversation: Option<String>,
        }
        serde_json::from_str::<Digest>(recorded).is_ok_and(|digest| {
            digest.wire == self.wire_name()
                && digest.conversation.is_some_and(|recorded| {
                    self.digests
                        .is_some_and(|(conversation, _)| recorded == conversation.to_hex().as_str())
                        || recorded == self.stream_digests().0.to_hex().as_str()
                })
        })
    }

    fn stream_digests(&self) -> (nanocode_digest::Hash, nanocode_digest::Hash) {
        let mut hasher = nanocode_digest::Blake3::new();
        let mut markers = nanocode_digest::Blake3::new();
        let mut kept_bytes = 0_u64;
        assert!(
            !self.planned(),
            "a planned body resolves before hashing its messages"
        );
        let pieces = self.pieces();
        for (mut rest, _) in pieces.filter(|(_, kind)| *kind == wire_plan::Kind::Message) {
            while let Some((kept, after)) = cache_marker(rest) {
                hasher.update(kept.as_bytes());
                kept_bytes += kept.len() as u64;
                let marker = &rest[kept.len()..rest.len() - after.len()];
                markers
                    .update(&kept_bytes.to_le_bytes())
                    .update(&(marker.len() as u64).to_le_bytes())
                    .update(marker.as_bytes());
                rest = after;
            }
            hasher.update(rest.as_bytes());
            kept_bytes += rest.len() as u64;
        }
        (hasher.finalize(), markers.finalize())
    }

    const fn wire_name(&self) -> &'static str {
        if self.openai {
            "openai_responses_v1"
        } else if self.subscription {
            "subscription_wire_v1"
        } else {
            "messages_v1"
        }
    }
}

struct WireBody {
    body: WireBytes,
    messages: std::ops::Range<usize>,
    system: Option<Encoding>,
    tools: Option<Encoding>,
    digests: Option<(nanocode_digest::Hash, nanocode_digest::Hash)>,
}

#[derive(Clone, Debug)]
struct Encoding {
    range: std::ops::Range<usize>,
    digest: Option<nanocode_digest::Hash>,
}

fn api_body<M: WireMessage>(
    head: &MessagesRequest,
    messages: &[M],
    streaming: bool,
    thread: Option<&ThreadParam>,
    cache: Option<&WireCache>,
    stamp: Option<WireStamp>,
    metadata: &Value,
) -> Result<WireBody, ClaudeError> {
    let continuing = matches!(thread, Some(ThreadParam::Continue { .. }));
    let MessagesRequest {
        model,
        max_tokens,
        cache_control,
        output_config,
        speed,
        tool_choice,
        thinking,
        context_management,
        compaction,
        diagnostics,
        system,
        messages: _,
        container,
        tools,
        effort_updates: _,
    } = head;
    #[derive(Serialize)]
    struct Head<'a> {
        model: &'a str,
        max_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<&'a CacheControl>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_config: Option<&'a OutputConfig>,
        #[serde(skip_serializing_if = "Option::is_none")]
        speed: Option<Speed>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_choice: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thinking: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context_management: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compaction: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        diagnostics: Option<&'a Value>,
    }
    #[derive(Serialize)]
    struct Tail<'a> {
        metadata: &'a Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: Option<&'a ThreadParam>,
        stream: bool,
    }
    let system = system.as_ref().filter(|_| !continuing);
    let tools: &[ClaudeToolSpec] = if continuing { &[] } else { tools };
    let cached_system = match (cache, system) {
        (Some(cache), Some(system)) => Some(cache.system(system)?),
        _ => None,
    };
    let cached_tools = match cache {
        Some(cache) if !tools.is_empty() => Some(cache.tools(tools)?),
        _ => None,
    };
    let owned_system = match (&cached_system, system) {
        (None, Some(system)) => Some(serde_json::value::to_raw_value(&**system)?),
        _ => None,
    };
    let owned_tools = match &cached_tools {
        None if !tools.is_empty() => Some(serde_json::value::to_raw_value(tools)?),
        _ => None,
    };
    let system_raw = cached_system
        .as_ref()
        .map(|encoded| &*encoded.raw)
        .or(owned_system.as_deref());
    let tools_raw = cached_tools
        .as_ref()
        .map(|encoded| &*encoded.raw)
        .or(owned_tools.as_deref());
    let encode = |message: &Message| serde_json::to_string(message).map_err(ClaudeError::from);
    let fields = serde_json::to_string(&Head {
        model,
        max_tokens: *max_tokens,
        cache_control: cache_control.as_ref(),
        output_config: output_config.as_ref(),
        speed: *speed,
        tool_choice: tool_choice.as_ref(),
        thinking: thinking.as_ref(),
        context_management: context_management.as_ref(),
        compaction: compaction.as_ref(),
        diagnostics: diagnostics.as_ref(),
    })?;
    let rest = serde_json::to_string(&Tail {
        metadata,
        thread,
        stream: streaming,
    })?;
    let container = container
        .as_deref()
        .map(serde_json::to_string)
        .transpose()?;
    const SYSTEM: &str = ",\"system\":";
    const CONTAINER: &str = "\"container\":";
    const TOOLS: &str = "\"tools\":";
    const OPEN: &str = ",\"messages\":[";
    let fields = &fields[..fields.len() - 1];
    let opening = [
        fields,
        system_raw.map_or("", |_| SYSTEM),
        system_raw.map_or("", serde_json::value::RawValue::get),
    ];
    let start = opening.iter().map(|part| part.len()).sum::<usize>() + OPEN.len();
    let tail = [
        container.as_ref().map_or("", |_| CONTAINER),
        container.as_deref().unwrap_or(""),
        container.as_ref().map_or("", |_| ","),
        tools_raw.map_or("", |_| TOOLS),
        tools_raw.map_or("", serde_json::value::RawValue::get),
        tools_raw.map_or("", |_| ","),
        &rest[1..],
    ];
    // A thread's continuation carries only the new messages, which no cache's layout describes.
    let cache =
        cache.filter(|_| streaming && !matches!(thread, Some(ThreadParam::Continue { .. })));
    if let Some(cache) = cache.filter(|cache| cache.plans()) {
        let head = [fields, system_raw.map_or("", |_| SYSTEM)].concat();
        let middle_len = 2 + tail[..4].iter().map(|part| part.len()).sum::<usize>();
        let mut middle = String::with_capacity(middle_len);
        middle.push_str("],");
        tail[..4].iter().for_each(|part| middle.push_str(part));
        let rest = tail[5..].concat();
        let parts = wire_plan::Parts {
            head,
            system: match (cached_system, owned_system) {
                (Some(encoded), _) => Some(wire_plan::Raw::System(encoded)),
                (None, Some(raw)) => Some(wire_plan::Raw::Owned(raw)),
                (None, None) => None,
            },
            messages: Vec::new(),
            middle,
            tools: match (cached_tools, owned_tools) {
                (Some(encoded), _) => Some(wire_plan::Raw::Tools(encoded)),
                (None, Some(raw)) => Some(wire_plan::Raw::Owned(raw)),
                (None, None) => None,
            },
            tail: rest,
            source: None,
        };
        return planned_body(parts, messages, cache, stamp, &encode);
    }
    let tail_len = tail.iter().map(|part| part.len()).sum::<usize>() + "],".len();
    let Some(cache) = cache else {
        let mut whole = String::with_capacity(start + tail_len + messages.len().saturating_mul(256));
        opening.iter().for_each(|part| whole.push_str(part));
        whole.push_str(OPEN);
        let mut read_hash = nanocode_digest::Blake3::new();
        let mut sent_hash = nanocode_digest::Blake3::new();
        for (index, message) in messages.iter().enumerate() {
            if index > 0 {
                whole.push(',');
            }
            let json = message.encoded(false, &encode)?;
            whole.push_str(&json);
            let digests = message.digests(&encode)?;
            read_hash.update(digests.read.as_bytes());
            sent_hash.update(digests.sent.as_bytes());
        }
        let end = whole.len();
        whole.push_str("],");
        let tools_at = whole.len() + tail[..4].iter().map(|part| part.len()).sum::<usize>();
        tail.iter().for_each(|part| whole.push_str(part));
        let system = system_raw.map(|raw| {
            let at = fields.len() + SYSTEM.len();
            Encoding {
                range: at..at + raw.get().len(),
                digest: cached_system.as_ref().map(|encoded| encoded.digest),
            }
        });
        let tools = tools_raw.map(|raw| Encoding {
            range: tools_at..tools_at + raw.get().len(),
            digest: cached_tools.as_ref().map(|encoded| encoded.digest),
        });
        let body = WireBytes::Whole(Arc::new(whole));
        assert_eq!(body.len(), end + tail_len, "a body has its parts' length");
        return Ok(WireBody {
            body,
            messages: start..end,
            system,
            tools,
            digests: Some((read_hash.finalize(), sent_hash.finalize())),
        });
    };
    let mut cached = cache
        .body()
        .or_else(|| cache.planted_body_for_seed(messages))
        .unwrap_or_default();
    let chunk_store = cache.chunk_store();
    let body_known = cached.known_stamped(messages, stamp);
    let mut at = cached.truncate(body_known);
    while at < messages.len() {
        let adopted = cached.try_adopt_chunk(messages, at, chunk_store);
        if adopted > 0 {
            at += adopted;
            continue;
        }
        let cold = cached.try_adopt_cold_run(messages, at, chunk_store);
        if cold > 0 {
            at += cold;
            continue;
        }
        let message = &messages[at];
        let json = message.encoded(false, &encode)?;
        cached.append(&json, message.wire_id(), messages, chunk_store);
        at += 1;
    }
    let previous = cache.seeded_hashed_with_body(messages, Some(&cached), &encode)?;
    let hashed = resumed_hashed(previous, messages, stamp, &encode)?;
    cached.set_stamp(stamp);
    let mut head = String::with_capacity(start);
    opening.iter().for_each(|part| head.push_str(part));
    head.push_str(OPEN);
    let end = start + cached.len();
    let mut closing = String::with_capacity(tail_len);
    closing.push_str("],");
    let at = end + closing.len() + tail[..4].iter().map(|part| part.len()).sum::<usize>();
    tail.iter().for_each(|part| closing.push_str(part));
    let system = system_raw.map(|raw| {
        let at = fields.len() + SYSTEM.len();
        Encoding {
            range: at..at + raw.get().len(),
            digest: cached_system.as_ref().map(|encoded| encoded.digest),
        }
    });
    let tools = tools_raw.map(|raw| Encoding {
        range: at..at + raw.get().len(),
        digest: cached_tools.as_ref().map(|encoded| encoded.digest),
    });
    let conversation = (hashed.read.finalize(), hashed.sent.finalize());
    let (sealed, messages_tail, messages_len) = cached.snapshot();
    let body = WireBytes::Joined(Arc::new(Joined {
        head,
        sealed,
        messages_tail,
        messages_len,
        tail: closing,
        whole: std::sync::OnceLock::new(),
    }));
    cache.keep_hashed(hashed);
    cache.keep_body(cached);
    assert_eq!(body.len(), end + tail_len, "a body has its parts' length");
    Ok(WireBody {
        body,
        messages: start..end,
        system,
        tools,
        digests: Some(conversation),
    })
}

fn resumed_hashed<M: WireMessage>(
    previous: wire_cache::Hashed,
    messages: &[M],
    stamp: Option<WireStamp>,
    encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
) -> Result<wire_cache::Hashed, ClaudeError> {
    let known = previous.known_stamped(messages, stamp);
    let fresh = messages[known..]
        .iter()
        .map(|message| message.digests(encode))
        .collect::<Result<Vec<_>, _>>()?;
    let shared = previous.shared(known, &fresh);
    let filled = messages[previous.missing(shared, known)]
        .iter()
        .map(|message| message.digests(encode))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(previous.resume(
        shared,
        known,
        messages[known..].iter().map(WireMessage::wire_id),
        filled,
        fresh,
        stamp,
    ))
}

fn planned_body<M: WireMessage>(
    mut parts: wire_plan::Parts,
    messages: &[M],
    cache: &WireCache,
    stamp: Option<WireStamp>,
    encode: &dyn Fn(&Message) -> Result<String, ClaudeError>,
) -> Result<WireBody, ClaudeError> {
    assert!(
        parts.messages.is_empty(),
        "a plan's parts start without messages"
    );
    let previous = cache.seeded_hashed(messages, encode)?;
    let hashed = resumed_hashed(previous, messages, stamp, encode)?;
    parts.messages = messages
        .iter()
        .map(|message| match message.planned() {
            Some(planned) => Ok(wire_plan::Item::Planned(planned)),
            None => message.encoded(false, encode).map(|json| match json {
                Encoded::Shared(json) => wire_plan::Item::Bytes(json),
                Encoded::Slice(json) => wire_plan::Item::Slice(json),
                Encoded::Borrowed(json) => wire_plan::Item::Bytes(Arc::from(json)),
                Encoded::Owned(json) => wire_plan::Item::Bytes(Arc::from(json)),
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    parts.source = cache.record_source();
    let system_digest = parts.system.as_ref().and_then(wire_plan::Raw::digest);
    let tools_digest = parts.tools.as_ref().and_then(wire_plan::Raw::digest);
    let plan = wire_plan::Plan::new(parts);
    let conversation = (hashed.read.finalize(), hashed.sent.finalize());
    cache.keep_hashed(hashed);
    let system = plan.system_range().map(|range| Encoding {
        range,
        digest: system_digest,
    });
    let tools = plan.tools_range().map(|range| Encoding {
        range,
        digest: tools_digest,
    });
    let range = plan.messages_start()..plan.messages_end();
    assert!(
        range.end <= plan.length(),
        "a plan's messages lie inside it"
    );
    Ok(WireBody {
        body: WireBytes::Plan(Arc::new(plan)),
        messages: range,
        system,
        tools,
        digests: Some(conversation),
    })
}

#[must_use]
pub fn message_check(json: &str) -> u64 {
    message_check_bytes(json.as_bytes())
}

#[must_use]
pub fn message_check_bytes(bytes: &[u8]) -> u64 {
    nanocode_digest::xxh64(bytes, 0)
}

fn cache_marker(json: &str) -> Option<(&str, &str)> {
    const KEY: &str = "\"cache_control\":{";
    let mut from = 0;
    loop {
        let at = from + memchr::memmem::find(&json.as_bytes()[from..], KEY.as_bytes())?;
        let value = at + KEY.len();
        let end = value + json[value..].find('}')? + 1;
        match json.as_bytes()[..at].last() {
            Some(b',') => return Some((&json[..at - 1], &json[end..])),
            Some(b'{') => {
                let after = &json[end..];
                return Some((&json[..at], after.strip_prefix(',').unwrap_or(after)));
            }
            _ => from = value,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub type ClaudeStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ClaudeError>> + Send>>;
#[cfg(target_family = "wasm")]
pub type ClaudeStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, ClaudeError>>>>;

#[doc(hidden)]
pub trait ToolFuture: Future + nanocode_platform::MaybeSend {}
impl<T: Future + nanocode_platform::MaybeSend> ToolFuture for T {}

const MAX_SSE_FRAME_BYTES: usize = 32 * 1024 * 1024;

type ResponseBytes = transport::HttpBody;

pub(crate) fn redact_error(error: ClaudeError, credentials: &[String]) -> ClaudeError {
    let scrub = |mut text: String| {
        for credential in credentials {
            text = text.replace(credential, "[redacted]");
        }
        text
    };
    match error {
        ClaudeError::StreamError { kind, message } => ClaudeError::StreamError {
            kind: scrub(kind),
            message: scrub(message),
        },
        ClaudeError::Protocol(message) => ClaudeError::Protocol(scrub(message)),
        ClaudeError::Json(error) => {
            let original = error.to_string();
            let redacted = scrub(original.clone());
            if redacted == original {
                ClaudeError::Json(error)
            } else {
                ClaudeError::Protocol(format!("invalid Messages JSON: {redacted}"))
            }
        }
        other => other,
    }
}

pub(crate) struct SseState {
    pub(crate) credentials: Vec<String>,
    pub(crate) response: ResponseBytes,
    events: Option<Box<dyn transport::layer::EventHook>>,
    bytes: Vec<u8>,
    data: Option<FrameData>,
    frame_bytes: usize,
    frame_start: usize,
    event_name: Option<std::ops::Range<usize>>,
    first_line: bool,
    skip_lf: bool,
    scan_start: usize,
    cursor: usize,
}

pub(crate) enum FrameData {
    Line(std::ops::Range<usize>),
    Joined(String),
}

pub(crate) struct Frame {
    event_name: Option<std::ops::Range<usize>>,
    data: FrameData,
}

impl SseState {
    pub(crate) fn new(
        response: ResponseBytes,
        credentials: Vec<String>,
        events: Option<Box<dyn transport::layer::EventHook>>,
    ) -> Self {
        Self {
            credentials,
            response,
            events,
            bytes: Vec::new(),
            data: None,
            frame_bytes: 0,
            frame_start: 0,
            event_name: None,
            first_line: true,
            skip_lf: false,
            scan_start: 0,
            cursor: 0,
        }
    }

    fn text(&self, range: std::ops::Range<usize>) -> Result<&str, ClaudeError> {
        std::str::from_utf8(&self.bytes[range])
            .map_err(|_| ClaudeError::Protocol("invalid UTF-8 SSE line".into()))
    }

    pub(crate) fn frame_data<'a>(&'a self, frame: &'a Frame) -> Result<&'a str, ClaudeError> {
        match &frame.data {
            FrameData::Line(range) => self.text(range.clone()),
            FrameData::Joined(data) => Ok(data.as_str()),
        }
    }

    pub(crate) fn handled_event(
        &mut self,
        frame: &Frame,
    ) -> Result<
        Option<transport::layer::BoxFuture<'static, Result<(), transport::layer::Error>>>,
        ClaudeError,
    > {
        let Some(events) = self.events.as_mut() else {
            return Ok(None);
        };
        let text = |range: std::ops::Range<usize>| {
            std::str::from_utf8(&self.bytes[range])
                .map_err(|_| ClaudeError::Protocol("invalid UTF-8 SSE line".into()))
        };
        let name = frame.event_name.clone().map(text).transpose()?;
        let data = match &frame.data {
            FrameData::Line(range) => text(range.clone())?,
            FrameData::Joined(data) => data,
        };
        Ok(events.event(transport::layer::Event { name, data }))
    }

    fn decode(&self, frame: &Frame) -> Result<StreamEvent, ClaudeError> {
        let event_name = frame
            .event_name
            .clone()
            .map(|range| self.text(range))
            .transpose()?
            .filter(|name| *name != "message");
        match &frame.data {
            FrameData::Line(range) => decode_stream_event(self.text(range.clone())?, event_name),
            FrameData::Joined(data) => decode_stream_event(data, event_name),
        }
    }

    pub(crate) fn pop_frame(&mut self) -> Result<Option<Frame>, ClaudeError> {
        loop {
            if self.skip_lf {
                if self.cursor == self.bytes.len() {
                    return Ok(None);
                }
                if self.bytes[self.cursor] == b'\n' {
                    self.cursor += 1;
                    self.scan_start = self.cursor;
                }
                self.skip_lf = false;
            }
            let delimiter = memchr::memchr2(b'\n', b'\r', &self.bytes[self.scan_start..])
                .map(|offset| self.scan_start + offset);
            let pending = delimiter.map_or(self.bytes.len(), |index| index + 1) - self.cursor;
            if pending + self.frame_bytes > MAX_SSE_FRAME_BYTES {
                return Err(ClaudeError::Protocol("SSE frame exceeds 32 MiB".into()));
            }
            let Some(index) = delimiter else {
                self.scan_start = self.bytes.len();
                return Ok(None);
            };
            self.frame_bytes += index + 1 - self.cursor;
            self.skip_lf = self.bytes[index] == b'\r';
            let start = self.cursor;
            self.cursor = index + 1;
            self.scan_start = self.cursor;

            let mut line_start = start;
            let line = std::str::from_utf8(&self.bytes[start..index])
                .map_err(|_| ClaudeError::Protocol("invalid UTF-8 SSE line".into()))?;
            if self.first_line {
                self.first_line = false;
                if line.starts_with('\u{feff}') {
                    line_start += '\u{feff}'.len_utf8();
                }
            }
            let line = &self.bytes[line_start..index];
            if line.is_empty() {
                self.frame_bytes = 0;
                self.frame_start = self.cursor;
                let event_name = self.event_name.take();
                let Some(data) = self.data.take() else {
                    continue;
                };
                return Ok(Some(Frame { event_name, data }));
            }
            let (field, value) = match memchr::memchr(b':', line) {
                Some(colon) => {
                    let value = line_start + colon + 1;
                    let value = if self.bytes.get(value) == Some(&b' ') && value < index {
                        value + 1
                    } else {
                        value
                    };
                    (&line[..colon], value..index)
                }
                None => (line, index..index),
            };
            match field {
                b"event" => self.event_name = (!value.is_empty()).then_some(value),
                b"data" => {
                    let text = |range: std::ops::Range<usize>| {
                        std::str::from_utf8(&self.bytes[range])
                            .map_err(|_| ClaudeError::Protocol("invalid UTF-8 SSE line".into()))
                    };
                    match &mut self.data {
                        None => self.data = Some(FrameData::Line(value)),
                        Some(FrameData::Line(first)) => {
                            let joined = format!("{}\n{}", text(first.clone())?, text(value)?);
                            self.data = Some(FrameData::Joined(joined));
                        }
                        Some(FrameData::Joined(joined)) => {
                            let value = text(value)?;
                            joined.push('\n');
                            joined.push_str(value);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) {
        let shift = self.frame_start;
        if shift > 0 {
            self.bytes.copy_within(shift.., 0);
            self.bytes.truncate(self.bytes.len() - shift);
            self.scan_start -= shift;
            self.cursor -= shift;
            self.frame_start = 0;
            let line = match &mut self.data {
                Some(FrameData::Line(range)) => Some(range),
                Some(FrameData::Joined(_)) | None => None,
            };
            for range in [line, self.event_name.as_mut()].into_iter().flatten() {
                *range = range.start - shift..range.end - shift;
            }
        }
        self.bytes.extend_from_slice(chunk);
    }
}

#[derive(Debug)]
enum BlockAccumulator {
    Text {
        text: String,
        extra: BTreeMap<String, Value>,
    },
    ToolUse {
        id: String,
        name: String,
        initial: RawInput,
        fragments: String,
        extra: BTreeMap<String, Value>,
    },
    Thinking {
        thinking: String,
        signature: String,
        extra: BTreeMap<String, Value>,
    },
    ServerToolUse {
        id: String,
        name: String,
        initial: RawInput,
        fragments: String,
        extra: BTreeMap<String, Value>,
    },
    McpToolUse {
        id: String,
        name: String,
        server_name: String,
        initial: RawInput,
        fragments: String,
        extra: BTreeMap<String, Value>,
    },
    Other(ContentBlock),
}

impl BlockAccumulator {
    const fn diagnostic_kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::ToolUse { .. } => "tool_use",
            Self::Thinking { .. } => "thinking",
            Self::ServerToolUse { .. } => "server_tool_use",
            Self::McpToolUse { .. } => "mcp_tool_use",
            Self::Other(block) => match block {
                ContentBlock::Image { .. } => "image",
                ContentBlock::Document { .. } => "document",
                ContentBlock::Text { .. } => "text",
                ContentBlock::ToolUse { .. } => "tool_use",
                ContentBlock::ServerToolUse { .. } => "server_tool_use",
                ContentBlock::WebSearchToolResult { .. } => "web_search_tool_result",
                ContentBlock::WebFetchToolResult { .. } => "web_fetch_tool_result",
                ContentBlock::ToolSearchToolResult { .. } => "tool_search_tool_result",
                ContentBlock::CodeExecutionToolResult { .. } => "code_execution_tool_result",
                ContentBlock::BashCodeExecutionToolResult { .. } => {
                    "bash_code_execution_tool_result"
                }
                ContentBlock::TextEditorCodeExecutionToolResult { .. } => {
                    "text_editor_code_execution_tool_result"
                }
                ContentBlock::McpToolUse { .. } => "mcp_tool_use",
                ContentBlock::McpToolResult { .. } => "mcp_tool_result",
                ContentBlock::McpToolListing { .. } => "mcp_tool_listing",
                ContentBlock::ToolResult { .. } => "tool_result",
                ContentBlock::Thinking { .. } => "thinking",
                ContentBlock::RedactedThinking { .. } => "redacted_thinking",
                ContentBlock::Compaction { .. } => "compaction",
                ContentBlock::ToolAddition { .. } => "tool_addition",
                ContentBlock::ToolRemoval { .. } => "tool_removal",
            },
        }
    }

    fn sealed(self) -> Self {
        match self {
            Self::Text { mut text, extra } => {
                text.shrink_to_fit();
                Self::Text { text, extra }
            }
            Self::Thinking {
                mut thinking,
                mut signature,
                extra,
            } => {
                thinking.shrink_to_fit();
                signature.shrink_to_fit();
                Self::Thinking {
                    thinking,
                    signature,
                    extra,
                }
            }
            Self::ToolUse { .. } | Self::ServerToolUse { .. } | Self::McpToolUse { .. } => {
                self.shrunk().parsed()
            }
            Self::Other(block) => Self::Other(block),
        }
    }

    fn shrunk(mut self) -> Self {
        if let Self::ToolUse { fragments, .. }
        | Self::ServerToolUse { fragments, .. }
        | Self::McpToolUse { fragments, .. } = &mut self
        {
            fragments.shrink_to_fit();
            assert_eq!(
                fragments.capacity(),
                fragments.len(),
                "a sealed input holds no slack"
            );
        }
        self
    }

    fn canonical_object(
        fragments: String,
    ) -> Result<RawInput, (String, Option<serde_json::Error>)> {
        if is_canonical_flat_object(fragments.as_bytes())
            && serde_json::from_str::<&RawValue>(&fragments).is_ok()
        {
            let input = RawInput::from_string(fragments).expect("validated JSON object");
            assert!(input.is_object(), "a canonical tool input is a JSON object");
            return Ok(input);
        }
        match serde_json::from_str::<Value>(&fragments) {
            Ok(value) if value.is_object() => {
                drop(fragments);
                let input = RawInput::from_value(&value);
                assert!(input.is_object(), "a canonical tool input is a JSON object");
                Ok(input)
            }
            Ok(_) => Err((fragments, None)),
            Err(error) => Err((fragments, Some(error))),
        }
    }

    fn parsed(self) -> Self {
        match self {
            Self::ToolUse {
                id,
                name,
                initial,
                fragments,
                extra,
            } if !fragments.is_empty() => match Self::canonical_object(fragments) {
                Ok(input) => Self::Other(ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    extra,
                }),
                Err((fragments, _)) => Self::ToolUse {
                    id,
                    name,
                    initial,
                    fragments,
                    extra,
                },
            },
            Self::ServerToolUse {
                id,
                name,
                initial,
                fragments,
                extra,
            } if !fragments.is_empty() => match Self::canonical_object(fragments) {
                Ok(input) => Self::Other(ContentBlock::ServerToolUse {
                    id,
                    name,
                    input,
                    extra,
                }),
                Err((fragments, _)) => Self::ServerToolUse {
                    id,
                    name,
                    initial,
                    fragments,
                    extra,
                },
            },
            Self::McpToolUse {
                id,
                name,
                server_name,
                initial,
                fragments,
                extra,
            } if !fragments.is_empty() => match Self::canonical_object(fragments) {
                Ok(input) => Self::Other(ContentBlock::McpToolUse {
                    id,
                    name,
                    server_name,
                    input,
                    extra,
                }),
                Err((fragments, _)) => Self::McpToolUse {
                    id,
                    name,
                    server_name,
                    initial,
                    fragments,
                    extra,
                },
            },
            other => other,
        }
    }

    fn finish(self) -> Result<ContentBlock, ClaudeError> {
        let block = match self {
            Self::Text { text, extra } => ContentBlock::Text { text, extra },
            Self::ToolUse {
                id,
                name,
                initial,
                fragments,
                extra,
            } => {
                let input = if fragments.is_empty() {
                    initial
                } else {
                    match Self::canonical_object(fragments) {
                        Ok(input) => input,
                        Err((fragments, _)) => {
                            let mut units = 0;
                            let raw: String = fragments
                                .chars()
                                .take_while(|c| {
                                    units += c.len_utf16();
                                    units <= 2048
                                })
                                .collect();
                            let unparsed = serde_json::json!({"__unparsedToolInput": {"raw": raw, "len": fragments.encode_utf16().count()}});
                            RawInput::from_value(&unparsed)
                        }
                    }
                };
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    extra,
                }
            }
            Self::ServerToolUse {
                id,
                name,
                initial,
                fragments,
                extra,
            } => {
                let input = if fragments.is_empty() {
                    initial
                } else {
                    match Self::canonical_object(fragments) {
                        Ok(input) => input,
                        Err((_, Some(error))) => return Err(error.into()),
                        Err((_, None)) => {
                            return Err(ClaudeError::Protocol(
                                "server tool input must be a JSON object".into(),
                            ));
                        }
                    }
                };
                ContentBlock::ServerToolUse {
                    id,
                    name,
                    input,
                    extra,
                }
            }
            Self::Thinking {
                thinking,
                signature,
                extra,
            } => ContentBlock::Thinking {
                thinking,
                signature,
                extra,
            },
            Self::McpToolUse {
                id,
                name,
                server_name,
                initial,
                fragments,
                extra,
            } => {
                let input = if fragments.is_empty() {
                    initial
                } else {
                    match Self::canonical_object(fragments) {
                        Ok(input) => input,
                        Err((_, Some(error))) => return Err(error.into()),
                        Err((_, None)) => {
                            return Err(ClaudeError::Protocol(
                                "MCP tool input must be a JSON object".into(),
                            ));
                        }
                    }
                };
                ContentBlock::McpToolUse {
                    id,
                    name,
                    server_name,
                    input,
                    extra,
                }
            }
            Self::Other(block) => block,
        };
        Ok(block)
    }
}

pub async fn collect_stream<S>(
    first: StreamEvent,
    mut events: S,
) -> Result<MessageResponse, ClaudeError>
where
    S: Stream<Item = Result<StreamEvent, ClaudeError>> + Unpin,
{
    let mut accumulator = MessageAccumulator::new(first)?;
    while let Some(event) = events.next().await {
        if accumulator.push(event?)? {
            return accumulator.finish();
        }
    }
    Err(ClaudeError::IncompleteStream)
}

pub struct MessageAccumulator {
    message: MessageResponse,
    active: BTreeMap<usize, BlockAccumulator>,
    completed: BTreeMap<usize, BlockAccumulator>,
    stopped: bool,
}

impl MessageAccumulator {
    pub fn new(first: StreamEvent) -> Result<Self, ClaudeError> {
        let StreamEvent::MessageStart { message } = first else {
            return Err(ClaudeError::Protocol("expected message_start".into()));
        };
        Ok(Self {
            message,
            active: BTreeMap::new(),
            completed: BTreeMap::new(),
            stopped: false,
        })
    }

    pub fn push(&mut self, event: StreamEvent) -> Result<bool, ClaudeError> {
        match event {
            StreamEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                if self.active.contains_key(&index) || self.completed.contains_key(&index) {
                    return Err(ClaudeError::Protocol(format!(
                        "duplicate content block {index}"
                    )));
                }
                let block = match content_block {
                    ContentBlock::Text { text, extra } => BlockAccumulator::Text { text, extra },
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        extra,
                    } => BlockAccumulator::ToolUse {
                        id,
                        name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    ContentBlock::ServerToolUse {
                        id,
                        name,
                        input,
                        extra,
                    } => BlockAccumulator::ServerToolUse {
                        id,
                        name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                        extra,
                    } => BlockAccumulator::Thinking {
                        thinking,
                        signature,
                        extra,
                    },
                    ContentBlock::McpToolUse {
                        id,
                        name,
                        server_name,
                        input,
                        extra,
                    } => BlockAccumulator::McpToolUse {
                        id,
                        name,
                        server_name,
                        initial: input,
                        fragments: String::new(),
                        extra,
                    },
                    other => BlockAccumulator::Other(other),
                };
                self.active.insert(index, block);
            }
            StreamEvent::ContentBlockDelta { index, delta } => {
                match (self.active.get_mut(&index), delta) {
                    (
                        Some(BlockAccumulator::Text { text, .. }),
                        ContentDelta::TextDelta { text: chunk },
                    ) => text.push_str(&chunk),
                    (
                        Some(BlockAccumulator::Text { extra, .. }),
                        ContentDelta::CitationsDelta { citation },
                    ) => match extra
                        .entry("citations".to_owned())
                        .or_insert_with(|| Value::Array(Vec::new()))
                    {
                        Value::Array(citations) => citations.push(citation),
                        _ => {
                            return Err(ClaudeError::Protocol(
                                "text citations must be an array".into(),
                            ));
                        }
                    },
                    (
                        Some(
                            BlockAccumulator::ToolUse { fragments, .. }
                            | BlockAccumulator::ServerToolUse { fragments, .. }
                            | BlockAccumulator::McpToolUse { fragments, .. },
                        ),
                        ContentDelta::InputJsonDelta { partial_json },
                    ) => fragments.push_str(&partial_json),
                    (
                        Some(BlockAccumulator::Thinking { thinking, .. }),
                        ContentDelta::ThinkingDelta { thinking: chunk },
                    ) => thinking.push_str(&chunk),
                    (
                        Some(BlockAccumulator::Thinking { signature, .. }),
                        ContentDelta::SignatureDelta { signature: chunk },
                    ) => signature.push_str(&chunk),
                    (Some(_), ContentDelta::Other) => {
                        return Err(ClaudeError::Protocol(format!(
                            "unsupported delta for content block {index}"
                        )));
                    }
                    _ => {
                        return Err(ClaudeError::Protocol(format!(
                            "unexpected delta for content block {index}"
                        )));
                    }
                }
            }
            StreamEvent::ContentBlockStop { index } => {
                let block = self.active.remove(&index).ok_or_else(|| {
                    ClaudeError::Protocol(format!("unknown content block {index}"))
                })?;
                self.completed.insert(index, block.sealed());
            }
            StreamEvent::MessageDelta { delta, usage } => {
                if let Some(container) = delta.container {
                    self.message.container = Some(container);
                }
                if let Some(reason) = delta.stop_reason {
                    self.message.stop_reason = Some(reason);
                }
                if let Some(details) = delta.stop_details {
                    self.message.stop_details = Some(details);
                }
                if let Some(input) = usage.input_tokens {
                    self.message.usage.input_tokens = input;
                }
                if let Some(cached) = usage.cache_read_input_tokens {
                    self.message.usage.cache_read_input_tokens = cached;
                }
                if let Some(created) = usage.cache_creation_input_tokens {
                    self.message.usage.cache_creation_input_tokens = created;
                }
                if let Some(output) = usage.output_tokens {
                    self.message.usage.output_tokens = output;
                }
                if let Some(reasoning) = usage.reasoning_output_tokens {
                    self.message.usage.reasoning_output_tokens = reasoning;
                }
                if let Some(cost) = usage.cost {
                    self.message.usage.cost = Some(cost);
                }
                self.message.usage.iterations = usage.iterations;
                self.message.usage.count_iterations();
            }
            StreamEvent::MessageStop => {
                self.stopped = true;
                return Ok(true);
            }
            StreamEvent::Error { error } => {
                return Err(ClaudeError::StreamError {
                    kind: error.kind,
                    message: error.message,
                });
            }
            StreamEvent::MessageStart { .. } => {
                return Err(ClaudeError::Protocol("duplicate message_start".into()));
            }
            StreamEvent::Ping | StreamEvent::Other => {}
        }
        Ok(false)
    }

    pub fn finish(self) -> Result<MessageResponse, ClaudeError> {
        if !self.stopped {
            return Err(ClaudeError::IncompleteStream);
        }
        let Self {
            mut message,
            active,
            mut completed,
            ..
        } = self;
        if message.stop_reason.is_none() {
            if active.is_empty() && completed.is_empty() {
                return Err(ClaudeError::IncompleteStream);
            }
            return Err(ClaudeError::Protocol("missing final stop_reason".into()));
        }
        let truncated = matches!(
            message.stop_reason,
            Some(StopReason::MaxTokens | StopReason::ModelContextWindowExceeded)
        );
        let refused = message.stop_reason == Some(StopReason::Refusal);
        for (index, block) in active {
            if refused {
                continue;
            }
            let block = match block {
                BlockAccumulator::Text { .. }
                | BlockAccumulator::ToolUse { .. }
                | BlockAccumulator::Thinking { .. }
                    if truncated =>
                {
                    block
                }
                _ => {
                    return Err(ClaudeError::Protocol(format!(
                        "message_stop before content_block_stop: stop_reason={}, block_kind={}, block_index={index}",
                        match message.stop_reason {
                            Some(StopReason::EndTurn) => "end_turn",
                            Some(StopReason::MaxTokens) => "max_tokens",
                            Some(StopReason::StopSequence) => "stop_sequence",
                            Some(StopReason::ToolUse) => "tool_use",
                            Some(StopReason::PauseTurn) => "pause_turn",
                            Some(StopReason::Refusal) => "refusal",
                            Some(StopReason::ModelContextWindowExceeded) =>
                                "model_context_window_exceeded",
                            Some(StopReason::Compaction) => "compaction",
                            Some(StopReason::Unknown) => "unknown",
                            None => "missing",
                        },
                        block.diagnostic_kind(),
                    )));
                }
            };
            completed.insert(index, block);
        }
        let count = completed.len();
        if completed.keys().copied().ne(0..count) {
            return Err(ClaudeError::Protocol(
                "non-contiguous content block indices".into(),
            ));
        }
        message.content = completed
            .into_values()
            .map(BlockAccumulator::finish)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(message)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactedHistory {
    pub messages: Vec<Message>,
    pub summary: String,
    pub dropped_messages: usize,
}

impl CompactedHistory {
    pub fn system_context(&self, system: &str) -> String {
        if self.summary.is_empty() {
            return system.to_owned();
        }
        if system.is_empty() {
            return format!("Conversation summary:\n{}", self.summary);
        }
        format!("{system}\n\nConversation summary:\n{}", self.summary)
    }
}

pub fn compact_history(
    history: &[Message],
    keep_recent: usize,
    summary: impl Into<String>,
) -> CompactedHistory {
    let mut start = history.len().saturating_sub(keep_recent);
    if start < history.len() && start > 0 {
        while start > 0 && !is_user_turn_start(&history[start]) {
            start -= 1;
        }
    }
    let summary = summary.into();
    let mut messages = history[start..].to_vec();
    if start > 0 || !summary.is_empty() {
        strip_thinking(&mut messages);
    }
    CompactedHistory {
        dropped_messages: history.len() - messages.len(),
        messages,
        summary,
    }
}

#[doc(hidden)]
pub fn strip_thinking(messages: &mut Vec<Message>) {
    messages.retain_mut(|message| {
        message.content.retain(|block| {
            !matches!(
                block,
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
            )
        });
        !message.content.is_empty()
    });
}

#[doc(hidden)]
pub fn is_user_turn_start(message: &Message) -> bool {
    message.role == Role::User
        && !message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
}

fn is_canonical_flat_object(bytes: &[u8]) -> bool {
    if bytes.len() < 2 || bytes[0] != b'{' || bytes[bytes.len() - 1] != b'}' {
        return false;
    }
    if bytes.len() == 2 {
        return true;
    }
    let mut i = 1;
    let end = bytes.len() - 1;
    let mut prev_key: Option<&[u8]> = None;
    loop {
        if i >= end || bytes[i] != b'"' {
            return false;
        }
        i += 1;
        let key_start = i;
        while i < end {
            let b = bytes[i];
            if b == b'"' {
                break;
            }
            if b == b'\\' || b < 0x20 {
                return false;
            }
            i += 1;
        }
        if i >= end || bytes[i] != b'"' {
            return false;
        }
        let key = &bytes[key_start..i];
        if let Some(prev) = prev_key
            && prev >= key
        {
            return false;
        }
        prev_key = Some(key);
        i += 1;
        if i >= end || bytes[i] != b':' {
            return false;
        }
        i += 1;
        if i >= end {
            return false;
        }
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < end {
                    let b = bytes[i];
                    if b == b'"' {
                        break;
                    }
                    if b < 0x20 {
                        return false;
                    }
                    if b == b'\\' {
                        i += 1;
                        if i >= end {
                            return false;
                        }
                        if !matches!(bytes[i], b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't') {
                            return false;
                        }
                    }
                    i += 1;
                }
                if i >= end || bytes[i] != b'"' {
                    return false;
                }
                i += 1;
            }
            b't' => {
                if bytes.get(i..i + 4) != Some(b"true") {
                    return false;
                }
                i += 4;
            }
            b'f' => {
                if bytes.get(i..i + 5) != Some(b"false") {
                    return false;
                }
                i += 5;
            }
            b'n' => {
                if bytes.get(i..i + 4) != Some(b"null") {
                    return false;
                }
                i += 4;
            }
            b'0' => {
                i += 1;
            }
            b'-' => {
                i += 1;
                if i >= end || !matches!(bytes[i], b'1'..=b'9') {
                    return false;
                }
                i += 1;
                while i < end && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            b'1'..=b'9' => {
                i += 1;
                while i < end && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            _ => return false,
        }
        if i == end {
            return true;
        }
        if bytes[i] != b',' {
            return false;
        }
        i += 1;
    }
}

#[cfg(test)]
mod transient_auth_tests {
    use super::*;

    fn http_err(status: u16, body: &str) -> ClaudeError {
        ClaudeError::Http {
            status,
            body: body.to_owned(),
            retry_after: None,
            should_retry: None,
        }
    }

    #[test]
    fn classifies_wrapped_503_concurrency_401_as_transient() {
        let astra_503 = http_err(
            401,
            r#"authentication failed (status=503): {"error":"Too many concurrent requests"}"#,
        );
        assert!(astra_503.is_transient());

        let wrapped_429 = http_err(
            401,
            "authentication failed (status=429): rate limit exceeded",
        );
        assert!(wrapped_429.is_transient());

        let real_auth_err = http_err(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        );
        assert!(!real_auth_err.is_transient());
    }
}
