use crate::durability::{FAMILY, PiCheckpointPayload, decode_messages, parse_thinking};
use crate::types::{
    CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolCall, ProviderKind,
};
use nanocode_agent_core::Thinking;
use nanocode_durability::facts::{Decision, DurableFold, Fact, FoldError, Seen};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiPinnedTemplate {
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub tools: Vec<crate::types::PiToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
}
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PiDecision {
    Template(PiPinnedTemplate),
    TurnStarted {
        request_id: String,
        prompt: Vec<PiContent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steers: Vec<Vec<PiContent>>,
    },
    UserMessage {
        content: Vec<PiContent>,
    },
    Compacted {
        messages: Vec<PiMessage>,
    },
    Compacting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_turn: Option<String>,
    },
    TurnFinished {
        request_id: String,
    },
    CacheState {
        #[serde(default)]
        cache_one_hour: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_retention: Option<CacheRetention>,
        #[serde(default)]
        last_request_unix_ms: u64,
    },
    Settings {
        thinking: Thinking,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PiCompacted {
    pub messages: Vec<PiMessage>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PiFold {
    pub messages: Vec<PiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub answered_calls: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_template: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacting: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<PiPinnedTemplate>,
    #[serde(default)]
    pub cache_one_hour: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default)]
    pub last_request_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub last_est_tokens: u64,
}

impl PiFold {
    #[must_use]
    pub const fn has_template(&self) -> bool {
        self.has_template
    }

    #[must_use]
    pub fn resolved_cache_retention(&self) -> Option<CacheRetention> {
        self.cache_retention
            .or_else(|| self.cache_one_hour.then_some(CacheRetention::Long))
    }

