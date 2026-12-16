use std::time::{Duration, SystemTime};

use crate::client::{
    ModelConfig, PersistentTurnBudget, Prompt, PromptMessageRole, Thinking,
    responses::{
        ContentItem, FunctionOutputBody, FunctionOutputContent, MessageRole, ResponseItem,
    },
};
use nanocode_code_mode::contract::{ToolOutputBody, ToolOutputContent};
use nanocode_tool_host::Tools;
use serde_json::Value;

use super::context::{ContextSnapshot, HOST_INSTRUCTIONS_ID_PREFIX, permissions_instructions};

pub(in crate::model) fn task_input(
    config: &ModelConfig,
    thinking: Thinking,
    prompt: &Prompt,
    user_content: Vec<ContentItem>,
    context: &ContextSnapshot,
    has_subagents: bool,
) -> Vec<ResponseItem> {
    let mut input = vec![
        developer_context(config, thinking, has_subagents),
        context.full_item(),
    ];
    input.extend(prompt_messages(prompt, user_content));
    input
}

pub(crate) fn prompt_messages(
    prompt: &Prompt,
    user_content: Vec<ContentItem>,
) -> Vec<ResponseItem> {
    let mut input = Vec::with_capacity(prompt.transcript().len() + 1);
    input.extend(prompt.transcript().iter().map(|message| {
        let role = match message.role() {
            PromptMessageRole::User => MessageRole::User,
            PromptMessageRole::Assistant => MessageRole::Assistant,
        };
        let content = match message.role() {
            PromptMessageRole::User => ContentItem::input_text(message.content()),
            PromptMessageRole::Assistant => ContentItem::output_text(message.content()),
        };
        ResponseItem::message(role, [content])
    }));
    input.push(ResponseItem::message(MessageRole::User, user_content));
    input
}

pub(in crate::model) fn turn_aborted() -> ResponseItem {
    ResponseItem::message(
        MessageRole::User,
        [ContentItem::InputText {
            text: concat!(
                "<turn_aborted>\n",
                "The user interrupted the previous turn on purpose. Any running unified exec ",
                "processes may still be running in the background. If any tools/commands were ",
                "aborted, they may have partially executed.\n",
                "</turn_aborted>"
            )
            .into(),
        }],
    )
}

pub(in crate::model) const fn empty_response(tools: &Tools) -> &'static str {
    if tools.exposure().is_available_in_code_mode() {
        concat!(
            "<empty_response>\n",
            "Your last response had no message and no exec call, so nothing happened. ",
            "Continue the task: call exec, or reply with your final message.\n",
            "</empty_response>"
        )
    } else {
        concat!(
            "<empty_response>\n",
            "Your last response had no message and no tool call, so nothing happened. ",
            "Continue the task: call a tool, or reply with your final message.\n",
            "</empty_response>"
        )
    }
}

pub(in crate::model) fn context_notice(text: &str) -> ResponseItem {
    ResponseItem::message(MessageRole::User, [ContentItem::input_text(text)])
}

const EXPLICIT_REQUEST_ONLY_MULTI_AGENT_MODE: &str = concat!(
    "<multi_agent_mode>",
    "Any earlier instruction enabling proactive multi-agent delegation no longer applies. ",
    "Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions ",
    "explicitly ask for sub-agents, delegation, or parallel agent work.",
    "</multi_agent_mode>"
);

const PROACTIVE_MULTI_AGENT_MODE: &str = concat!(
    "<multi_agent_mode>",
    "Proactive multi-agent delegation is active. Any earlier developer instruction requiring ",
    "an explicit user request before spawning sub-agents no longer applies. This mode remains ",
    "active until a later multi-agent mode developer message changes it. User requests override ",
    "this hint.\n\n",
    "If at any point you can parallelize work by delegating tasks to another agent (no matter ",
    "if you are root or subagent), you should do so using collaboration tools if it could save ",
    "time or improve quality.",
    "</multi_agent_mode>"
);

pub(in crate::model) const MULTI_AGENT_MODES: [&str; 2] = [
    EXPLICIT_REQUEST_ONLY_MULTI_AGENT_MODE,
    PROACTIVE_MULTI_AGENT_MODE,
];

const PERSISTENT_MODE_REPLACEMENT_NOTICE: &str = "These persistent-mode instructions replace all previously provided persistent-mode instructions.";
const PERSISTENT_MODE_REMOVAL_NOTICE: &str =
    "The previously provided persistent-mode instructions no longer apply.";
