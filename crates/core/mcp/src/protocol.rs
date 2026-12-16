use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";
pub const STATELESS_SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    STATELESS_PROTOCOL_VERSION,
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
pub const HEADER_MISMATCH: i64 = -32020;
pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
pub const NOT_FOUND: i64 = -32023;
pub const FORBIDDEN: i64 = -32024;
pub const RESOURCE_EXHAUSTED: i64 = -32025;
pub const UNSUPPORTED: i64 = -32026;
pub const CALLBACK_ENDPOINT_ERROR: i64 = -32027;

pub const INITIALIZE: &str = "initialize";
pub const INITIALIZED: &str = "notifications/initialized";
pub const CANCELLED: &str = "notifications/cancelled";
pub const PING: &str = "ping";
pub const TOOLS_LIST: &str = "tools/list";
pub const TOOLS_CALL: &str = "tools/call";
pub const RESOURCES_LIST: &str = "resources/list";
pub const RESOURCE_TEMPLATES_LIST: &str = "resources/templates/list";
pub const RESOURCES_READ: &str = "resources/read";
pub const ROOTS_LIST: &str = "roots/list";
pub const ELICITATION_CREATE: &str = "elicitation/create";
pub const SERVER_DISCOVER: &str = "server/discover";
pub const PROMPTS_GET: &str = "prompts/get";
pub const SUBSCRIPTIONS_LISTEN: &str = "subscriptions/listen";
pub const SUBSCRIPTIONS_ACKNOWLEDGED: &str = "notifications/subscriptions/acknowledged";
pub const TASKS_GET: &str = "tasks/get";
pub const TASKS_UPDATE: &str = "tasks/update";
pub const TASKS_CANCEL: &str = "tasks/cancel";
pub const TASKS_NOTIFICATION: &str = "notifications/tasks";
pub const EVENTS_LIST: &str = "events/list";
pub const EVENTS_POLL: &str = "events/poll";
pub const EVENTS_STREAM: &str = "events/stream";
pub const EVENTS_SUBSCRIBE: &str = "events/subscribe";
pub const EVENTS_UNSUBSCRIBE: &str = "events/unsubscribe";
pub const EVENTS_ACTIVE: &str = "notifications/events/active";
pub const EVENTS_EVENT: &str = "notifications/events/event";
pub const EVENTS_HEARTBEAT: &str = "notifications/events/heartbeat";
pub const EVENTS_ERROR: &str = "notifications/events/error";
pub const EVENTS_TERMINATED: &str = "notifications/events/terminated";
pub const EVENTS_LIST_CHANGED: &str = "notifications/events/list_changed";

pub type JsonObject = Map<String, Value>;

