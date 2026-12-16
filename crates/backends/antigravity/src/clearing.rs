use std::borrow::Cow;
use std::sync::Arc;

use nanocode_backend_antigravity_client::Content;
use serde_json::{Map, Value};

pub(crate) const CLEARED: &str = "[Old tool result content cleared]";
const MIN_CLEARABLE_CHARS: u64 = 64;

fn estimate_text_tokens(text: &str) -> u64 {
    let units = if text.is_ascii() {
        text.len()
    } else {
        text.encode_utf16().count()
    };
    let tokens = (units as u64).div_ceil(4);
    assert!(tokens <= units as u64);
    assert!(text.is_empty() == (tokens == 0));
    tokens
}

fn is_clearable_text(text: &str) -> bool {
    let chars = text.chars().count() as u64;
    assert!(chars <= text.len() as u64);
    assert!(text.is_empty() == (chars == 0));
    chars >= MIN_CLEARABLE_CHARS
}

fn response_tokens(value: &Value) -> Option<u64> {
    let tokens = match value {
        Value::String(text) => is_clearable_text(text).then(|| estimate_text_tokens(text)),
        Value::Object(map) => {
            let mut total = 0_u64;
            let mut found = false;
            for field in map.values() {
                if let Value::String(text) = field
                    && is_clearable_text(text)
                {
                    total = total.saturating_add(estimate_text_tokens(text));
                    found = true;
                }
            }
            found.then_some(total)
        }
        _ => None,
    };
    assert!(tokens.is_none_or(|count| count > 0));
    assert!(tokens.is_some() || !matches!(value, Value::String(text) if is_clearable_text(text)));
    tokens
}

fn clear_value(value: &Value) -> Value {
    let cleared = match value {
        Value::String(text) if is_clearable_text(text) => Value::String(CLEARED.to_owned()),
        Value::Object(map) => {
            let mut next = Map::with_capacity(map.len());
            for (key, field) in map {
                let replacement = match field {
                    Value::String(text) if is_clearable_text(text) => {
                        Value::String(CLEARED.to_owned())
                    }
                    other => other.clone(),
                };
                next.insert(key.clone(), replacement);
            }
            Value::Object(next)
        }
        other => other.clone(),
    };
    assert!(matches!(value, Value::Object(_)) == matches!(cleared, Value::Object(_)));
    assert!(response_tokens(&cleared).is_none());
    cleared
}

fn cleared_through(tokens: &[u64], keep: u32, at_least_tokens: u64) -> usize {
    assert!(at_least_tokens > 0);
    let keep = usize::try_from(keep).unwrap_or(usize::MAX);
    if tokens.len() <= keep {
        return 0;
    }
    let limit = tokens.len() - keep;
    let mut cleared = 0;
    let mut pending = 0_u64;
    for (index, &count) in tokens.iter().take(limit).enumerate() {
        pending = pending.saturating_add(count);
        if pending >= at_least_tokens {
            cleared = index + 1;
            pending = 0;
        }
    }
    assert!(cleared <= limit);
    cleared
}

fn response_media_tokens(parts: &[nanocode_backend_antigravity_client::Part]) -> u64 {
    parts
        .iter()
        .filter_map(|part| part.inline_data.as_ref())
        .map(|blob| {
            if blob.mime_type.starts_with("image/")
                || nanocode_durability::BlobUrl::is_blob_url(&blob.data)
                || !crate::sim::mutated(crate::sim::Mutation::ClearingMediaEstimateDiverges)
            {
                1024
            } else {
                (blob.data.len() as u64) / 4 + 256
            }
        })
        .fold(0u64, u64::saturating_add)
}

