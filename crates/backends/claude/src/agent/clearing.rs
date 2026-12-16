use crate::{ContentBlock, ToolResultContent};

pub(crate) const CLEARED: &str = "[Old tool result content cleared]";
const MIN_CLEARABLE_CHARS: usize = 64;

pub(super) fn result_tokens(block: &ContentBlock) -> Option<u64> {
    let ContentBlock::ToolResult { content, .. } = block else {
        return None;
    };
    let (chars, tokens) = match content {
        ToolResultContent::Text(text) => return text_result_tokens(text),
        ToolResultContent::Blocks(blocks) => {
            if blocks.iter().any(|block| block["type"] != "text") {
                return None;
            }
            blocks.iter().fold((0, 0), |(chars, tokens), block| {
                let text = block["text"].as_str().unwrap_or_default();
                let next_chars = if chars >= MIN_CLEARABLE_CHARS {
                    chars
                } else if text.len() >= (MIN_CLEARABLE_CHARS - chars) * 4 {
                    MIN_CLEARABLE_CHARS
                } else {
                    chars + text.chars().count()
                };
                (next_chars, tokens + super::estimate_text_tokens(text))
            })
        }
    };
    (chars >= MIN_CLEARABLE_CHARS).then_some(tokens)
}

pub(crate) fn text_result_tokens(text: &str) -> Option<u64> {
    (text.len() >= MIN_CLEARABLE_CHARS * 4 || text.chars().nth(MIN_CLEARABLE_CHARS - 1).is_some())
        .then(|| super::estimate_text_tokens(text))
}
