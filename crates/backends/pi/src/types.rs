use nanocode_agent_core::{CostStatus, EstimatedUsdCost, ReportedTurnUsage, Thinking, TurnUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    Google,
}

impl ProviderKind {
    #[must_use]
    pub fn for_model(model: &str) -> Self {
        let lower = model.trim().to_ascii_lowercase();
        if lower.starts_with("claude")
            || lower.contains("/claude")
            || lower.starts_with("anthropic/")
            || lower.starts_with("opus-")
            || lower.starts_with("sonnet-")
            || lower.starts_with("haiku-")
            || lower.starts_with("fable-")
        {
            Self::Anthropic
        } else if lower.starts_with("gemini")
            || lower.contains("/gemini")
            || lower.starts_with("google/")
            || lower.starts_with("gemma")
            || lower.contains("/gemma")
        {
            Self::Google
        } else {
            Self::OpenAi
        }
    }

    #[must_use]
    pub const fn transport_label(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic_sse",
            Self::OpenAi => "openai_responses_sse",
            Self::Google => "google_generative_ai_sse",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PiContent {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data: String,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: String,
    },
    ReasoningItem {
        item: Value,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    GoogleThoughtSignature {
        signature: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum PiMessage {
    User {
        content: Vec<PiContent>,
    },
    Assistant {
        content: Vec<PiContent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderKind>,
    },
    ToolResult {
        tool_call_id: String,
        tool_name: String,
        content: Vec<PiContent>,
        is_error: bool,
    },
}

impl PiMessage {
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::User {
            content: vec![PiContent::Text { text: text.into() }],
        }
    }

    #[must_use]
    pub fn assistant_text(&self) -> String {
        match self {
            Self::Assistant { content, .. } => content
                .iter()
                .filter_map(|block| match block {
                    PiContent::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    #[must_use]
    pub fn tool_calls(&self) -> Vec<PiToolCall> {
        match self {
            Self::Assistant { content, .. } => content
                .iter()
                .filter_map(|block| match block {
                    PiContent::ToolCall {
                        id,
                        name,
                        arguments,
                    } => Some(PiToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    }),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PiToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
}

impl PiUsage {
    pub const fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_write_input_tokens = self
            .cache_write_input_tokens
            .saturating_add(other.cache_write_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
    }

    #[must_use]
    pub const fn context_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_write_input_tokens)
            .saturating_add(self.output_tokens)
    }

    #[must_use]
    pub fn to_turn_usage(&self, estimated_cost: Option<EstimatedUsdCost>) -> TurnUsage {
        let cost_status = if estimated_cost.is_some() {
            CostStatus::EstimatedFromUsage
        } else {
            CostStatus::UsageNotReported
        };
        TurnUsage::from_reported(ReportedTurnUsage {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_input_tokens,
            cache_write_input_tokens: self.cache_write_input_tokens,
            output_tokens: self.output_tokens,
            reasoning_output_tokens: self.reasoning_output_tokens,
            total_tokens: self
                .input_tokens
                .saturating_add(self.cached_input_tokens)
                .saturating_add(self.cache_write_input_tokens)
                .saturating_add(self.output_tokens),
            estimated_cost,
            cost_status,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PiModelResponse {
    pub content: Vec<PiContent>,
    pub usage: PiUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
}

impl PiModelResponse {
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                PiContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    #[must_use]
    pub fn tool_calls(&self) -> Vec<PiToolCall> {
        self.content
            .iter()
            .filter_map(|block| match block {
                PiContent::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some(PiToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                }),
                _ => None,
            })
            .collect()
    }
}

#[must_use]
pub fn default_context_window(model: &str) -> u64 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("gemini-4") || lower.contains("gemini-3") || lower.contains("gemini-2.5") {
        1_048_576
    } else if lower.contains("claude")
        || lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("fable")
    {
        1_000_000
    } else if lower.contains("gpt-6") || lower.contains("gpt-5") {
        500_000
    } else {
        200_000
    }
}

#[must_use]
pub fn default_max_output_tokens(model: &str) -> u32 {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude-opus-5")
        || lower.contains("claude-sonnet-5")
        || lower.contains("claude-fable-5")
        || lower.contains("fable-5")
        || lower.contains("claude-mythos-5")
        || lower.contains("claude-opus-4-6")
        || lower.contains("claude-sonnet-4-6")
        || lower.contains("gpt-6")
    {
        128_000
    } else if lower.contains("gemini-4")
        || lower.contains("gemini-3")
        || lower.contains("gemini-2.5")
    {
        65_536
    } else {
        32_000
    }
}

#[must_use]
pub fn default_thinking_for_model(model: &str) -> Thinking {
    let lower = model.trim().to_ascii_lowercase();
    if lower.contains("haiku-4-5") || lower.contains("haiku-4.5") {
        Thinking::None
    } else if lower.contains("opus-5-5")
        || lower.contains("opus-5.5")
        || lower.contains("sonnet-5-5")
        || lower.contains("sonnet-5.5")
        || lower.contains("fable-5-2")
        || lower.contains("fable-5.2")
        || lower.contains("haiku-5-5")
        || lower.contains("haiku-5.5")
        || lower.contains("gemini-4-carbon")
        || lower.contains("gemini-4-argon")
    {
        Thinking::Medium
    } else if lower.contains("fable-5")
        || lower.contains("mythos-5")
        || lower.contains("sonnet-5")
        || lower.contains("opus-4-6")
        || lower.contains("sonnet-4-6")
        || lower.contains("opus-4-7")
        || lower.contains("gemini-4")
        || lower.contains("gemini-3")
    {
        Thinking::High
    } else {
        Thinking::Medium
    }
}

#[must_use]
pub fn has_preservable_reasoning(content: &[PiContent], provider: ProviderKind) -> bool {
    content.iter().any(|block| match (provider, block) {
        (ProviderKind::OpenAi, PiContent::ReasoningItem { item }) => !item.is_null(),
        (ProviderKind::Anthropic, PiContent::Thinking { signature, .. }) => {
            signature.as_deref().is_some_and(|s| !s.is_empty())
        }
        (ProviderKind::Anthropic, PiContent::RedactedThinking { data }) => !data.is_empty(),
        (ProviderKind::Google, PiContent::Thinking { signature, .. }) => {
            signature.as_deref().is_some_and(|s| !s.is_empty())
        }
        (ProviderKind::Google, PiContent::GoogleThoughtSignature { signature, .. }) => {
            !signature.is_empty()
        }
        _ => false,
    })
}

#[must_use]
pub fn estimate_messages_tokens(messages: &[PiMessage]) -> u64 {
    let mut chars = 0usize;
    for msg in messages {
        match msg {
            PiMessage::User { content } | PiMessage::Assistant { content, .. } => {
                for block in content {
                    chars += estimate_block_chars(block);
                }
            }
            PiMessage::ToolResult { content, .. } => {
                for block in content {
                    chars += estimate_block_chars(block);
                }
            }
        }
    }
    u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX)
}

pub const UNPARSED_TOOL_ARGUMENTS_KEY: &str = "__piUnparsedToolArguments";

#[must_use]
pub fn unparsed_tool_arguments(raw: &str, error: &str) -> Value {
    let preview: String = raw.chars().take(512).collect();
    serde_json::json!({
        UNPARSED_TOOL_ARGUMENTS_KEY: {
            "error": error,
            "raw": preview,
            "len": raw.len(),
        }
    })
}

#[must_use]
pub fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut sorted = serde_json::Map::with_capacity(entries.len());
            for (key, val) in entries {
                sorted.insert(key, canonicalize_json(val));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_json).collect()),
        other => other,
    }
}

fn estimate_block_chars(block: &PiContent) -> usize {
    match block {
        PiContent::Text { text } => text.len(),
        PiContent::Image { .. } => 4800,
        PiContent::Thinking { thinking, .. } => thinking.len(),
        PiContent::RedactedThinking { data } => data.len() / 4,
        PiContent::ReasoningItem { .. } => 512,
        PiContent::ToolCall {
            name, arguments, ..
        } => name.len() + arguments.to_string().len(),
        PiContent::GoogleThoughtSignature { .. } => 0,
    }
}

pub(crate) fn delta_payload(model_call_index: u32, text: &str) -> Value {
    serde_json::json!({ "model_call_index": model_call_index, "text": text, "delta": text })
}