fn clearable_positions(contents: &[Content]) -> (Vec<(usize, usize)>, Vec<u64>) {
    let mut entries = Vec::new();
    let mut tokens = Vec::new();
    for (content_index, content) in contents.iter().enumerate() {
        for (part_index, part) in content.parts.iter().enumerate() {
            if let Some(response) = part.function_response.as_ref() {
                let text_tokens = response_tokens(&response.response).unwrap_or(0);
                let media_tokens = response_media_tokens(&response.parts);
                let total = text_tokens.saturating_add(media_tokens);
                if total > 0 {
                    entries.push((content_index, part_index));
                    tokens.push(total);
                }
            }
        }
    }
    assert!(entries.len() == tokens.len());
    assert!(entries.iter().all(|&(index, _)| index < contents.len()));
    (entries, tokens)
}

fn apply_clearing(contents: &[Content], entries: &[(usize, usize)]) -> Vec<Content> {
    assert!(!entries.is_empty());
    let mut out = contents.to_vec();
    for &(content_index, part_index) in entries {
        if let Some(content) = out.get_mut(content_index)
            && let Some(part) = content.parts_mut().get_mut(part_index)
            && let Some(response) = part.function_response.as_mut()
        {
            response.response = clear_value(&response.response);
            response.parts.clear();
        }
    }
    assert!(out.len() == contents.len());
    out
}

fn clear_borrowed(contents: &[Content], policy: Option<(u32, u64)>) -> Cow<'_, [Content]> {
    if crate::sim::mutated(crate::sim::Mutation::ClearingSkipped) {
        return Cow::Borrowed(contents);
    }
    let Some((keep, at_least_tokens)) = policy else {
        return Cow::Borrowed(contents);
    };
    if at_least_tokens == 0 {
        return Cow::Borrowed(contents);
    }
    let (entries, tokens) = clearable_positions(contents);
    let cleared = cleared_through(&tokens, keep, at_least_tokens);
    assert!(cleared <= entries.len());
    let Some(slice) = entries.get(..cleared) else {
        return Cow::Borrowed(contents);
    };
    if slice.is_empty() {
        return Cow::Borrowed(contents);
    }
    let out = apply_clearing(contents, slice);
    assert!(out.len() == contents.len());
    Cow::Owned(out)
}

pub(crate) fn clear_contents(
    contents: &Arc<Vec<Content>>,
    policy: Option<(u32, u64)>,
) -> Arc<Vec<Content>> {
    let result = match clear_borrowed(contents.as_slice(), policy) {
        Cow::Borrowed(_) => Arc::clone(contents),
        Cow::Owned(cleared) => Arc::new(cleared),
    };
    assert!(result.len() == contents.len());
    assert!(
        !crate::sim::mutated(crate::sim::Mutation::ClearingSkipped)
            || Arc::ptr_eq(&result, contents)
    );
    result
}

pub(crate) fn clear_all_responses(contents: &Arc<Vec<Content>>) -> Option<Arc<Vec<Content>>> {
    let (entries, _) = clearable_positions(contents.as_slice());
    if entries.is_empty() {
        return None;
    }
    let out = apply_clearing(contents.as_slice(), &entries);
    assert!(out.len() == contents.len());
    assert!(clearable_positions(&out).0.is_empty());
    Some(Arc::new(out))
}

fn has_function_response(content: &Content) -> bool {
    let found = content
        .parts
        .iter()
        .any(|part| part.function_response.is_some());
    assert!(!found || !content.parts.is_empty());
    assert!(!content.parts.is_empty() || !found);
    found
}

fn is_plain_user(content: &Content) -> bool {
    let plain = content.role == "user" && !has_function_response(content);
    assert!(!plain || content.role == "user");
    assert!(!plain || !has_function_response(content));
    plain
}

