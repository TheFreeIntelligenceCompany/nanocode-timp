use crate::path::resolve_to_cwd;
use nanocode_process_contracts::FileHost;
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditItem {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedEdit {
    old_text: String,
    new_text: String,
    replace_all: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
}

fn detect_line_ending(content: &str) -> LineEnding {
    let crlf_idx = content.find("\r\n");
    let lf_idx = content.find('\n');
    match (crlf_idx, lf_idx) {
        (None, _) => LineEnding::Lf,
        (_, None) => LineEnding::Lf,
        (Some(crlf), Some(lf)) if crlf < lf => LineEnding::Crlf,
        _ => LineEnding::Lf,
    }
}

fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn restore_line_endings(text: &str, ending: LineEnding) -> String {
    match ending {
        LineEnding::Crlf => text.replace('\n', "\r\n"),
        LineEnding::Lf => text.to_owned(),
    }
}

fn strip_bom(content: &str) -> (&str, &str) {
    match content.strip_prefix('\u{FEFF}') {
        Some(rest) => ("\u{FEFF}", rest),
        None => ("", content),
    }
}

#[must_use]
pub fn normalize_for_fuzzy_match(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let trimmed = line.trim_end();
        let mut normalized = String::with_capacity(trimmed.len());
        for ch in trimmed.chars() {
            match ch {
                '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => normalized.push('\''),
                '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => normalized.push('"'),
                '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
                | '\u{2212}' => normalized.push('-'),
                '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => {
                    normalized.push(' ')
                }
                other => normalized.push(other),
            }
        }
        lines.push(normalized);
    }
    lines.join("\n")
}

struct FuzzyMatchResult {
    found: bool,
    index: usize,
    match_length: usize,
    used_fuzzy: bool,
}

fn fuzzy_find_text(content: &str, old_text: &str) -> FuzzyMatchResult {
    if let Some(exact_index) = content.find(old_text) {
        return FuzzyMatchResult {
            found: true,
            index: exact_index,
            match_length: old_text.len(),
            used_fuzzy: false,
        };
    }

    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if let Some(fuzzy_index) = fuzzy_content.find(&fuzzy_old_text) {
        return FuzzyMatchResult {
            found: true,
            index: fuzzy_index,
            match_length: fuzzy_old_text.len(),
            used_fuzzy: true,
        };
    }

    FuzzyMatchResult {
        found: false,
        index: 0,
        match_length: 0,
        used_fuzzy: false,
    }
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack.matches(needle).count()
}

fn parse_replace_all_opt(map: &serde_json::Map<String, Value>) -> Option<bool> {
    map.get("replaceAll")
        .or_else(|| map.get("replace_all"))
        .and_then(Value::as_bool)
}

fn parse_resolved_edit_object(value: &Value, default_replace_all: bool) -> Option<ResolvedEdit> {
    let map = value.as_object()?;
    let old_text = map.get("oldText")?.as_str()?;
    let new_text = map.get("newText")?.as_str()?;
    let replace_all = parse_replace_all_opt(map).unwrap_or(default_replace_all);
    Some(ResolvedEdit {
        old_text: old_text.to_owned(),
        new_text: new_text.to_owned(),
        replace_all,
    })
}

fn prepare_resolved_edits(args: &Value) -> Result<(String, Vec<ResolvedEdit>), String> {
    let Some(map) = args.as_object() else {
        return Err("Edit tool input is invalid. Expected an object.".to_owned());
    };
    let path = map
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: path".to_owned())?
        .to_owned();
    let default_replace_all = parse_replace_all_opt(map).unwrap_or(false);

    if let Some(edits_val) = map.get("edits") {
        let resolved_val = match edits_val {
            Value::String(raw) => serde_json::from_str::<Value>(raw)
                .map_err(|error| format!("Edit tool input is invalid: {error}"))?,
            other => other.clone(),
        };
        let items = match resolved_val {
            Value::Array(array) => {
                let mut parsed = Vec::with_capacity(array.len());
                for item in &array {
                    let edit = parse_resolved_edit_object(item, default_replace_all).ok_or_else(|| {
                        "Edit tool input is invalid. Each edit must have string oldText and newText.".to_owned()
                    })?;
                    parsed.push(edit);
                }
                parsed
            }
            Value::Object(_) => {
                let edit = parse_resolved_edit_object(&resolved_val, default_replace_all).ok_or_else(|| {
                    "Edit tool input is invalid. Each edit must have string oldText and newText.".to_owned()
                })?;
                vec![edit]
            }
            _ => {
                return Err("Edit tool input is invalid. edits must be an array.".to_owned());
            }
        };
        return Ok((path, items));
    }

    if let (Some(old_text), Some(new_text)) = (
        map.get("oldText").and_then(Value::as_str),
        map.get("newText").and_then(Value::as_str),
    ) {
        return Ok((
            path,
            vec![ResolvedEdit {
                old_text: old_text.to_owned(),
                new_text: new_text.to_owned(),
                replace_all: default_replace_all,
            }],
        ));
    }

    Err("Edit tool input is invalid. edits must contain at least one replacement.".to_owned())
}

