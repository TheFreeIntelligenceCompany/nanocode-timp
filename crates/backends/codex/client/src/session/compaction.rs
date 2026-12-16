use std::collections::BTreeSet;
use std::{
    collections::{HashMap, VecDeque},
    sync::LazyLock,
};

use nanocode_sync::Swap;

use crate::client::{
    ContentItem, FunctionOutputBody, FunctionOutputContent, ImageDetail, ResponseItem,
    responses::ResponseHistory,
};
use nanocode_digest::Sha256;

use super::context::is_contextual_user_message;

#[path = "compaction_estimate.rs"]
mod estimate;
#[path = "compaction_images.rs"]
mod images;

const RETAINED_MESSAGE_TOKEN_BUDGET: usize = 64_000;
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;
const MAX_RETAINED_AGENT_MESSAGE_TOKENS: u64 = 10_000;
const APPROX_BYTES_PER_TOKEN: usize = 4;
const RESIZED_IMAGE_BYTES_ESTIMATE: usize = 7_373;
const ORIGINAL_IMAGE_PATCH_SIZE: u32 = 32;
const ORIGINAL_IMAGE_MAX_PATCHES: usize = 10_000;
const ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE: usize = 32;
pub const CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE: &str =
    "Output exceeded the available model context and was truncated";
pub const SUMMARIZATION_PROMPT: &str = concat!(
    "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a structured handoff summary ",
    "for another LLM that will resume the task.\n\n",
    "Use this EXACT format:\n\n",
    "## Goal\n",
    "[What the task is trying to accomplish, including all explicit deliverables.]\n\n",
    "## Constraints & Preferences\n",
    "- [Any constraints, preferences, or requirements]\n",
    "- [Or \"(none)\" if none]\n\n",
    "## Progress\n",
    "### Done\n",
    "- [x] [Completed tasks/changes]\n\n",
    "### In Progress\n",
    "- [ ] [Current work]\n\n",
    "### Blocked\n",
    "- [Issues preventing progress, if any]\n\n",
    "## Key Decisions\n",
    "- **[Decision]**: [Brief rationale]\n\n",
    "## Next Steps\n",
    "1. [Ordered list of what should happen next]\n\n",
    "## Critical Context\n",
    "- [Exact file paths, commands run, failing test names, and verbatim error messages]\n",
    "- [Or \"(none)\" if none]\n\n",
    "Keep each section concise and factual. Preserve exact file paths, commands run, ",
    "failing test names, function names, and verbatim error messages.\n",
);
pub const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

#[derive(Clone, Default)]
struct OriginalImageEstimateCache {
    entries: HashMap<[u8; 32], Option<usize>>,
    order: VecDeque<[u8; 32]>,
}

impl OriginalImageEstimateCache {
    fn remember(&mut self, key: [u8; 32], value: Option<usize>) {
        if self.entries.contains_key(&key) {
            self.order.retain(|candidate| candidate != &key);
        }
        self.entries.insert(key, value);
        self.order.push_back(key);
        while self.entries.len() > ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

static ORIGINAL_IMAGE_ESTIMATE_CACHE: LazyLock<Swap<OriginalImageEstimateCache>> =
    LazyLock::new(Swap::default);

#[must_use]
pub fn auto_compact_token_limit(model: &str, context_window_tokens: u64) -> Option<u64> {
    remote_compaction(model).then(|| context_window_compact_token_limit(context_window_tokens))
}

#[must_use]
pub fn remote_compaction(model: &str) -> bool {
    matches!(
        model,
        "gpt-6.3-astra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6-astra"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-luna"
            | "gpt-daybreak-blue-latest"
    )
}

#[must_use]
pub const fn context_window_compact_token_limit(context_window_tokens: u64) -> u64 {
    context_window_tokens.saturating_mul(9) / 10
}

#[must_use]
pub fn default_auto_compact_token_limit(_model: &str, context_window_tokens: u64) -> u64 {
    context_window_compact_token_limit(context_window_tokens)
}

#[must_use]
pub const fn trigger() -> ResponseItem {
    ResponseItem::compaction_trigger()
}

#[must_use]
pub fn local_trigger() -> ResponseItem {
    user_text(SUMMARIZATION_PROMPT.into())
}

#[must_use]
pub fn trigger_for(model: &str) -> ResponseItem {
    if remote_compaction(model) {
        trigger()
    } else {
        local_trigger()
    }
}

#[must_use]
pub fn summary_message(summary: &str) -> ResponseItem {
    let body = if summary.is_empty() {
        "(no summary available)"
    } else {
        summary
    };
    user_text(format!("{SUMMARY_PREFIX}\n{body}"))
}

#[must_use]
pub fn is_summary_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role: crate::client::MessageRole::User, content, .. }
        if matches!(content.as_slice(), [ContentItem::InputText { text }]
            if text.strip_prefix(SUMMARY_PREFIX).is_some_and(|rest| rest.starts_with('\n'))))
}