fn drop_oldest_half(contents: &[Content]) -> Option<Vec<Content>> {
    let len = contents.len();
    if len <= 1 {
        return None;
    }
    let half = len / 2;
    if let Some(cut) = (half..len)
        .chain(1..half)
        .find(|&index| contents.get(index).is_some_and(is_plain_user))
        && let Some(tail) = contents.get(cut..)
    {
        assert!(tail.len() < len);
        assert!(!tail.is_empty());
        return Some(tail.to_vec());
    }
    if let Some(first) = contents.first()
        && is_plain_user(first)
        && let Some(cut) = (half.max(2)..len)
            .chain(2..half.max(2))
            .find(|&index| contents.get(index).is_some_and(|item| item.role == "model"))
        && let Some(tail) = contents.get(cut..)
    {
        let mut out = Vec::with_capacity(tail.len() + 1);
        out.push(first.clone());
        out.extend_from_slice(tail);
        assert!(out.len() < len);
        assert!(out.len() >= 2);
        return Some(out);
    }
    if len > 2
        && contents
            .get(2)
            .is_some_and(|item| !has_function_response(item))
        && let Some(tail) = contents.get(2..)
    {
        assert!(tail.len() < len);
        assert!(!tail.is_empty());
        return Some(tail.to_vec());
    }
    None
}

fn max_value_string_bytes(value: &Value) -> usize {
    let mut stack = vec![value];
    let mut longest = 0_usize;
    while let Some(node) = stack.pop() {
        match node {
            Value::String(text) => longest = longest.max(text.len()),
            Value::Array(items) => stack.extend(items.iter()),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    assert!(stack.is_empty());
    assert!(longest == 0 || !matches!(value, Value::Null | Value::Bool(_) | Value::Number(_)));
    longest
}

fn max_content_string_bytes(contents: &[Content]) -> usize {
    let mut longest = 0_usize;
    for content in contents {
        for part in content.parts.iter() {
            if let Some(text) = part.text.as_deref() {
                longest = longest.max(text.len());
            }
            if let Some(call) = part.function_call.as_ref() {
                longest = longest.max(max_value_string_bytes(&call.args));
            }
            if let Some(response) = part.function_response.as_ref() {
                longest = longest.max(max_value_string_bytes(&response.response));
            }
        }
    }
    assert!(!contents.is_empty() || longest == 0);
    assert!(longest == 0 || !contents.is_empty());
    longest
}

fn truncate_string_in_half(text: &mut String, cutoff: usize) {
    if text.len() < cutoff {
        return;
    }
    let before = text.len();
    let mut cut = before / 2;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    assert!(text.len() < before);
    assert!(text.len() <= before / 2);
}

fn halve_value_strings(value: &mut Value, cutoff: usize) {
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        match node {
            Value::String(text) => truncate_string_in_half(text, cutoff),
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::Object(map) => stack.extend(map.values_mut()),
            _ => {}
        }
    }
    assert!(stack.is_empty());
    assert!(cutoff > 0);
}

fn halve_longest_strings(contents: &[Content]) -> Option<Vec<Content>> {
    let floor = usize::try_from(MIN_CLEARABLE_CHARS).unwrap_or(64);
    let before = max_content_string_bytes(contents);
    if before <= floor {
        return None;
    }
    let cutoff = (before / 2).max(floor);
    let mut out = contents.to_vec();
    for content in &mut out {
        for part in content.parts_mut() {
            if let Some(text) = part.text.as_mut() {
                truncate_string_in_half(text, cutoff);
            }
            if let Some(call) = part.function_call.as_mut() {
                halve_value_strings(&mut call.args, cutoff);
            }
            if let Some(response) = part.function_response.as_mut() {
                halve_value_strings(&mut response.response, cutoff);
            }
        }
    }
    let after = max_content_string_bytes(&out);
    assert!(after < before);
    assert!(out.len() == contents.len());
    Some(out)
}

pub(crate) fn shrink_for_compaction(contents: &Arc<Vec<Content>>) -> Option<Arc<Vec<Content>>> {
    if let Some(shorter) = drop_oldest_half(contents.as_slice()) {
        assert!(shorter.len() < contents.len());
        assert!(!shorter.is_empty());
        return Some(Arc::new(shorter));
    }
    let trimmed = halve_longest_strings(contents.as_slice())?;
    assert!(trimmed.len() == contents.len());
    assert!(!trimmed.is_empty());
    Some(Arc::new(trimmed))
}