pub fn prepare_edit_arguments(args: &Value) -> Result<(String, Vec<EditItem>), String> {
    let (path, edits) = prepare_resolved_edits(args)?;
    let items = edits
        .into_iter()
        .map(|edit| EditItem {
            old_text: edit.old_text,
            new_text: edit.new_text,
        })
        .collect();
    Ok((path, items))
}

pub fn apply_edits(raw_content: &str, path: &str, edits: &[EditItem]) -> Result<String, String> {
    let resolved: Vec<ResolvedEdit> = edits
        .iter()
        .map(|edit| ResolvedEdit {
            old_text: edit.old_text.clone(),
            new_text: edit.new_text.clone(),
            replace_all: false,
        })
        .collect();
    apply_resolved_edits(raw_content, path, &resolved)
}

fn apply_resolved_edits(raw_content: &str, path: &str, edits: &[ResolvedEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("Edit tool input is invalid. edits must contain at least one replacement.".to_owned());
    }

    let (bom, content) = strip_bom(raw_content);
    let original_ending = detect_line_ending(content);
    let normalized_content = normalize_to_lf(content);
    let fuzzy_content = normalize_for_fuzzy_match(&normalized_content);

    struct MatchedEdit {
        edit_index: usize,
        match_index: usize,
        match_length: usize,
        new_text: String,
    }

    let mut base_content = normalized_content.clone();
    let mut use_fuzzy_base = false;
    let mut matched: Vec<MatchedEdit> = Vec::with_capacity(edits.len());

    for (index, edit) in edits.iter().enumerate() {
        let normalized_old = normalize_to_lf(&edit.old_text);
        let normalized_new = normalize_to_lf(&edit.new_text);

        if normalized_old.is_empty() {
            return Err(if edits.len() == 1 {
                format!("oldText must not be empty in {path}.")
            } else {
                format!("edits[{index}].oldText must not be empty in {path}.")
            });
        }

        if edit.replace_all {
            let exact_indices: Vec<usize> = normalized_content
                .match_indices(&normalized_old)
                .map(|(pos, _)| pos)
                .collect();
            if !exact_indices.is_empty() {
                for pos in exact_indices {
                    matched.push(MatchedEdit {
                        edit_index: index,
                        match_index: pos,
                        match_length: normalized_old.len(),
                        new_text: normalized_new.clone(),
                    });
                }
            } else {
                let fuzzy_old = normalize_for_fuzzy_match(&normalized_old);
                let fuzzy_indices: Vec<usize> = if fuzzy_old.is_empty() {
                    Vec::new()
                } else {
                    fuzzy_content
                        .match_indices(&fuzzy_old)
                        .map(|(pos, _)| pos)
                        .collect()
                };
                if fuzzy_indices.is_empty() {
                    return Err(if edits.len() == 1 {
                        format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
                    } else {
                        format!("Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines.")
                    });
                }
                use_fuzzy_base = true;
                for pos in fuzzy_indices {
                    matched.push(MatchedEdit {
                        edit_index: index,
                        match_index: pos,
                        match_length: fuzzy_old.len(),
                        new_text: normalized_new.clone(),
                    });
                }
            }
            continue;
        }

        let fuzzy_old = normalize_for_fuzzy_match(&normalized_old);
        let occurrences = count_occurrences(&fuzzy_content, &fuzzy_old);
        if occurrences > 1 {
            return Err(if edits.len() == 1 {
                format!("Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique.")
            } else {
                format!("Found {occurrences} occurrences of edits[{index}] in {path}. Each oldText must be unique. Please provide more context to make it unique.")
            });
        }

        let found = fuzzy_find_text(&normalized_content, &normalized_old);
        if !found.found {
            return Err(if edits.len() == 1 {
                format!("Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.")
            } else {
                format!("Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines.")
            });
        }

        if found.used_fuzzy {
            use_fuzzy_base = true;
        }
        matched.push(MatchedEdit {
            edit_index: index,
            match_index: found.index,
            match_length: found.match_length,
            new_text: normalized_new,
        });
    }

    if use_fuzzy_base {
        base_content = fuzzy_content;
        matched.clear();
        for (index, edit) in edits.iter().enumerate() {
            let normalized_old = normalize_to_lf(&edit.old_text);
            let normalized_new = normalize_to_lf(&edit.new_text);
            let fuzzy_old = normalize_for_fuzzy_match(&normalized_old);
            if edit.replace_all {
                let fuzzy_indices: Vec<usize> = if fuzzy_old.is_empty() {
                    Vec::new()
                } else {
                    base_content
                        .match_indices(&fuzzy_old)
                        .map(|(pos, _)| pos)
                        .collect()
                };
                if fuzzy_indices.is_empty() {
                    return Err(format!(
                        "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                    ));
                }
                for pos in fuzzy_indices {
                    matched.push(MatchedEdit {
                        edit_index: index,
                        match_index: pos,
                        match_length: fuzzy_old.len(),
                        new_text: normalized_new.clone(),
                    });
                }
            } else {
                let Some(pos) = base_content.find(&fuzzy_old) else {
                    return Err(format!(
                        "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines."
                    ));
                };
                matched.push(MatchedEdit {
                    edit_index: index,
                    match_index: pos,
                    match_length: fuzzy_old.len(),
                    new_text: normalized_new,
                });
            }
        }
    }

    matched.sort_by_key(|entry| entry.match_index);
    for pair in matched.windows(2) {
        let prev = &pair[0];
        let next = &pair[1];
        if prev.match_index + prev.match_length > next.match_index {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                prev.edit_index, next.edit_index
            ));
        }
    }

    let mut updated = base_content.clone();
    for entry in matched.iter().rev() {
        updated.replace_range(
            entry.match_index..entry.match_index + entry.match_length,
            &entry.new_text,
        );
    }

    if updated == base_content {
        return Err(if edits.len() == 1 {
            format!("No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected.")
        } else {
            format!("No changes made to {path}. The replacements produced identical content.")
        });
    }

    let final_content = format!("{bom}{}", restore_line_endings(&updated, original_ending));
    Ok(final_content)
}