pub const RESUME_META_KEY: &str = "io.nanocode/resume";
pub const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub const CLIENT_INFO_META_KEY: &str = "io.modelcontextprotocol/clientInfo";
pub const CLIENT_CAPABILITIES_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
pub const SUBSCRIPTION_ID_META_KEY: &str = "io.modelcontextprotocol/subscriptionId";
pub const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";
pub const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Implementation {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Implementation {
    #[must_use]
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            title: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: String,
    pub capabilities: JsonObject,
    pub client_info: Implementation,
}

impl InitializeParams {
    #[must_use]
    pub fn new(client_info: Implementation) -> Self {
        Self {
            protocol_version: LATEST_PROTOCOL_VERSION.to_owned(),
            capabilities: JsonObject::new(),
            client_info,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<JsonObject>,
}

impl ServerCapabilities {
    #[must_use]
    pub fn from_negotiated(info: &Value) -> Self {
        info.get("capabilities")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub const fn supports_tools(&self) -> bool {
        self.tools.is_some()
    }

    #[must_use]
    pub const fn supports_resources(&self) -> bool {
        self.resources.is_some()
    }

    #[must_use]
    pub fn supports_extension(&self, identifier: &str) -> bool {
        self.extensions
            .as_ref()
            .is_some_and(|extensions| extensions.contains_key(identifier))
    }

    #[must_use]
    pub fn supports_tasks(&self) -> bool {
        self.supports_extension(TASKS_EXTENSION)
    }

    #[must_use]
    pub fn supports_events(&self) -> bool {
        self.supports_extension(EVENTS_EXTENSION)
    }

    #[must_use]
    pub fn events_list_changed(&self) -> bool {
        self.extensions
            .as_ref()
            .and_then(|extensions| extensions.get(EVENTS_EXTENSION))
            .and_then(Value::as_object)
            .and_then(|settings| settings.get("listChanged"))
            .and_then(Value::as_bool)
            == Some(true)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_list_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts_list_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources_list_changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_subscriptions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_list_changed: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionsListenParams {
    pub notifications: SubscriptionFilter,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionsAcknowledgedParams {
    pub notifications: SubscriptionFilter,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<Implementation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: JsonObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<JsonObject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

impl Tool {
    #[must_use]
    pub fn resumable(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.get(RESUME_META_KEY))
            .and_then(Value::as_bool)
            == Some(true)
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.annotations
            .as_ref()
            .is_some_and(|annotations| annotations.read_only_hint == Some(true))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PaginatedParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    pub tools: Vec<Tool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    pub resources: Vec<JsonObject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourceTemplatesResult {
    pub resource_templates: Vec<JsonObject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadResourceParams {
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadResourceResult {
    pub contents: Vec<JsonObject>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallToolParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonObject>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

impl CallToolParams {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arguments: None,
            meta: None,
        }
    }

    #[must_use]
    pub fn with_arguments(mut self, arguments: JsonObject) -> Self {
        self.arguments = Some(arguments);
        self
    }

    pub fn insert_meta(&mut self, key: impl Into<String>, value: Value) {
        self.meta
            .get_or_insert_with(JsonObject::new)
            .insert(key.into(), value);
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContentBlock(pub JsonObject);

pub enum ContentKind<'a> {
    Text {
        text: &'a str,
        meta: Option<&'a JsonObject>,
    },
    Image {
        data: &'a str,
        mime_type: &'a str,
        meta: Option<&'a JsonObject>,
    },
    Audio {
        data: &'a str,
        mime_type: &'a str,
        meta: Option<&'a JsonObject>,
    },
    Other,
}

impl ContentBlock {
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.0.get("type").and_then(Value::as_str)
    }

    #[must_use]
    pub fn meta(&self) -> Option<&JsonObject> {
        self.0.get("_meta").and_then(Value::as_object)
    }

    fn string(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    #[must_use]
    pub fn kind(&self) -> ContentKind<'_> {
        let meta = self.meta();
        match self.content_type() {
            Some("text") => self
                .string("text")
                .map_or(ContentKind::Other, |text| ContentKind::Text { text, meta }),
            Some(kind @ ("image" | "audio")) => {
                match (self.string("data"), self.string("mimeType")) {
                    (Some(data), Some(mime_type)) if kind == "image" => ContentKind::Image {
                        data,
                        mime_type,
                        meta,
                    },
                    (Some(data), Some(mime_type)) => ContentKind::Audio {
                        data,
                        mime_type,
                        meta,
                    },
                    _ => ContentKind::Other,
                }
            }
            _ => ContentKind::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resumption {
    Answered,
    NotSeen,
    Unknown,
}

impl CallToolResult {
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.is_error.unwrap_or(false)
    }

    #[must_use]
    pub fn resumption(&self) -> Resumption {
        match self
            .meta
            .as_ref()
            .and_then(|meta| meta.get(RESUME_META_KEY))
            .and_then(Value::as_str)
        {
            Some("not_seen") => Resumption::NotSeen,
            Some("unknown") => Resumption::Unknown,
            _ => Resumption::Answered,
        }
    }
}