    #[must_use]
    pub fn pending_tool_calls(&self) -> Vec<PiToolCall> {
        let mut answered = BTreeSet::new();
        let mut idx = self.messages.len();
        while idx > 0 {
            match &self.messages[idx - 1] {
                PiMessage::ToolResult { tool_call_id, .. } => {
                    answered.insert(tool_call_id.as_str());
                    idx -= 1;
                }
                _ => break,
            }
        }
        let Some(PiMessage::Assistant { content, .. }) =
            idx.checked_sub(1).and_then(|i| self.messages.get(i))
        else {
            return Vec::new();
        };
        content
            .iter()
            .filter_map(|block| match block {
                PiContent::ToolCall {
                    id,
                    name,
                    arguments,
                } if !answered.contains(id.as_str()) && !self.answered_calls.contains(id) => {
                    Some(PiToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    })
                }
                _ => None,
            })
            .collect()
    }

    #[must_use]
    pub fn completed_tail_text(&self) -> Option<String> {
        let PiMessage::Assistant { content, .. } = self.messages.last()? else {
            return None;
        };
        if content
            .iter()
            .any(|block| matches!(block, PiContent::ToolCall { .. }))
        {
            return None;
        }
        let text = content
            .iter()
            .filter_map(|block| match block {
                PiContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        (!text.trim().is_empty()).then_some(text)
    }
}

impl DurableFold for PiFold {
    const FAMILY: &'static str = FAMILY;
    const FORMAT: u32 = 1;
    type Decision = PiDecision;

    fn apply(&mut self, seq: u64, fact: Seen<'_, Self::Decision>) -> Result<(), FoldError> {
        match fact {
            Fact::Base(base) => {
                let value: Value =
                    serde_json::from_str(base.checkpoint.get()).map_err(|error| {
                        FoldError::Decode {
                            seq,
                            reason: format!("pi base checkpoint does not decode: {error}"),
                        }
                    })?;
                self.messages = decode_messages(&value);
                self.active_turn = None;
                self.answered_calls.clear();
                if let Ok(payload) = serde_json::from_value::<PiCheckpointPayload>(value) {
                    self.template = payload.template;
                    self.cache_one_hour = payload.cache_one_hour;
                    self.cache_retention = payload
                        .cache_retention
                        .or_else(|| payload.cache_one_hour.then_some(CacheRetention::Long));
                    self.last_request_unix_ms = payload.last_request_unix_ms;
                    self.thinking = parse_thinking(&payload.thinking);
                    self.last_input_tokens = payload.last_input_tokens;
                    self.last_est_tokens = payload.last_est_tokens;
                }
            }
            Fact::Decision(Decision::Backend(decision)) => match decision {
                PiDecision::Template(pinned) => {
                    self.has_template = true;
                    if !pinned.system_prompt.is_empty() || !pinned.tools.is_empty() {
                        self.template = Some(pinned.clone());
                    }
                }
                PiDecision::TurnStarted {
                    request_id,
                    prompt,
                    steers,
                } => {
                    self.active_turn = Some(request_id.clone());
                    self.answered_calls.clear();
                    self.messages.push(PiMessage::User {
                        content: prompt.clone(),
                    });
                    for steer in steers {
                        self.messages.push(PiMessage::User {
                            content: steer.clone(),
                        });
                    }
                }
                PiDecision::UserMessage { content } => {
                    self.messages.push(PiMessage::User {
                        content: content.clone(),
                    });
                }
                PiDecision::Compacted { messages } => {
                    self.messages.clone_from(messages);
                    self.last_input_tokens = 0;
                    self.last_est_tokens = 0;
                }
                PiDecision::Compacting { active_turn } => {
                    if self.compacting.is_some() {
                        return Err(FoldError::Rejected {
                            seq,
                            reason: "a Pi compaction opened twice".to_owned(),
                        });
                    }
                    self.compacting = Some(active_turn.clone());
                }
                PiDecision::TurnFinished { .. } => {
                    self.active_turn = None;
                    self.answered_calls.clear();
                }
                PiDecision::CacheState {
                    cache_one_hour,
                    cache_retention,
                    last_request_unix_ms,
                } => {
                    let resolved =
                        cache_retention.or_else(|| cache_one_hour.then_some(CacheRetention::Long));
                    self.cache_retention = resolved;
                    self.cache_one_hour = resolved == Some(CacheRetention::Long);
                    self.last_request_unix_ms = *last_request_unix_ms;
                }
                PiDecision::Settings { thinking } => {
                    self.thinking = Some(*thinking);
                }
            },
            Fact::ModelOut(out) => {
                if let Some(active_turn) = self.compacting.take() {
                    let compacted: PiCompacted =
                        serde_json::from_str(out.response.get()).map_err(|error| {
                            FoldError::Decode {
                                seq,
                                reason: format!("pi compacted history does not decode: {error}"),
                            }
                        })?;
                    self.messages = compacted.messages;
                    self.active_turn = active_turn;
                    self.answered_calls.clear();
                    self.last_input_tokens = 0;
                    self.last_est_tokens = 0;
                    return Ok(());
                }
                let response: PiModelResponse =
                    serde_json::from_str(out.response.get()).map_err(|error| {
                        FoldError::Decode {
                            seq,
                            reason: format!("pi model output does not decode: {error}"),
                        }
                    })?;
                let provider = response
                    .provider
                    .or_else(|| {
                        self.template
                            .as_ref()
                            .and_then(|template| template.provider)
                    })
                    .or_else(|| {
                        response
                            .reported_model
                            .as_deref()
                            .map(crate::types::ProviderKind::for_model)
                    });
                let reported_context = response.usage.context_tokens();
                let has_visible =
                    !response.text().trim().is_empty() || !response.tool_calls().is_empty();
                let has_reasoning =
                    provider.is_some_and(|p| {
                        crate::types::has_preservable_reasoning(&response.content, p)
                    }) || crate::types::has_preservable_reasoning(
                        &response.content,
                        crate::types::ProviderKind::Anthropic,
                    ) || crate::types::has_preservable_reasoning(
                        &response.content,
                        crate::types::ProviderKind::OpenAi,
                    ) || crate::types::has_preservable_reasoning(
                        &response.content,
                        crate::types::ProviderKind::Google,
                    );
                if !response.content.is_empty() && (has_visible || has_reasoning) {
                    self.messages.push(PiMessage::Assistant {
                        content: response.content,
                        model: response.reported_model,
                        provider,
                    });
                    self.answered_calls.clear();
                }
                if reported_context > 0 {
                    self.last_input_tokens = reported_context;
                    self.last_est_tokens = crate::types::estimate_messages_tokens(&self.messages);
                }
            }
            Fact::EffectResult(result) => {
                let value: Value = serde_json::from_str(result.output.get())
                    .unwrap_or_else(|_| Value::String(result.output.get().to_owned()));
                let tool_name = value
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .or(result.tool.as_deref())
                    .unwrap_or_default()
                    .to_owned();
                let content = value
                    .get("content")
                    .and_then(|c| serde_json::from_value::<Vec<PiContent>>(c.clone()).ok())
                    .unwrap_or_else(|| {
                        vec![PiContent::Text {
                            text: value.to_string(),
                        }]
                    });
                let is_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| result.status.as_deref() == Some("failed"));
                if self.answered_calls.insert(result.call_id.clone()) {
                    self.messages.push(PiMessage::ToolResult {
                        tool_call_id: result.call_id,
                        tool_name,
                        content,
                        is_error,
                    });
                }
            }
            Fact::Input(_) | Fact::Intent(_) | Fact::Decision(_) | Fact::Marker(_) => {}
        }
        Ok(())
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        serde_json::to_vec(&self.messages).map_err(|error| FoldError::Encode(error.to_string()))
    }
}
