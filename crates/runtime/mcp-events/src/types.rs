use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use nanocode_durability_core::StoreError;
use nanocode_mcp::{
    CallToolResult, DeliveryMode, DetailedTask, EventOccurrence, InputRequest, RpcError, TaskError,
    WebhookError, protocol::JsonObject,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(not(target_family = "wasm"))]
pub type McpFuture<'a, T> = nanocode_sync::future::BoxFuture<'a, T>;
#[cfg(target_family = "wasm")]
pub type McpFuture<'a, T> = nanocode_sync::future::LocalBoxFuture<'a, T>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Active,
    Terminated,
}

impl SubscriptionStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Terminated => "terminated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "terminated" => Some(Self::Terminated),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptionSpec {
    pub server: String,
    pub principal: String,
    pub event_name: String,
    pub arguments: JsonObject,
    pub mode: DeliveryMode,
    pub webhook_url: Option<String>,
    pub secret_ref: Option<String>,
    pub max_age_ms: Option<u64>,
    pub ttl_ms: Option<Option<u64>>,
    pub heartbeat_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub sub_key: String,
    pub server: String,
    pub principal: String,
    pub event_name: String,
    pub arguments: JsonObject,
    pub mode: DeliveryMode,
    pub webhook_id: Option<String>,
    pub webhook_url: Option<String>,
    pub secret_ref: Option<String>,
    pub cursor: Option<String>,
    pub status: SubscriptionStatus,
    pub next_poll_ms: u64,
    pub refresh_before_ms: Option<u64>,
    pub heartbeat_ms: Option<u64>,
    pub lease_holder: Option<String>,
    pub lease_until_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub scope: String,
    pub call_id: String,
    pub server: String,
    pub tool_name: String,
    pub task: DetailedTask,
    pub answered_keys: BTreeSet<String>,
    pub next_poll_ms: Option<u64>,
    pub ttl_deadline_ms: Option<u64>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Event,
    Gap,
    Terminated,
    TaskUpdated,
}

impl EventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Gap => "gap",
            Self::Terminated => "terminated",
            Self::TaskUpdated => "task_updated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "event" => Some(Self::Event),
            "gap" => Some(Self::Gap),
            "terminated" => Some(Self::Terminated),
            "task_updated" => Some(Self::TaskUpdated),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IncomingEvent {
    pub kind: EventKind,
    pub subscription_key: String,
    pub event_id: String,
    pub server: String,
    pub name: String,
    pub occurred_at_ms: u64,
    pub received_at_ms: u64,
    pub payload: Value,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredMcpEvent {
    pub seq: u64,
    pub kind: EventKind,
    pub subscription_key: String,
    pub event_id: String,
    pub server: String,
    pub name: String,
    pub occurred_at_ms: u64,
    pub received_at_ms: u64,
    pub payload: Value,
    pub cursor: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventInsertOutcome {
    Inserted { seq: u64 },
    Duplicate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpDelivery {
    Event {
        seq: Option<u64>,
        subscription_key: String,
        server: String,
        occurrence: EventOccurrence,
    },
    Gap {
        seq: Option<u64>,
        subscription_key: String,
        server: String,
        name: String,
        cursor: Option<String>,
    },
    Terminated {
        seq: Option<u64>,
        subscription_key: String,
        server: String,
        name: String,
        error: RpcError,
    },
    TaskUpdated {
        seq: Option<u64>,
        scope: String,
        call_id: String,
        server: String,
        task: DetailedTask,
    },
}

impl McpDelivery {
    #[must_use]
    pub const fn seq(&self) -> Option<u64> {
        match self {
            Self::Event { seq, .. }
            | Self::Gap { seq, .. }
            | Self::Terminated { seq, .. }
            | Self::TaskUpdated { seq, .. } => *seq,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TaskCallResult {
    Completed(CallToolResult),
    InputRequired {
        task: DetailedTask,
        pending_requests: BTreeMap<String, InputRequest>,
    },
    Pending(DetailedTask),
    Failed {
        task: DetailedTask,
        error: RpcError,
    },
    Cancelled(DetailedTask),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookAck {
    Challenge(String),
    Accepted { seq: u64 },
    Duplicate,
    UnknownSubscription,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpStoreError {
    Backend(String),
    Decode(String),
    NotFound(String),
}

impl fmt::Display for McpStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(message) | Self::Decode(message) => f.write_str(message),
            Self::NotFound(key) => write!(f, "MCP state record not found: {key}"),
        }
    }
}

impl std::error::Error for McpStoreError {}

impl From<StoreError> for McpStoreError {
    fn from(error: StoreError) -> Self {
        Self::Backend(error.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpSinkError {
    Closed,
    Full,
    Backend(String),
}

impl fmt::Display for McpSinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("MCP event sink is closed"),
            Self::Full => f.write_str("MCP event sink is full"),
            Self::Backend(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for McpSinkError {}

#[derive(Clone, Debug, PartialEq)]
pub enum McpTransportError {
    Rpc(RpcError),
    Transport(String),
    Protocol(String),
    IdleTimeout,
    Closed,
}

impl fmt::Display for McpTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(error) => write!(f, "MCP RPC error: {error}"),
            Self::Transport(message) => write!(f, "MCP transport error: {message}"),
            Self::Protocol(message) => write!(f, "MCP protocol error: {message}"),
            Self::IdleTimeout => f.write_str("MCP stream idle timeout exceeded"),
            Self::Closed => f.write_str("MCP transport closed"),
        }
    }
}

impl std::error::Error for McpTransportError {}

#[derive(Clone, Debug, PartialEq)]
pub enum DriverError {
    Store(McpStoreError),
    Sink(McpSinkError),
    Transport(McpTransportError),
    Task(TaskError),
    Webhook(WebhookError),
    InvalidSpec(String),
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "{error}"),
            Self::Sink(error) => write!(f, "{error}"),
            Self::Transport(error) => write!(f, "{error}"),
            Self::Task(error) => write!(f, "{error}"),
            Self::Webhook(error) => write!(f, "{error}"),
            Self::InvalidSpec(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for DriverError {}

impl From<McpStoreError> for DriverError {
    fn from(error: McpStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<McpSinkError> for DriverError {
    fn from(error: McpSinkError) -> Self {
        Self::Sink(error)
    }
}

impl From<McpTransportError> for DriverError {
    fn from(error: McpTransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<TaskError> for DriverError {
    fn from(error: TaskError) -> Self {
        Self::Task(error)
    }
}

impl From<WebhookError> for DriverError {
    fn from(error: WebhookError) -> Self {
        Self::Webhook(error)
    }
}
