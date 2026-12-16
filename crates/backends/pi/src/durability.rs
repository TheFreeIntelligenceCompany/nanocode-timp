use crate::types::{CacheRetention, PiContent, PiMessage};
use nanocode_agent_core::{
    HarnessFamily, ModelSelection, SessionCheckpoint, Thinking, input::PromptMessage,
};
use nanocode_durability::{
    AdmittedTurn, CheckpointFormat, EncodedPayload, Result as DurableResult, SessionRecord,
    TranscriptItem,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const FAMILY: &str = "pi";
pub const FORMAT: &str = "pi.v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PiCheckpointPayload {
    pub format: String,
    pub model: String,
    pub thinking: String,
    pub messages: Vec<PiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<crate::fold::PiPinnedTemplate>,
    #[serde(default)]
    pub cache_one_hour: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default)]
    pub last_request_unix_ms: u64,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub last_est_tokens: u64,
}

impl PiCheckpointPayload {
    #[must_use]
    pub fn new(model: String, thinking: Thinking, messages: Vec<PiMessage>) -> Self {
        Self {
            format: FORMAT.to_owned(),
            model,
            thinking: thinking_str(thinking).to_owned(),
            messages,
            template: None,
            cache_one_hour: false,
            cache_retention: None,
            last_request_unix_ms: 0,
            last_input_tokens: 0,
            last_est_tokens: 0,
        }
    }

    #[must_use]
    pub fn resolved_cache_retention(&self) -> Option<CacheRetention> {
        self.cache_retention
            .or_else(|| self.cache_one_hour.then_some(CacheRetention::Long))
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({ "format": FORMAT }))
    }
}

#[must_use]
pub const fn thinking_str(thinking: Thinking) -> &'static str {
    match thinking {
        Thinking::None => "none",
        Thinking::Low => "low",
        Thinking::Medium => "medium",
        Thinking::High => "high",
        Thinking::Xhigh => "xhigh",
        Thinking::Max | Thinking::Ultra => "max",
        Thinking::Persistent => "persistent",
    }
}

#[must_use]
pub fn parse_thinking(raw: &str) -> Option<Thinking> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(Thinking::None),
        "low" | "minimal" => Some(Thinking::Low),
        "medium" => Some(Thinking::Medium),
        "high" => Some(Thinking::High),
        "xhigh" => Some(Thinking::Xhigh),
        "max" => Some(Thinking::Max),
        "ultra" => Some(Thinking::Ultra),
        "persistent" => Some(Thinking::Persistent),
        _ => None,
    }
}

#[must_use]
pub fn decode_messages(checkpoint: &Value) -> Vec<PiMessage> {
    checkpoint
        .get("messages")
        .and_then(|val| serde_json::from_value::<Vec<PiMessage>>(val.clone()).ok())
        .unwrap_or_default()
}

#[must_use]
pub fn prompt_messages(messages: &[PiMessage]) -> Vec<PromptMessage> {
    let mut out = Vec::new();
    for msg in messages {
        match msg {
            PiMessage::User { content } => {
                let text = join_text(content);
                if !text.is_empty() {
                    out.push(PromptMessage::user(text));
                }
            }
            PiMessage::Assistant { content, .. } => {
                let text = join_text(content);
                if !text.is_empty() {
                    out.push(PromptMessage::assistant(text));
                }
            }
            PiMessage::ToolResult { .. } => {}
        }
    }
    out
}

fn join_text(content: &[PiContent]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            PiContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct PiCheckpointFormat;

impl CheckpointFormat for PiCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn owns(&self, checkpoint: &Value) -> bool {
        checkpoint.get("format").and_then(Value::as_str) == Some(FORMAT)
    }

    fn encode(&self, checkpoint: Value) -> DurableResult<EncodedPayload> {
        EncodedPayload::encode(&checkpoint)
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        checkpoint: Value,
    ) -> DurableResult<SessionCheckpoint> {
        let model = checkpoint
            .get("model")
            .and_then(Value::as_str)
            .map(|name| ModelSelection::new(HarnessFamily::new(FAMILY), name))
            .unwrap_or_else(|| record.model.clone());
        let thinking = checkpoint
            .get("thinking")
            .and_then(Value::as_str)
            .and_then(parse_thinking)
            .unwrap_or_else(|| crate::types::default_thinking_for_model(&model.model));
        Ok(SessionCheckpoint::native(
            record.session_id.clone(),
            model,
            thinking,
            record.lineage.clone(),
            record.session_id.clone(),
            None,
            true,
            checkpoint,
        ))
    }

    fn thinking(&self, record: &SessionRecord, checkpoint: &Value) -> DurableResult<Thinking> {
        let model_name = checkpoint
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(record.model.model.as_str());
        Ok(checkpoint
            .get("thinking")
            .and_then(Value::as_str)
            .and_then(parse_thinking)
            .unwrap_or_else(|| crate::types::default_thinking_for_model(model_name)))
    }

    fn transcript(&self, checkpoint: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        let mut items = Vec::new();
        for msg in decode_messages(checkpoint) {
            match msg {
                PiMessage::User { content } => {
                    let text = join_text(&content);
                    if !text.is_empty() {
                        items.push(TranscriptItem::User(text));
                    }
                }
                PiMessage::Assistant { content, .. } => {
                    let text = join_text(&content);
                    if !text.is_empty() {
                        items.push(TranscriptItem::Assistant(text));
                    }
                }
                PiMessage::ToolResult { .. } => {}
            }
        }
        items
    }
}