pub(crate) fn remove_first_item(items: &mut Vec<ResponseItem>) {
    if items.is_empty() {
        return;
    }
    let anchor_len = anchor_prefix_len(items);
    let remove_index = if anchor_len < items.len() {
        anchor_len
    } else {
        0
    };
    let removed = items.remove(remove_index);
    if let Some(call_id) = paired_call_id(&removed) {
        items.retain(|item| paired_call_id(item) != Some(call_id));
    }
}

fn anchor_prefix_len(items: &[ResponseItem]) -> usize {
    let mut seen_task_user = false;
    let mut count = 0;
    for item in items {
        match item {
            ResponseItem::Message {
                role: crate::client::MessageRole::Developer,
                ..
            } => count += 1,
            ResponseItem::Message {
                role: crate::client::MessageRole::User,
                ..
            } => {
                if is_contextual_user_message(item) {
                    count += 1;
                } else if !seen_task_user {
                    seen_task_user = true;
                    count += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    count
}

fn paired_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        } => Some(call_id),
        _ => None,
    }
}

fn user_text(text: String) -> ResponseItem {
    ResponseItem::message(
        crate::client::MessageRole::User,
        [ContentItem::InputText {
            text: text.into_boxed_str(),
        }],
    )
}

pub fn trim_tool_outputs_to_fit_context_window(
    history: &mut ResponseHistory,
    request_prefix: &[ResponseItem],
    context_window_tokens: u64,
) -> usize {
    let usable_context_tokens = context_window_tokens.saturating_mul(95) / 100;
    let mut estimated_tokens = request_prefix
        .iter()
        .chain(history.iter())
        .map(|item| u128::from(estimate_item_tokens(item)))
        .sum::<u128>();
    let mut rewritten_outputs = Vec::new();
    let mut consumed = 0;
    for (item, notice) in history_item_groups(history.iter()).rev() {
        if estimated_tokens <= u128::from(usable_context_tokens) {
            break;
        }
        let Some(rewritten) = rewritten_tool_output(item) else {
            break;
        };
        let tokens_before = u128::from(estimate_item_tokens(item))
            + notice.map_or(0, |notice| u128::from(estimate_item_tokens(notice)));
        estimated_tokens = estimated_tokens
            .saturating_sub(tokens_before)
            .saturating_add(u128::from(estimate_item_tokens(&rewritten)));
        consumed += 1 + usize::from(notice.is_some());
        rewritten_outputs.push(rewritten);
    }
    let rewritten_count = rewritten_outputs.len();
    if rewritten_count > 0 {
        rewritten_outputs.reverse();
        history.replace_suffix(history.len() - consumed, rewritten_outputs);
    }
    rewritten_count
}

fn history_item_groups<T: std::borrow::Borrow<ResponseItem>>(
    items: impl IntoIterator<Item = T>,
) -> impl DoubleEndedIterator<Item = (T, Option<T>)> {
    let mut items = items.into_iter().peekable();
    let mut groups = Vec::new();
    while let Some(source) = items.next() {
        let notice = items.next_if(|item| is_image_resize_notice(item.borrow()));
        groups.push((source, notice));
    }
    groups.into_iter()
}

fn is_image_resize_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role: crate::client::MessageRole::Developer, content, .. }
        if matches!(content.as_slice(), [ContentItem::InputText { text }]
            if text.trim().starts_with("<image_resize_notice>")
                && text.trim().ends_with("</image_resize_notice>")))
}

