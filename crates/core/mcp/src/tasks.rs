use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use serde_json::Value;

use crate::{
    jsonrpc::RpcError,
    protocol::{CallToolResult, JsonObject},
};

pub const RESULT_TYPE_TASK: &str = "task";
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Working,
    InputRequired,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::InputRequired => "input_required",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskMeta {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    pub created_at: String,
    pub last_updated_at: String,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputRequest {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputResponse {
    Error { error: RpcError },
    Result { result: Value },
}

impl InputResponse {
    #[must_use]
    pub const fn ok(result: Value) -> Self {
        Self::Result { result }
    }

    #[must_use]
    pub const fn err(error: RpcError) -> Self {
        Self::Error { error }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DetailedTask {
    Working {
        meta: TaskMeta,
    },
    InputRequired {
        meta: TaskMeta,
        input_requests: BTreeMap<String, InputRequest>,
    },
    Completed {
        meta: TaskMeta,
        result: Value,
    },
    Failed {
        meta: TaskMeta,
        error: RpcError,
    },
    Cancelled {
        meta: TaskMeta,
    },
}

impl DetailedTask {
    #[must_use]
    pub const fn meta(&self) -> &TaskMeta {
        match self {
            Self::Working { meta }
            | Self::InputRequired { meta, .. }
            | Self::Completed { meta, .. }
            | Self::Failed { meta, .. }
            | Self::Cancelled { meta } => meta,
        }
    }

    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.meta().task_id
    }

    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        match self {
            Self::Working { .. } => TaskStatus::Working,
            Self::InputRequired { .. } => TaskStatus::InputRequired,
            Self::Completed { .. } => TaskStatus::Completed,
            Self::Failed { .. } => TaskStatus::Failed,
            Self::Cancelled { .. } => TaskStatus::Cancelled,
        }
    }

    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }

    pub fn call_tool_result(&self) -> Result<Option<CallToolResult>, serde_json::Error> {
        match self {
            Self::Completed { result, .. } => serde_json::from_value(result.clone()).map(Some),
            Self::Working { .. }
            | Self::InputRequired { .. }
            | Self::Failed { .. }
            | Self::Cancelled { .. } => Ok(None),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTask {
    task_id: String,
    status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status_message: Option<String>,
    created_at: String,
    last_updated_at: String,
    #[serde(default)]
    ttl_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    poll_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_requests: Option<BTreeMap<String, InputRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

impl Serialize for DetailedTask {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let meta = self.meta();
        let raw = RawTask {
            task_id: meta.task_id.clone(),
            status: self.status(),
            status_message: meta.status_message.clone(),
            created_at: meta.created_at.clone(),
            last_updated_at: meta.last_updated_at.clone(),
            ttl_ms: meta.ttl_ms,
            poll_interval_ms: meta.poll_interval_ms,
            input_requests: match self {
                Self::InputRequired { input_requests, .. } => Some(input_requests.clone()),
                _ => None,
            },
            result: match self {
                Self::Completed { result, .. } => Some(result.clone()),
                _ => None,
            },
            error: match self {
                Self::Failed { error, .. } => Some(error.clone()),
                _ => None,
            },
        };
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DetailedTask {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawTask::deserialize(deserializer)?;
        if raw.task_id.trim().is_empty() {
            return Err(D::Error::custom("taskId must not be empty"));
        }
        let meta = TaskMeta {
            task_id: raw.task_id,
            status_message: raw.status_message,
            created_at: raw.created_at,
            last_updated_at: raw.last_updated_at,
            ttl_ms: raw.ttl_ms,
            poll_interval_ms: raw.poll_interval_ms,
        };
        match raw.status {
            TaskStatus::Working => Ok(Self::Working { meta }),
            TaskStatus::InputRequired => Ok(Self::InputRequired {
                meta,
                input_requests: raw
                    .input_requests
                    .ok_or_else(|| D::Error::missing_field("inputRequests"))?,
            }),
            TaskStatus::Completed => Ok(Self::Completed {
                meta,
                result: raw
                    .result
                    .ok_or_else(|| D::Error::missing_field("result"))?,
            }),
            TaskStatus::Failed => Ok(Self::Failed {
                meta,
                error: raw.error.ok_or_else(|| D::Error::missing_field("error"))?,
            }),
            TaskStatus::Cancelled => Ok(Self::Cancelled { meta }),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CallToolOutcome {
    Complete(CallToolResult),
    Task(DetailedTask),
}

impl CallToolOutcome {
    pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
        let is_task = value.get("resultType").and_then(Value::as_str) == Some(RESULT_TYPE_TASK);
        if is_task {
            serde_json::from_value(value).map(Self::Task)
        } else {
            serde_json::from_value(value).map(Self::Complete)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTaskParams {
    pub task_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskParams {
    pub task_id: String,
    pub input_responses: BTreeMap<String, InputResponse>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonObject>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelTaskParams {
    pub task_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    IdMismatch {
        expected: String,
        actual: String,
    },
    RegressionFromTerminal {
        task_id: String,
        from: TaskStatus,
        to: TaskStatus,
    },
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdMismatch { expected, actual } => {
                write!(f, "task update id {actual} does not match {expected}")
            }
            Self::RegressionFromTerminal { task_id, from, to } => {
                write!(f, "task {task_id} cannot transition from {from} to {to}")
            }
        }
    }
}

impl std::error::Error for TaskError {}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskTransition {
    pub changed: bool,
    pub new_input_requests: BTreeMap<String, InputRequest>,
    pub next_poll_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskTracker {
    task: DetailedTask,
    answered_keys: BTreeSet<String>,
    min_poll_ms: u64,
    next_poll_at_ms: Option<u64>,
    ttl_deadline_ms: Option<u64>,
}

impl TaskTracker {
    #[must_use]
    pub fn new(task: DetailedTask, now_ms: u64, min_poll_ms: u64) -> Self {
        assert!(!task.task_id().is_empty());
        assert!(min_poll_ms > 0);
        let ttl_deadline_ms = task.meta().ttl_ms.map(|ttl| now_ms.saturating_add(ttl));
        let next_poll_at_ms = next_poll_deadline(&task, now_ms, min_poll_ms);
        Self {
            task,
            answered_keys: BTreeSet::new(),
            min_poll_ms,
            next_poll_at_ms,
            ttl_deadline_ms,
        }
    }

    #[must_use]
    pub fn restore(
        task: DetailedTask,
        answered_keys: BTreeSet<String>,
        min_poll_ms: u64,
        next_poll_at_ms: Option<u64>,
        ttl_deadline_ms: Option<u64>,
    ) -> Self {
        assert!(!task.task_id().is_empty());
        assert!(min_poll_ms > 0);
        Self {
            task,
            answered_keys,
            min_poll_ms,
            next_poll_at_ms,
            ttl_deadline_ms,
        }
    }

    #[must_use]
    pub const fn task(&self) -> &DetailedTask {
        &self.task
    }

    #[must_use]
    pub const fn answered_keys(&self) -> &BTreeSet<String> {
        &self.answered_keys
    }

    #[must_use]
    pub const fn next_poll_at_ms(&self) -> Option<u64> {
        self.next_poll_at_ms
    }

    #[must_use]
    pub const fn ttl_deadline_ms(&self) -> Option<u64> {
        self.ttl_deadline_ms
    }

    #[must_use]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        !self.task.is_terminal()
            && self
                .ttl_deadline_ms
                .is_some_and(|deadline| now_ms >= deadline)
    }

    #[must_use]
    pub fn pending_input_requests(&self) -> BTreeMap<String, InputRequest> {
        match &self.task {
            DetailedTask::InputRequired { input_requests, .. } => input_requests
                .iter()
                .filter(|(key, _)| !self.answered_keys.contains(*key))
                .map(|(key, req)| (key.clone(), req.clone()))
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    pub fn mark_answered(&mut self, keys: impl IntoIterator<Item = String>) {
        for key in keys {
            self.answered_keys.insert(key);
        }
    }

    pub fn observe(
        &mut self,
        update: DetailedTask,
        now_ms: u64,
    ) -> Result<TaskTransition, TaskError> {
        if update.task_id() != self.task.task_id() {
            return Err(TaskError::IdMismatch {
                expected: self.task.task_id().to_owned(),
                actual: update.task_id().to_owned(),
            });
        }
        if self.task.is_terminal() {
            if update == self.task {
                return Ok(TaskTransition {
                    changed: false,
                    new_input_requests: BTreeMap::new(),
                    next_poll_at_ms: None,
                });
            }
            return Err(TaskError::RegressionFromTerminal {
                task_id: self.task.task_id().to_owned(),
                from: self.task.status(),
                to: update.status(),
            });
        }
        let changed = update != self.task;
        self.task = update;
        self.next_poll_at_ms = next_poll_deadline(&self.task, now_ms, self.min_poll_ms);
        let new_input_requests = self.pending_input_requests();
        Ok(TaskTransition {
            changed,
            new_input_requests,
            next_poll_at_ms: self.next_poll_at_ms,
        })
    }
}

fn next_poll_deadline(task: &DetailedTask, now_ms: u64, min_poll_ms: u64) -> Option<u64> {
    if task.is_terminal() {
        return None;
    }
    let interval = task
        .meta()
        .poll_interval_ms
        .unwrap_or(DEFAULT_POLL_INTERVAL_MS)
        .max(min_poll_ms);
    Some(now_ms.saturating_add(interval))
}