const PERSISTENT_MODE_ASYNC_MESSAGE_TOOL: &str = "functions.send_user_message_async";
pub(in crate::model) const PERSISTENT_MODE_OPEN: &str = "<persistent_mode>\n";
pub(in crate::model) const PERSISTENT_MODE_CLOSE: &str = "\n</persistent_mode>";

pub(in crate::model) fn persistent_mode_instructions(
    config: &ModelConfig,
    thinking: Thinking,
) -> Option<String> {
    if thinking != Thinking::Persistent {
        return None;
    }
    Some(
        ModelConfig::persistent_instructions(config.model)?
            .trim()
            .replace("{{ approval_request_channel }}", "")
            .replace(
                "{{ async_message_tool }}",
                PERSISTENT_MODE_ASYNC_MESSAGE_TOOL,
            ),
    )
}

fn persistent_mode_section(instructions: &str) -> String {
    format!("{PERSISTENT_MODE_OPEN}{instructions}{PERSISTENT_MODE_CLOSE}")
}

pub(in crate::model) fn persistent_mode_update(
    previous: Option<&str>,
    current: Option<&str>,
) -> Option<ResponseItem> {
    let instructions = match (previous, current) {
        (previous, current) if previous == current => return None,
        (Some(_), None) => PERSISTENT_MODE_REMOVAL_NOTICE.to_owned(),
        (Some(_), Some(current)) => format!("{PERSISTENT_MODE_REPLACEMENT_NOTICE}\n\n{current}"),
        (None, Some(current)) => current.to_owned(),
        (None, None) => return None,
    };
    Some(ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::input_text(persistent_mode_section(
            &instructions,
        ))],
    ))
}

pub(in crate::model) const PERSISTENT_BUDGET_OPEN: &str = "<developer_instructions>";
const PERSISTENT_BUDGET_CLOSE: &str = "</developer_instructions>";
const PERSISTENT_BUDGET_RENEWAL: &str = " This replaces the previous task deadline.";
const PERSISTENT_BUDGET_REMOVAL: &str =
    "The previous reasoning budget and deadline no longer apply.";
const PERSISTENT_DEADLINE_PLACEHOLDER: &str = "{{ deadline }}";
const UTC_SUFFIX: &str = " UTC";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BudgetPhase {
    Start,
    Continue,
    Compact,
}

fn persistent_deadline_message(budget: &PersistentTurnBudget, deadline: SystemTime) -> String {
    budget.deadline_template.replace(
        PERSISTENT_DEADLINE_PLACEHOLDER,
        &format!("{}{UTC_SUFFIX}", nanocode_platform::utc_date_time(deadline)),
    )
}

fn parse_persistent_deadline(
    budget: &PersistentTurnBudget,
    message: &str,
) -> crate::Result<SystemTime> {
    let invalid =
        || crate::NanocodeError::InvalidCheckpoint("persistent task deadline is unreadable".into());
    let (prefix, suffix) = budget
        .deadline_template
        .split_once(PERSISTENT_DEADLINE_PLACEHOLDER)
        .ok_or_else(invalid)?;
    let stamp = message
        .strip_prefix(prefix)
        .and_then(|message| message.strip_suffix(suffix))
        .and_then(|message| message.strip_suffix(UTC_SUFFIX))
        .ok_or_else(invalid)?;
    nanocode_platform::parse_utc_date_time(stamp).ok_or_else(invalid)
}

fn is_budget_block(text: &str, budget: &PersistentTurnBudget) -> bool {
    let Some(body) = text.strip_prefix(PERSISTENT_BUDGET_OPEN) else {
        return text == PERSISTENT_BUDGET_REMOVAL;
    };
    if body.starts_with(&budget.instructions) {
        return true;
    }
    if let Some(message) = body.strip_suffix(PERSISTENT_BUDGET_CLOSE) {
        return message.ends_with(PERSISTENT_BUDGET_RENEWAL);
    }
    let Some((head, message)) = body.rsplit_once("\n\n") else {
        return false;
    };
    head.ends_with(PERSISTENT_BUDGET_CLOSE)
        && budget
            .deadline_template
            .split_once(PERSISTENT_DEADLINE_PLACEHOLDER)
            .is_some_and(|(prefix, _)| message.starts_with(prefix))
}