pub async fn run(files: &dyn FileHost, cwd: &Path, args: &Value) -> Result<String, String> {
    let (raw_path, edits) = prepare_resolved_edits(args)?;
    let absolute_path = resolve_to_cwd(&raw_path, cwd);
    let raw_content = files
        .read(&absolute_path)
        .await?
        .ok_or_else(|| format!("File not found: {raw_path}"))?;
    let updated = apply_resolved_edits(&raw_content, &raw_path, &edits)?;
    files.write(&absolute_path, &updated).await?;
    Ok(format!("Successfully replaced {} block(s) in {raw_path}.", edits.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn replace_all_replaces_every_occurrence_when_requested() {
        let (_, edits) = prepare_resolved_edits(&json!({
            "path": "a.txt",
            "edits": [
                { "oldText": "foo", "newText": "bar", "replaceAll": true }
            ]
        }))
        .expect("parse replaceAll edit");
        let updated = apply_resolved_edits("foo baz foo\nfoo", "a.txt", &edits)
            .expect("apply replaceAll");
        assert_eq!(updated, "bar baz bar\nbar");

        let (_, snake_edits) = prepare_resolved_edits(&json!({
            "path": "a.txt",
            "oldText": "foo",
            "newText": "qux",
            "replace_all": true
        }))
        .expect("parse legacy replace_all edit");
        let updated = apply_resolved_edits("foo foo", "a.txt", &snake_edits)
            .expect("apply legacy replace_all");
        assert_eq!(updated, "qux qux");
    }
}