fn rewritten_tool_output(item: &ResponseItem) -> Option<ResponseItem> {
    let output = FunctionOutputBody::Text(CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE.into());
    match item {
        ResponseItem::FunctionCallOutput {
            id,
            call_id,
            caller,
            status,
            created_by,
            internal_chat_message_metadata_passthrough,
            ..
        } => Some(ResponseItem::FunctionCallOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            output,
            caller: caller.clone(),
            status: *status,
            created_by: created_by.clone(),
            internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough
                .clone(),
        }),
        ResponseItem::CustomToolCallOutput {
            id,
            call_id,
            name,
            caller,
            status,
            created_by,
            internal_chat_message_metadata_passthrough,
            ..
        } => Some(ResponseItem::CustomToolCallOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            output,
            caller: caller.clone(),
            status: *status,
            created_by: created_by.clone(),
            internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough
                .clone(),
        }),
        ResponseItem::ToolSearchOutput {
            id,
            call_id,
            status,
            execution,
            internal_chat_message_metadata_passthrough,
            ..
        } => Some(ResponseItem::ToolSearchOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            status: status.clone(),
            execution: execution.clone(),
            tools: Vec::new(),
            internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough
                .clone(),
        }),
        _ => None,
    }
}

#[must_use]
pub fn install_history(
    history: &[ResponseItem],
    initial_context: &[ResponseItem],
    compaction: ResponseItem,
) -> Vec<ResponseItem> {
    install_history_with_provenance(history, initial_context, compaction, &BTreeSet::new())
}

#[must_use]
pub fn install_history_with_provenance(
    history: &[ResponseItem],
    initial_context: &[ResponseItem],
    compaction: ResponseItem,
    client_authored: &BTreeSet<String>,
) -> Vec<ResponseItem> {
    let retained = retained_item_groups(history.iter(), client_authored)
        .filter(|(item, _)| {
            (item.is_user_message()
                && !is_contextual_user_message(item)
                && !is_summary_message(item))
                || is_client_developer_message(item, client_authored)
                || is_retained_agent_message(item)
        })
        .flat_map(|(source, notice)| std::iter::once(source).chain(notice))
        .cloned()
        .collect();
    let local = is_summary_message(&compaction);
    let budget = if local {
        COMPACT_USER_MESSAGE_MAX_TOKENS
    } else {
        RETAINED_MESSAGE_TOKEN_BUDGET
    };
    let retained = if local {
        strip_local_retained_media(retained, client_authored)
    } else {
        retained
    };
    let mut installed =
        truncate_retained_messages_with_provenance(retained, budget, client_authored);

    let insertion_index = installed
        .iter()
        .rposition(|item| item.is_user_message() || is_retained_agent_message(item))
        .unwrap_or(installed.len());
    installed.splice(
        insertion_index..insertion_index,
        initial_context.iter().cloned(),
    );
    installed.push(compaction);
    installed
}

fn is_retained_agent_message(item: &ResponseItem) -> bool {
    let ResponseItem::AgentMessage {
        author,
        recipient,
        content,
        ..
    } = item
    else {
        return false;
    };
    let first_text = match content.first() {
        Some(crate::client::responses::AgentMessageContent::InputText { text }) => text.as_ref(),
        _ => "",
    };
    let descendant_progress = author
        .strip_prefix(recipient.as_ref())
        .is_some_and(|suffix| suffix.starts_with('/'))
        && (first_text.starts_with("Message Type: MESSAGE\n")
            || first_text.starts_with("Message Type: CHANNEL_POST\n"));
    !descendant_progress
        && !first_text.starts_with("Message Type: FINAL_ANSWER\n")
        && estimate_item_tokens(item) <= MAX_RETAINED_AGENT_MESSAGE_TOKENS
}