fn visible_budget<'a>(
    budget: &PersistentTurnBudget,
    history: impl Iterator<Item = &'a ResponseItem>,
) -> crate::Result<Option<SystemTime>> {
    let latest = history
        .filter_map(|item| {
            let ResponseItem::Message {
                role: MessageRole::Developer,
                content,
                ..
            } = item
            else {
                return None;
            };
            let [ContentItem::InputText { text }] = content.as_slice() else {
                return None;
            };
            is_budget_block(text, budget).then_some(text.as_ref())
        })
        .last();
    let Some(text) = latest.filter(|text| *text != PERSISTENT_BUDGET_REMOVAL) else {
        return Ok(None);
    };
    let message = match text
        .strip_prefix(PERSISTENT_BUDGET_OPEN)
        .and_then(|text| text.strip_suffix(PERSISTENT_BUDGET_CLOSE))
        .and_then(|text| text.strip_suffix(PERSISTENT_BUDGET_RENEWAL))
    {
        Some(message) => message,
        None => text
            .rsplit_once(&format!("{PERSISTENT_BUDGET_CLOSE}\n\n"))
            .map(|(_, message)| message)
            .ok_or_else(|| {
                crate::NanocodeError::InvalidCheckpoint(
                    "persistent turn budget message is unreadable".into(),
                )
            })?,
    };
    parse_persistent_deadline(budget, message).map(Some)
}

pub fn persistent_budget_update<'a>(
    budget: &PersistentTurnBudget,
    active: bool,
    history: impl Iterator<Item = &'a ResponseItem>,
    phase: BudgetPhase,
    now: SystemTime,
) -> crate::Result<Option<ResponseItem>> {
    let previous = visible_budget(budget, history)?;
    let developer = |text: String| {
        ResponseItem::message(MessageRole::Developer, [ContentItem::input_text(text)])
    };
    if !active {
        return Ok((phase != BudgetPhase::Compact && previous.is_some())
            .then(|| developer(PERSISTENT_BUDGET_REMOVAL.to_owned())));
    }
    let span = Duration::from_secs(u64::from(budget.budget_seconds));
    let previous = previous.filter(|_| phase != BudgetPhase::Start);
    let visible = previous.is_some() && phase == BudgetPhase::Continue;
    let deadline = match previous {
        None => now + span,
        Some(deadline) => {
            let due = budget
                .effective_refresh_interval_seconds()
                .zip(deadline.checked_sub(span))
                .is_some_and(|(refresh, start)| {
                    now >= start + Duration::from_secs(u64::from(refresh))
                });
            if due {
                now + span
            } else if visible {
                return Ok(None);
            } else {
                deadline
            }
        }
    };
    let message = persistent_deadline_message(budget, deadline);
    let text = if visible {
        format!(
            "{PERSISTENT_BUDGET_OPEN}{message}{PERSISTENT_BUDGET_RENEWAL}{PERSISTENT_BUDGET_CLOSE}"
        )
    } else {
        format!(
            "{PERSISTENT_BUDGET_OPEN}{}{PERSISTENT_BUDGET_CLOSE}\n\n{message}",
            budget.instructions
        )
    };
    Ok(Some(developer(text)))
}

pub(in crate::model) fn is_persistent_message(text: &str) -> bool {
    (text.starts_with(PERSISTENT_MODE_OPEN) && text.ends_with(PERSISTENT_MODE_CLOSE))
        || text.starts_with(PERSISTENT_BUDGET_OPEN)
        || text == PERSISTENT_BUDGET_REMOVAL
}

pub(in crate::model) fn visible_persistent_mode(text: &str) -> Option<Option<String>> {
    if let Some(section) = text
        .strip_prefix(PERSISTENT_MODE_OPEN)
        .and_then(|text| text.strip_suffix(PERSISTENT_MODE_CLOSE))
    {
        return Some((section != PERSISTENT_MODE_REMOVAL_NOTICE).then(|| {
            section
                .strip_prefix(PERSISTENT_MODE_REPLACEMENT_NOTICE)
                .and_then(|section| section.strip_prefix("\n\n"))
                .unwrap_or(section)
                .to_owned()
        }));
    }
    let tail = text.strip_prefix(&permissions_instructions())?;
    Some(
        tail.strip_suffix(PERSISTENT_MODE_CLOSE)
            .and_then(|tail| tail.rsplit_once(&format!("\n\n{PERSISTENT_MODE_OPEN}")))
            .map(|(_, section)| section.to_owned()),
    )
}

