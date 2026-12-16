use crate::ToolOutputContent;

const APPROX_BYTES_PER_TOKEN: usize = 3;

pub(super) fn truncate_content(
    content: Vec<ToolOutputContent>,
    max_output_tokens: Option<usize>,
) -> (Vec<ToolOutputContent>, bool) {
    let Some(max_output_tokens) = max_output_tokens.filter(|budget| *budget != usize::MAX) else {
        return (content, false);
    };
    if content
        .iter()
        .all(|item| matches!(item, ToolOutputContent::InputText { .. }))
    {
        return truncate_text_only(content, max_output_tokens);
    }

    truncate_mixed(content, max_output_tokens)
}

fn truncate_text_only(
    content: Vec<ToolOutputContent>,
    max_output_tokens: usize,
) -> (Vec<ToolOutputContent>, bool) {
    let segments = content
        .iter()
        .filter_map(|item| match item {
            ToolOutputContent::InputText { text } => Some(text.as_str()),
            ToolOutputContent::InputImage { .. }
            | ToolOutputContent::InputImageFile { .. }
            | ToolOutputContent::InputAudio { .. }
            | ToolOutputContent::InputFile { .. }
            | ToolOutputContent::EncryptedContent { .. } => None,
        })
        .collect::<Vec<_>>();
    let mut text = String::new();
    for segment in segments {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(segment);
    }
    let byte_budget = max_output_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if text.len() <= byte_budget {
        return (content, false);
    }

    let original_token_count = approx_tokens(text.len());
    let total_lines = text.lines().count();
    let truncated = truncate_middle_tokens(&text, max_output_tokens);
    (
        vec![ToolOutputContent::InputText {
            text: format!(
                "Warning: truncated output (original token count: {original_token_count})\nTotal output lines: {total_lines}\n\n{truncated}"
            ),
        }],
        true,
    )
}

fn truncate_mixed(
    content: Vec<ToolOutputContent>,
    max_output_tokens: usize,
) -> (Vec<ToolOutputContent>, bool) {
    let mut output = Vec::with_capacity(content.len());
    let mut remaining = max_output_tokens;
    let mut omitted_text_items = 0_usize;
    let mut omitted_audio_items = 0_usize;
    let mut truncated = false;
    for item in content {
        match item {
            ToolOutputContent::InputText { text } => {
                if text.is_empty() {
                    continue;
                }
                if remaining == 0 {
                    omitted_text_items = omitted_text_items.saturating_add(1);
                    continue;
                }
                let cost = approx_tokens(text.len());
                if cost <= remaining {
                    output.push(ToolOutputContent::InputText { text });
                    remaining = remaining.saturating_sub(cost);
                } else {
                    truncated = true;
                    let snippet = truncate_middle_tokens(&text, remaining);
                    if snippet.is_empty() {
                        omitted_text_items = omitted_text_items.saturating_add(1);
                    } else {
                        output.push(ToolOutputContent::InputText { text: snippet });
                    }
                    remaining = 0;
                }
            }
            media @ (ToolOutputContent::InputImage { .. }
            | ToolOutputContent::InputImageFile { .. }
            | ToolOutputContent::InputFile { .. }) => output.push(media),
            encrypted @ ToolOutputContent::EncryptedContent { .. } => output.push(encrypted),
            ToolOutputContent::InputAudio { audio_url } => {
                let cost = super::audio::estimate_audio_token_count(&audio_url);
                if cost <= remaining {
                    output.push(ToolOutputContent::InputAudio { audio_url });
                    remaining = remaining.saturating_sub(cost);
                } else {
                    omitted_audio_items = omitted_audio_items.saturating_add(1);
                }
            }
        }
    }
    if omitted_text_items > 0 {
        output.push(ToolOutputContent::InputText {
            text: format!("[omitted {omitted_text_items} text items ...]"),
        });
    }
    if omitted_audio_items > 0 {
        output.push(ToolOutputContent::InputText {
            text: format!("[omitted {omitted_audio_items} audio items ...]"),
        });
    }
    (
        output,
        truncated || omitted_text_items > 0 || omitted_audio_items > 0,
    )
}

fn truncate_middle_tokens(text: &str, max_tokens: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let byte_budget = max_tokens.saturating_mul(APPROX_BYTES_PER_TOKEN);
    if max_tokens > 0 && text.len() <= byte_budget {
        return text.to_owned();
    }
    truncate_middle(text, byte_budget)
}

fn truncate_middle(text: &str, byte_budget: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    if byte_budget == 0 {
        return truncation_marker(text.len());
    }
    if text.len() <= byte_budget {
        return text.to_owned();
    }
    let left_budget = byte_budget / 2;
    let right_budget = byte_budget.saturating_sub(left_budget);
    let prefix_end = text.floor_char_boundary(left_budget);
    let suffix_start = text
        .ceil_char_boundary(text.len().saturating_sub(right_budget))
        .max(prefix_end);
    let marker = truncation_marker(text.len().saturating_sub(byte_budget));
    format!("{}{marker}{}", &text[..prefix_end], &text[suffix_start..])
}

fn truncation_marker(removed_bytes: usize) -> String {
    format!("…{} tokens truncated…", approx_tokens(removed_bytes))
}

const fn approx_tokens(bytes: usize) -> usize {
    bytes.saturating_add(APPROX_BYTES_PER_TOKEN - 1) / APPROX_BYTES_PER_TOKEN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_content_enforces_three_bytes_per_token_budget() {
        let within = "a".repeat(30);
        let (items, truncated) = truncate_content(
            vec![ToolOutputContent::InputText {
                text: within.clone(),
            }],
            Some(10),
        );
        assert!(!truncated);
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0], ToolOutputContent::InputText { text } if text == &within));

        let over = "a".repeat(36);
        let (items, truncated) =
            truncate_content(vec![ToolOutputContent::InputText { text: over }], Some(10));
        assert!(truncated);
        assert!(matches!(
            &items[0],
            ToolOutputContent::InputText { text }
                if text.contains("original token count: 12")
                    && text.contains("…2 tokens truncated…")
        ));
    }

    #[test]
    fn truncate_middle_respects_utf8_boundaries() {
        let sample = "🦀🦀🦀🦀🦀";
        let cut = truncate_middle_tokens(sample, 3);
        assert!(cut.contains("tokens truncated"));
        assert!(cut.starts_with('🦀'));
        assert!(cut.ends_with('🦀'));
    }
}
