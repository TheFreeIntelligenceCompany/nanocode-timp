use crate::path::resolve_to_cwd;
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, format_size, truncate_head};
use nanocode_process_contracts::FileHost;
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOutput {
    Text(String),
    Image {
        text: String,
        mime: &'static str,
        data_base64: String,
    },
}

fn image_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("image/bmp");
    }
    None
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn number_arg(args: &Value, key: &str) -> Option<usize> {
    let value = args.get(key)?;
    if let Some(unsigned) = value.as_u64() {
        return usize::try_from(unsigned).ok();
    }
    if let Some(signed) = value.as_i64() {
        return (signed >= 0).then(|| usize::try_from(signed).ok()).flatten();
    }
    value
        .as_f64()
        .filter(|num| num.is_finite() && *num >= 0.0)
        .map(|num| num.trunc() as usize)
}

pub async fn run(files: &dyn FileHost, cwd: &Path, args: &Value) -> Result<ReadOutput, String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: path".to_owned())?;
    let offset = number_arg(args, "offset");
    let limit = number_arg(args, "limit");
    let absolute_path = resolve_to_cwd(raw_path, cwd);

    let bytes = files
        .read_bytes(&absolute_path)
        .await?
        .ok_or_else(|| format!("ENOENT: no such file or directory, open '{}'", absolute_path.display()))?;

    if let Some(mime) = image_mime_from_bytes(&bytes) {
        return Ok(ReadOutput::Image {
            text: format!("Read image file [{mime}]"),
            mime,
            data_base64: encode_base64(&bytes),
        });
    }

    let text_content = String::from_utf8_lossy(&bytes);
    let all_lines: Vec<&str> = text_content.split('\n').collect();
    let total_file_lines = all_lines.len();

    let start_line = offset.map_or(0, |value| value.saturating_sub(1));
    let start_line_display = start_line + 1;

    if start_line >= total_file_lines {
        return Err(format!(
            "Offset {} is beyond end of file ({total_file_lines} lines total)",
            offset.unwrap_or(start_line_display)
        ));
    }

    let (selected_content, user_limited_lines) = if let Some(limit_lines) = limit {
        let end_line = (start_line + limit_lines).min(total_file_lines);
        let slice = all_lines[start_line..end_line].join("\n");
        (slice, Some(end_line - start_line))
    } else {
        (all_lines[start_line..].join("\n"), None)
    };

    let truncation = truncate_head(&selected_content, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);

    let output_text = if truncation.first_line_exceeds_limit {
        let first_line_size = format_size(all_lines.get(start_line).map_or(0, |line| line.len()));
        format!(
            "[Line {start_line_display} is {first_line_size}, exceeds {} limit. Use bash: sed -n '{start_line_display}p' {raw_path} | head -c {DEFAULT_MAX_BYTES}]",
            format_size(DEFAULT_MAX_BYTES)
        )
    } else if truncation.truncated {
        let end_line_display = start_line_display + truncation.output_lines - 1;
        let next_offset = end_line_display + 1;
        if truncation.truncated_by == Some(TruncatedBy::Lines) {
            format!(
                "{}\n\n[Showing lines {start_line_display}-{end_line_display} of {total_file_lines}. Use offset={next_offset} to continue.]",
                truncation.content
            )
        } else {
            format!(
                "{}\n\n[Showing lines {start_line_display}-{end_line_display} of {total_file_lines} ({} limit). Use offset={next_offset} to continue.]",
                truncation.content,
                format_size(DEFAULT_MAX_BYTES)
            )
        }
    } else if let Some(limited) = user_limited_lines
        && start_line + limited < total_file_lines
    {
        let remaining = total_file_lines - (start_line + limited);
        let next_offset = start_line + limited + 1;
        format!(
            "{}\n\n[{remaining} more lines in file. Use offset={next_offset} to continue.]",
            truncation.content
        )
    } else {
        truncation.content
    };

    Ok(ReadOutput::Text(output_text))
}