fn is_client_developer_message(item: &ResponseItem, client_authored: &BTreeSet<String>) -> bool {
    matches!(
        item,
        ResponseItem::Message {
            role: crate::client::MessageRole::Developer,
            ..
        }
    ) && item
        .id()
        .is_some_and(|id| client_authored.contains(id.as_str()))
}

fn retained_item_groups<T: std::borrow::Borrow<ResponseItem>>(
    items: impl IntoIterator<Item = T>,
    client_authored: &BTreeSet<String>,
) -> impl DoubleEndedIterator<Item = (T, Option<T>)> {
    history_item_groups(items)
        .flat_map(|(source, mut notice)| {
            let independent =
                notice.take_if(|item| is_client_developer_message(item.borrow(), client_authored));
            std::iter::once((source, notice)).chain(independent.map(|item| (item, None)))
        })
        .collect::<Vec<_>>()
        .into_iter()
}

fn truncate_retained_messages_with_provenance(
    items: Vec<ResponseItem>,
    max_tokens: usize,
    client_authored: &BTreeSet<String>,
) -> Vec<ResponseItem> {
    let mut remaining = max_tokens;
    let mut retained = Vec::with_capacity(items.len());
    for (item, notice) in retained_item_groups(items, client_authored).rev() {
        if remaining == 0 {
            continue;
        }
        let notice_tokens = notice
            .as_ref()
            .map_or(0, |item| message_text_token_count(item).max(1));
        let available = remaining.saturating_sub(notice_tokens);
        let developer = is_client_developer_message(&item, client_authored);
        let content_tokens = if developer {
            message_text_token_count(&item)
        } else {
            images::message_content_token_count(&item)
        };
        let tokens = if developer {
            usize::try_from(estimate_item_tokens(&item)).unwrap_or(usize::MAX)
        } else {
            content_tokens.max(1)
        };
        if tokens.saturating_add(notice_tokens) <= remaining {
            if let Some(notice) = notice {
                retained.push(notice);
            }
            retained.push(item);
            remaining = remaining
                .saturating_sub(tokens)
                .saturating_sub(notice_tokens);
            continue;
        }
        let content_budget = if developer {
            available.saturating_sub(tokens.saturating_sub(content_tokens))
        } else {
            available
        };
        let has_images = !developer
            && matches!(&item, ResponseItem::Message { content, .. }
            if content.iter().any(|part| matches!(part, ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. })));

        if has_images {
            remaining = 0;
        }
        if available == 0 {
            continue;
        }
        let truncated = if has_images {
            images::truncate_message(item, content_budget)
        } else {
            truncate_message_text(item, content_budget)
        };
        remaining = 0;
        let Some(mut item) = truncated else {
            continue;
        };
        if developer {
            let item_tokens = usize::try_from(estimate_item_tokens(&item)).unwrap_or(usize::MAX);
            if item_tokens > available {
                let adjusted = content_budget
                    .saturating_sub(item_tokens - available)
                    .saturating_sub(1);
                let Some(corrected) = truncate_message_text(item, adjusted) else {
                    continue;
                };
                if usize::try_from(estimate_item_tokens(&corrected)).unwrap_or(usize::MAX)
                    > available
                {
                    continue;
                }
                item = corrected;
            }
        }
        if let Some(notice) = notice {
            retained.push(notice);
        }
        retained.push(item);
        remaining = 0;
    }
    retained.reverse();
    retained
}

fn message_text_token_count(item: &ResponseItem) -> usize {
    let ResponseItem::Message { content, .. } = item else {
        return usize::try_from(estimate_item_tokens(item)).unwrap_or(usize::MAX);
    };
    content
        .iter()
        .filter_map(content_text)
        .map(|text| approx_tokens(text.len()))
        .sum()
}

