use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, format_size, truncate_tail,
};
use nanocode_process_contracts::{
    ExecCommand, FileHost, OutputUnit, SessionEnvironment, ShellExecutor, WriteStdin,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const POLL_WINDOW_MS: u64 = 10_000;
const UNLIMITED: usize = 64 * 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_output_path() -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = nanocode_platform::system_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hash = (nanos as u64) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    PathBuf::from(format!("/tmp/pi-bash-{hash:016x}.log"))
}

fn timeout_seconds(args: &Value) -> Option<f64> {
    args.get("timeout")
        .and_then(Value::as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.0)
}

pub async fn run(
    shell: &dyn ShellExecutor,
    files: &dyn FileHost,
    cwd: &Path,
    environment: Option<&SessionEnvironment>,
    caller: &str,
    args: &Value,
) -> Result<String, String> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: command".to_owned())?;
    let timeout_secs = timeout_seconds(args);
    let timeout_ms = timeout_secs.map(|secs| (secs * 1000.0).ceil() as u64);
    let initial_wait = timeout_ms.map_or(POLL_WINDOW_MS, |limit| limit.clamp(1, POLL_WINDOW_MS));

    let started = nanocode_platform::now();
    let mut request = ExecCommand::new(
        command.to_owned(),
        Some(cwd.to_string_lossy().into_owned()),
        None,
        Some(false),
        false,
        Some(initial_wait),
        Some(UNLIMITED),
    )
    .with_output_unit(OutputUnit::Chars)
    .from_caller(caller.to_owned());

    if let Some(env) = environment {
        request = request.with_session(env.clone());
    }

    let mut result = shell.execute(request, cwd).await;
    let mut full_output = result.output.clone();
    let mut timed_out = false;

    loop {
        if result.exit_code.is_some() {
            break;
        }
        let Some(shell_session) = result.session_id else {
            break;
        };
        let elapsed_ms =
            u64::try_from(nanocode_platform::elapsed(started).as_millis()).unwrap_or(u64::MAX);
        if let Some(limit) = timeout_ms
            && elapsed_ms >= limit
        {
            shell
                .terminate(shell_session, Some(caller.to_owned()))
                .await;
            timed_out = true;
            break;
        }
        let next_wait = timeout_ms.map_or(POLL_WINDOW_MS, |limit| {
            limit.saturating_sub(elapsed_ms).clamp(1, POLL_WINDOW_MS)
        });
        result = shell
            .write_stdin(
                WriteStdin::new(
                    i32::try_from(shell_session).unwrap_or_default(),
                    String::new(),
                    Some(next_wait),
                    Some(UNLIMITED),
                )
                .with_output_unit(OutputUnit::Chars)
                .from_caller(caller.to_owned()),
            )
            .await;
        full_output.push_str(&result.output);
    }

    let truncation = truncate_tail(&full_output, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    let mut output_text = if truncation.content.is_empty() {
        "(no output)".to_owned()
    } else {
        truncation.content.clone()
    };

    if truncation.truncated {
        let temp_path = temp_output_path();
        let full_output_note = match files.write(&temp_path, &full_output).await {
            Ok(()) => format!("Full output: {}", temp_path.display()),
            Err(_) => "Full output could not be saved to disk".to_owned(),
        };
        let start_line = truncation.total_lines - truncation.output_lines + 1;
        let end_line = truncation.total_lines;

        if truncation.last_line_partial {
            let last_line_size =
                format_size(full_output.split('\n').next_back().map_or(0, str::len));
            output_text.push_str(&format!(
                "\n\n[Showing last {} of line {start_line} (line is {last_line_size}). {full_output_note}]",
                format_size(truncation.output_bytes)
            ));
        } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
            output_text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {}. {full_output_note}]",
                truncation.total_lines
            ));
        } else {
            output_text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_output_note}]",
                truncation.total_lines,
                format_size(DEFAULT_MAX_BYTES)
            ));
        }
    }

    if timed_out {
        let secs = timeout_secs.unwrap_or(0.0);
        let secs_display = if (secs.fract()).abs() < f64::EPSILON {
            format!("{}", secs as u64)
        } else {
            format!("{secs}")
        };
        let message = if full_output.is_empty() {
            format!("Command timed out after {secs_display} seconds")
        } else {
            format!("{output_text}\n\nCommand timed out after {secs_display} seconds")
        };
        return Err(message);
    }

    match result.exit_code {
        Some(0) => Ok(output_text),
        Some(code) => {
            let message = if full_output.is_empty() {
                format!("Command exited with code {code}")
            } else {
                format!("{output_text}\n\nCommand exited with code {code}")
            };
            Err(message)
        }
        None => Err(result
            .error
            .unwrap_or_else(|| "Command failed to execute".to_owned())),
    }
}