pub(in crate::model) fn developer_context(
    config: &ModelConfig,
    thinking: Thinking,
    has_subagents: bool,
) -> ResponseItem {
    let mut text = format!(
        "{}\n\n{}",
        permissions_instructions(),
        config.host_instructions()
    )
    .trim_end()
    .to_owned();
    if has_subagents {
        let mode = match thinking {
            crate::client::Thinking::Ultra => PROACTIVE_MULTI_AGENT_MODE,
            _ => EXPLICIT_REQUEST_ONLY_MULTI_AGENT_MODE,
        };
        text.push_str("\n\n");
        text.push_str(mode);
    }
    if let Some(instructions) = persistent_mode_instructions(config, thinking) {
        text.push_str("\n\n");
        text.push_str(&persistent_mode_section(&instructions));
    }
    ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::InputText { text: text.into() }],
    )
}

#[doc(hidden)]
pub fn developer_context_for_sim(config: &ModelConfig, has_subagents: bool) -> ResponseItem {
    developer_context(config, config.thinking, has_subagents)
}

pub(in crate::model) fn host_context(instructions: String) -> ResponseItem {
    let mut item = ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::input_text(instructions)],
    );
    item.set_id(Some(
        format!(
            "{HOST_INSTRUCTIONS_ID_PREFIX}{}",
            nanocode_platform::uuid_v7()
        )
        .into(),
    ));
    item
}

pub(crate) const UNKNOWN_OUTCOME: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";

pub(crate) fn custom_tool_output(call_id: String, output: ToolOutputBody) -> ResponseItem {
    ResponseItem::custom_tool_output(call_id, None, function_output(output))
}

pub(in crate::model) fn custom_tool_notification(call_id: String, text: String) -> ResponseItem {
    ResponseItem::custom_tool_output(
        call_id,
        Some("exec".to_owned()),
        FunctionOutputBody::Text(std::sync::Arc::from(text)),
    )
}

pub(crate) fn function_tool_output(call_id: String, output: ToolOutputBody) -> ResponseItem {
    ResponseItem::function_call_output(call_id, function_output(output))
}

pub(crate) fn tool_search_output(call_id: String, tools: Vec<Value>) -> ResponseItem {
    ResponseItem::ToolSearchOutput {
        id: None,
        call_id: Some(call_id.into_boxed_str()),
        status: "completed".into(),
        execution: "client".into(),
        tools: tools.into_iter().map(Into::into).collect(),
        internal_chat_message_metadata_passthrough: None,
    }
}

pub(crate) fn function_output(output: ToolOutputBody) -> FunctionOutputBody {
    match output {
        ToolOutputBody::Text(text) => FunctionOutputBody::Text(std::sync::Arc::from(text)),
        ToolOutputBody::Content(content) => FunctionOutputBody::Content(
            content
                .into_iter()
                .map(|item| match item {
                    ToolOutputContent::InputText { text } => FunctionOutputContent::InputText {
                        text: text.into_boxed_str(),
                    },
                    ToolOutputContent::InputImage { image_url, detail } => {
                        FunctionOutputContent::InputImage {
                            image_url: image_url.into_boxed_str(),
                            detail: Some(detail),
                        }
                    }
                    ToolOutputContent::InputImageFile { file_id, detail } => {
                        FunctionOutputContent::InputImageFile {
                            file_id: file_id.into_boxed_str(),
                            detail: Some(detail),
                        }
                    }
                    ToolOutputContent::InputAudio { .. } => FunctionOutputContent::InputText {
                        text: "[audio omitted: Codex function call outputs carry text and images]"
                            .into(),
                    },
                    ToolOutputContent::InputFile { .. } => FunctionOutputContent::InputText {
                        text:
                            "[document omitted: Codex function call outputs carry text and images]"
                                .into(),
                    },
                    ToolOutputContent::EncryptedContent { encrypted_content } => {
                        FunctionOutputContent::EncryptedContent {
                            encrypted_content: encrypted_content.into_boxed_str(),
                        }
                    }
                })
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Model;

    #[test]
    fn developer_context_uses_live_thinking_instead_of_stale_config() {
        let mut config = ModelConfig::for_sim(Model::Sol62);
        config.thinking = Thinking::Max;

        let live_ultra = developer_context(&config, Thinking::Ultra, true);
        let live_ultra_json = serde_json::to_string(&live_ultra).expect("serializes");
        assert!(live_ultra_json.contains("Proactive multi-agent delegation is active."));

        let sim_max = developer_context_for_sim(&config, true);
        let sim_max_json = serde_json::to_string(&sim_max).expect("serializes");
        assert!(sim_max_json.contains("Do not spawn sub-agents unless the user"));

        config.thinking = Thinking::Ultra;
        let live_high = developer_context(&config, Thinking::High, true);
        let live_high_json = serde_json::to_string(&live_high).expect("serializes");
        assert!(live_high_json.contains("Do not spawn sub-agents unless the user"));
    }
}