fn content_text(content: &ContentItem) -> Option<&str> {
    match content {
        ContentItem::InputText { text }
        | ContentItem::OutputText { text, .. }
        | ContentItem::Refusal { refusal: text } => Some(text),
        ContentItem::InputImage { .. }
        | ContentItem::InputImageFile { .. }
        | ContentItem::InputAudio { .. } => None,
    }
}

fn strip_local_retained_media(
    retained: Vec<ResponseItem>,
    client_authored: &BTreeSet<String>,
) -> Vec<ResponseItem> {
    retained
        .into_iter()
        .filter(|item| !is_image_resize_notice(item))
        .map(|mut item| {
            if !is_client_developer_message(&item, client_authored)
                && let ResponseItem::Message {
                    ref mut content, ..
                } = item
            {
                content.retain(|part| matches!(part, ContentItem::InputText { .. }));
                if content.is_empty() {
                    content.push(ContentItem::InputText {
                        text: Box::from(""),
                    });
                }
            }
            item
        })
        .collect()
}

fn truncate_message_text(mut item: ResponseItem, max_tokens: usize) -> Option<ResponseItem> {
    let ResponseItem::Message { content, .. } = &mut item else {
        return None;
    };
    let mut remaining = max_tokens;
    let mut truncated = Vec::with_capacity(content.len());
    for mut content_item in std::mem::take(content) {
        match &mut content_item {
            ContentItem::InputText { text }
            | ContentItem::OutputText { text, .. }
            | ContentItem::Refusal { refusal: text } => {
                if remaining == 0 {
                    continue;
                }
                let tokens = approx_tokens(text.len());
                if tokens <= remaining {
                    remaining = remaining.saturating_sub(tokens);
                } else {
                    *text = truncate_middle_with_token_budget(text, remaining).into_boxed_str();
                    remaining = 0;
                }
                if !text.is_empty() {
                    truncated.push(content_item);
                }
            }
            ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. } => {
                truncated.push(content_item);
            }
            ContentItem::InputAudio { audio_url } => {
                let tokens = approx_tokens(estimate::audio_bytes(audio_url));
                if tokens <= remaining {
                    remaining = remaining.saturating_sub(tokens);
                    truncated.push(content_item);
                }
            }
        }
    }
    if truncated.is_empty() {
        return None;
    }
    *content = truncated;
    Some(item)
}

#[must_use]
pub fn truncate_middle_with_token_budget(text: &str, max_tokens: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let max_bytes = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if max_tokens > 0 && text.len() <= max_bytes {
        return text.to_owned();
    }
    let widest = truncation_marker(approx_tokens(text.len()));
    if max_bytes <= widest.len() {
        return widest;
    }
    let kept = max_bytes - widest.len();
    let left_budget = kept.saturating_mul(3) / 10;
    let right_budget = kept - left_budget;
    let prefix_end = text.floor_char_boundary(left_budget);
    let suffix_start = text
        .ceil_char_boundary(text.len().saturating_sub(right_budget))
        .max(prefix_end);
    format!(
        "{}{}{}",
        &text[..prefix_end],
        truncation_marker(approx_tokens(suffix_start - prefix_end)),
        &text[suffix_start..]
    )
}

fn truncation_marker(removed_tokens: usize) -> String {
    format!("…{removed_tokens} tokens truncated…")
}

#[must_use]
pub fn estimate_item_tokens(item: &ResponseItem) -> u64 {
    u64::try_from(approx_tokens(estimate::model_visible_len(item))).unwrap_or(u64::MAX)
}

fn base64_image_payload(image_url: &str) -> Option<&str> {
    if !image_url
        .get(.."data:".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    let (metadata, payload) = image_url.split_once(',')?;
    let mut metadata = metadata["data:".len()..].split(';');
    let mime = metadata.next().unwrap_or_default();
    let base64 = metadata.any(|part| part.eq_ignore_ascii_case("base64"));
    (mime
        .get(.."image/".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
        && base64)
        .then_some(payload)
}

fn original_image_bytes_estimate(image_url: &str) -> Option<usize> {
    let key = Sha256::digest(image_url.as_bytes());
    let estimate = || {
        let payload = base64_image_payload(image_url)?;
        let bytes = nanocode_sys::base64::STANDARD.decode(payload).ok()?;

        let (width, height) = nanocode_image::dimensions(&bytes)?;
        let patches_wide = width.div_ceil(ORIGINAL_IMAGE_PATCH_SIZE);
        let patches_high = height.div_ceil(ORIGINAL_IMAGE_PATCH_SIZE);
        let patches = usize::try_from(u64::from(patches_wide) * u64::from(patches_high))
            .unwrap_or(usize::MAX)
            .min(ORIGINAL_IMAGE_MAX_PATCHES);
        Some(patches.saturating_mul(APPROX_BYTES_PER_TOKEN))
    };
    let value = match ORIGINAL_IMAGE_ESTIMATE_CACHE.load().entries.get(&key) {
        Some(value) => *value,
        None => estimate(),
    };
    ORIGINAL_IMAGE_ESTIMATE_CACHE.rcu(|cache| {
        let mut cache = OriginalImageEstimateCache::clone(cache);
        cache.remember(key, value);
        cache
    });
    value
}

const fn approx_tokens(bytes: usize) -> usize {
    bytes.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::MessageRole;

    fn msg(role: MessageRole, text: &str) -> ResponseItem {
        let part = match role {
            MessageRole::Assistant => ContentItem::output_text(text),
            _ => ContentItem::input_text(text),
        };
        ResponseItem::message(role, [part])
    }

    fn json_vec(items: &[ResponseItem]) -> Vec<serde_json::Value> {
        items
            .iter()
            .map(|item| serde_json::to_value(item).expect("serializes"))
            .collect()
    }

    #[test]
    fn remove_first_item_preserves_leading_anchors_and_drops_paired_tool_calls() {
        let dev = msg(MessageRole::Developer, "developer instructions");
        let env = msg(
            MessageRole::User,
            "<environment_context>\ncwd=/tmp\n</environment_context>",
        );
        let task = msg(MessageRole::User, "fix the bug");
        let assistant = msg(MessageRole::Assistant, "investigating");
        let call: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "exec_command",
            "arguments": "{}"
        }))
        .expect("function_call deserializes");
        let output = ResponseItem::function_call_output(
            "call_1".to_owned(),
            FunctionOutputBody::Text("ok".into()),
        );
        let followup = msg(MessageRole::User, "next step");
        let final_assistant = msg(MessageRole::Assistant, "done");

        let mut history = vec![
            dev.clone(),
            env.clone(),
            task.clone(),
            assistant,
            call,
            output,
            followup.clone(),
            final_assistant.clone(),
        ];

        remove_first_item(&mut history);
        assert_eq!(history.len(), 7);
        assert_eq!(
            json_vec(&history[..3]),
            json_vec(&[dev.clone(), env.clone(), task.clone()])
        );
        assert!(matches!(history[3], ResponseItem::FunctionCall { .. }));

        remove_first_item(&mut history);
        assert_eq!(
            json_vec(&history),
            json_vec(&[
                dev.clone(),
                env.clone(),
                task.clone(),
                followup,
                final_assistant.clone(),
            ])
        );

        remove_first_item(&mut history);
        assert_eq!(
            json_vec(&history),
            json_vec(&[dev.clone(), env.clone(), task.clone(), final_assistant])
        );

        remove_first_item(&mut history);
        assert_eq!(
            json_vec(&history),
            json_vec(&[dev, env.clone(), task.clone()])
        );

        remove_first_item(&mut history);
        assert_eq!(json_vec(&history), json_vec(&[env, task]));
    }

    #[test]
    fn remove_first_item_falls_back_to_index_zero_when_only_anchors_remain() {
        let dev = msg(MessageRole::Developer, "developer instructions");
        let task = msg(MessageRole::User, "only task");
        let mut history = vec![dev, task.clone()];

        remove_first_item(&mut history);
        assert_eq!(json_vec(&history), json_vec(&[task]));

        remove_first_item(&mut history);
        assert!(history.is_empty());
    }

    #[test]
    fn refusal_contributes_to_model_visible_len_and_session_output_text() {
        let refusal = ResponseItem::message(
            MessageRole::Assistant,
            [ContentItem::refusal("refused response")],
        );
        assert_eq!(
            estimate::model_visible_len(&refusal),
            "refused response".len()
        );
        assert_eq!(
            super::super::response::output_text(&[refusal]),
            "refused response"
        );
    }

    #[test]
    fn summarization_prompt_has_structured_handoff_sections() {
        for section in [
            "## Goal",
            "## Constraints & Preferences",
            "## Progress",
            "### Done",
            "### In Progress",
            "### Blocked",
            "## Key Decisions",
            "## Next Steps",
            "## Critical Context",
        ] {
            assert!(
                SUMMARIZATION_PROMPT.contains(section),
                "missing section {section}"
            );
        }
    }

    #[test]
    fn truncate_middle_with_token_budget_uses_30_70_tail_bias() {
        let head = "H".repeat(1_000);
        let tail = "T".repeat(1_000);
        let input = format!("{head}{tail}");
        let truncated = truncate_middle_with_token_budget(&input, 100);
        let marker_start = truncated.find('…').expect("truncation marker present");
        let marker_end = truncated.rfind('…').expect("closing ellipsis present") + '…'.len_utf8();
        let kept_head = &truncated[..marker_start];
        let kept_tail = &truncated[marker_end..];
        assert!(kept_head.bytes().all(|byte| byte == b'H'));
        assert!(kept_tail.bytes().all(|byte| byte == b'T'));
        assert!(kept_tail.len() > kept_head.len() * 2);
        assert!(truncated.len() <= 100 * APPROX_BYTES_PER_TOKEN);
    }

    #[test]
    fn default_auto_compact_token_limit_matches_upstream_window() {
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            assert_eq!(
                default_auto_compact_token_limit(model, 1_000_000),
                900_000,
                "{model} default 1M window should auto-compact at 1M * 0.9 = 900k"
            );
            assert_eq!(
                default_auto_compact_token_limit(model, 200_000),
                180_000,
                "{model} 200k window keeps 90% threshold"
            );
        }
        assert_eq!(
            default_auto_compact_token_limit("gpt-6.2-sol", 500_000),
            450_000,
            "non-Anthropic models preserve full context_window * 0.9"
        );
    }

    #[test]
    fn local_compaction_strips_media_and_uses_empty_summary_fallback() {
        let empty = summary_message("");
        assert!(is_summary_message(&empty));
        let ResponseItem::Message { content, .. } = &empty else {
            panic!("summary_message produces a user message");
        };
        assert_eq!(
            serde_json::to_value(content).expect("serialize content"),
            serde_json::to_value([ContentItem::InputText {
                text: format!("{SUMMARY_PREFIX}\n(no summary available)").into_boxed_str(),
            }])
            .expect("serialize expected")
        );

        let dev = ResponseItem::Message {
            id: Some("dev_pinned".into()),
            role: MessageRole::Developer,
            content: vec![ContentItem::InputText {
                text: "pinned developer note".into(),
            }],
            status: None,
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        let media_only = ResponseItem::message(
            MessageRole::User,
            [ContentItem::InputImage {
                image_url: "data:image/png;base64,iVBORw0KGgo=".into(),
                detail: None,
            }],
        );
        let resize_notice = msg(
            MessageRole::Developer,
            "<image_resize_notice>resized</image_resize_notice>",
        );
        let mixed = ResponseItem::message(
            MessageRole::User,
            [
                ContentItem::InputText {
                    text: "inspect this screenshot".into(),
                },
                ContentItem::InputImage {
                    image_url: "data:image/png;base64,iVBORw0KGgo=".into(),
                    detail: None,
                },
                ContentItem::InputAudio {
                    audio_url: "data:audio/wav;base64,AAAA".into(),
                },
            ],
        );
        let assistant = msg(MessageRole::Assistant, "working on it");
        let initial_context = vec![
            msg(MessageRole::Developer, "canonical developer context"),
            msg(
                MessageRole::User,
                "<environment_context>cwd=/repo</environment_context>",
            ),
        ];
        let mut authored = BTreeSet::new();
        authored.insert("dev_pinned".to_owned());

        let installed = install_history_with_provenance(
            &[dev, media_only, resize_notice, mixed, assistant],
            &initial_context,
            summary_message("handoff notes"),
            &authored,
        );

        assert!(is_summary_message(
            installed.last().expect("compaction last")
        ));
        for item in &installed {
            if let ResponseItem::Message { content, .. } = item {
                for part in content {
                    assert!(
                        !matches!(
                            part,
                            ContentItem::InputImage { .. }
                                | ContentItem::InputImageFile { .. }
                                | ContentItem::InputAudio { .. }
                        ),
                        "local compaction must strip media parts"
                    );
                }
            }
            assert!(
                !is_image_resize_notice(item),
                "local compaction must strip image resize notices"
            );
        }
        assert_eq!(installed.len(), 6);
        assert_eq!(
            json_vec(&installed[2..4]),
            json_vec(&initial_context),
            "initial_context must be inserted right before the last real user message"
        );
        let ResponseItem::Message { content, .. } = &installed[1] else {
            panic!("media-only user message retained as empty text message");
        };
        assert_eq!(
            serde_json::to_value(content).expect("serialize content"),
            serde_json::to_value([ContentItem::InputText {
                text: Box::from(""),
            }])
            .expect("serialize expected")
        );
    }

    #[test]
    fn remote_compaction_v2_preserves_media_and_stops_on_overflow() {
        let older_user = msg(MessageRole::User, "older short prompt");
        let filler_user = msg(
            MessageRole::User,
            &"x".repeat((RETAINED_MESSAGE_TOKEN_BUDGET - 1_500) * APPROX_BYTES_PER_TOKEN),
        );
        let oversized_agent: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "agent_message",
            "author": "worker",
            "recipient": "root",
            "content": [{ "type": "text", "text": "a".repeat(2_000 * APPROX_BYTES_PER_TOKEN) }]
        }))
        .expect("agent_message deserializes");
        let image_user = ResponseItem::message(
            MessageRole::User,
            [
                ContentItem::InputText {
                    text: "latest visual prompt".into(),
                },
                ContentItem::InputImage {
                    image_url: "data:image/png;base64,iVBORw0KGgo=".into(),
                    detail: Some(ImageDetail::Low),
                },
            ],
        );
        let initial_context = vec![msg(MessageRole::Developer, "canonical context")];
        let compaction: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "compaction",
            "encrypted_content": "enc_blob_v2"
        }))
        .expect("compaction deserializes");

        let installed = install_history_with_provenance(
            &[older_user.clone(), oversized_agent, filler_user, image_user],
            &initial_context,
            compaction.clone(),
            &BTreeSet::new(),
        );

        assert!(
            !installed
                .iter()
                .any(|item| json_vec(&[item.clone()]) == json_vec(&[older_user.clone()])),
            "overflowing newer agent message must stop recency walk rather than retaining older messages out of order"
        );
        assert!(
            installed.iter().any(|item| matches!(
                item,
                ResponseItem::Message { content, .. }
                    if content.iter().any(|part| matches!(part, ContentItem::InputImage { .. }))
            )),
            "remote compaction v2 must preserve retained user images"
        );
        let ctx_pos = installed
            .iter()
            .position(|item| json_vec(&[item.clone()]) == json_vec(&initial_context))
            .expect("initial_context present");
        assert_eq!(
            ctx_pos + 2,
            installed.len() - 1,
            "initial_context must sit immediately before the last real user message, followed by Compaction"
        );
        assert_eq!(
            json_vec(&[installed.last().expect("compaction last").clone()]),
            json_vec(&[compaction])
        );
    }
}
