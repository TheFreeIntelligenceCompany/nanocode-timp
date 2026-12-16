use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use nanocode::pi::{
    BASH_DESCRIPTION, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, EDIT_DESCRIPTION, EditItem, FAMILY,
    FORMAT, HAND_TOOLS, OpenAiEndpoint, PiCheckpointFormat, PiCheckpointPayload, PiContent,
    PiExtract, PiHarness, PiMessage, PiModelResponse, PiUsage, ProviderKind, READ_DESCRIPTION,
    ReadOutput, SystemPromptOptions, TruncatedBy, WRITE_DESCRIPTION, anthropic, apply_edits,
    build_system_prompt, builtin_tool_specs, description, format_size, host_tools, openai,
    parameters, prepare_edit_arguments, truncate_head, truncate_tail,
};
use nanocode_agent_core::{HarnessFamily, Thinking};
use nanocode_durability::CheckpointFormat;
use nanocode_gates::Extract;
use nanocode_http::{
    StatusCode,
    header::HeaderMap,
    layer::{BoxFuture, Error as HttpError, Request, Response, Sender},
};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, FileHost, ProcessFuture, ShellExecutor, WriteStdin,
};
use nanocode_sync::Atom;
use serde_json::{Value, json, value::RawValue};

use crate::{
    executor::{Clock, Executor, Task},
    host,
    rng::{FNV_OFFSET, Rng, fnv},
    sqlstore::SimSql,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PiParityMutation {
    #[default]
    None,
    PromptDrift,
    ToolSchemaDrift,
    TruncationDrift,
    EditFuzzyDrift,
    AnthropicWireDrift,
    OpenAiWireDrift,
    GoogleWireDrift,
    CompactionDrift,
    FoldReasoningDrift,
    CancelAdmissionCorruptsState,
}

impl PiParityMutation {
    pub const ALL: &'static [Self] = &[
        Self::PromptDrift,
        Self::ToolSchemaDrift,
        Self::TruncationDrift,
        Self::EditFuzzyDrift,
        Self::AnthropicWireDrift,
        Self::OpenAiWireDrift,
        Self::GoogleWireDrift,
        Self::CompactionDrift,
        Self::FoldReasoningDrift,
        Self::CancelAdmissionCorruptsState,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PromptDrift => "prompt_drift",
            Self::ToolSchemaDrift => "tool_schema_drift",
            Self::TruncationDrift => "truncation_drift",
            Self::EditFuzzyDrift => "edit_fuzzy_drift",
            Self::AnthropicWireDrift => "anthropic_wire_drift",
            Self::OpenAiWireDrift => "openai_wire_drift",
            Self::GoogleWireDrift => "google_wire_drift",
            Self::CompactionDrift => "compaction_drift",
            Self::FoldReasoningDrift => "fold_reasoning_drift",
            Self::CancelAdmissionCorruptsState => "cancel_admission_corrupts_state",
        }
    }

    pub fn names() -> String {
        Self::ALL
            .iter()
            .map(|entry| entry.name())
            .collect::<Vec<_>>()
            .join("|")
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|entry| entry.name() == raw)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PiParityStats {
    pub prompt_checks: u64,
    pub schema_checks: u64,
    pub tool_checks: u64,
    pub wire_checks: u64,
    pub durability_checks: u64,
}

impl PiParityStats {
    pub const fn add(&mut self, other: &Self) {
        self.prompt_checks += other.prompt_checks;
        self.schema_checks += other.schema_checks;
        self.tool_checks += other.tool_checks;
        self.wire_checks += other.wire_checks;
        self.durability_checks += other.durability_checks;
    }
}

struct MemFiles {
    files: Atom<BTreeMap<PathBuf, Vec<u8>>>,
}

impl MemFiles {
    fn new() -> Self {
        Self {
            files: Atom::new(BTreeMap::new()),
        }
    }
}

impl FileHost for MemFiles {
    fn read<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let map = self.files.get();
            map.get(path)
                .map(|bytes| String::from_utf8(bytes.clone()).map_err(|e| e.to_string()))
                .transpose()
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.insert(path.to_path_buf(), contents.as_bytes().to_vec());
            self.files.set(map);
            Ok(())
        })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.remove(path);
            self.files.set(map);
            Ok(())
        })
    }

    fn append<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.entry(path.to_path_buf())
                .or_default()
                .extend_from_slice(contents.as_bytes());
            self.files.set(map);
            Ok(())
        })
    }

    fn read_bytes<'a>(
        &'a self,
        path: &'a Path,
    ) -> ProcessFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move { Ok(self.files.get().get(path).cloned()) })
    }

    fn write_bytes<'a>(
        &'a self,
        path: &'a Path,
        bytes: &'a [u8],
    ) -> ProcessFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.insert(path.to_path_buf(), bytes.to_vec());
            self.files.set(map);
            Ok(())
        })
    }
}

struct MockShell;

impl ShellExecutor for MockShell {
    fn execute<'a>(
        &'a self,
        request: ExecCommand,
        _workspace: &'a Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async move {
            let mut out = ExecCommandResult::failed(std::time::Duration::ZERO, String::new());
            out.error = None;
            if request.script.contains("exit 7") {
                out.output = "boom\n".to_owned();
                out.exit_code = Some(7);
            } else if request.script.contains("seq 2500") {
                let mut lines = String::new();
                for i in 1..=2500 {
                    lines.push_str(&format!("line-{i}\n"));
                }
                out.output = lines;
                out.exit_code = Some(0);
            } else {
                out.output = format!("ran: {}", request.script);
                out.exit_code = Some(0);
            }
            out
        })
    }

    fn write_stdin(&self, _request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        Box::pin(async { ExecCommandResult::failed(std::time::Duration::ZERO, String::new()) })
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct ScriptedOpenAiSender {
    turns: Atom<Vec<String>>,
    captured_bodies: Atom<Vec<Value>>,
}

impl ScriptedOpenAiSender {
    fn new(sse_replies: Vec<String>) -> Self {
        Self {
            turns: Atom::new(sse_replies),
            captured_bodies: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<Value> {
        (*self.captured_bodies.get()).clone()
    }
}

impl Sender for ScriptedOpenAiSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            if let Some(body_bytes) = request.body.as_bytes()
                && let Ok(parsed) = serde_json::from_slice::<Value>(body_bytes)
            {
                let mut list = (*self.captured_bodies.get()).clone();
                list.push(parsed);
                self.captured_bodies.set(list);
            }
            let mut remaining = (*self.turns.get()).clone();
            let sse = if remaining.is_empty() {
                String::new()
            } else {
                remaining.remove(0)
            };
            self.turns.set(remaining);
            let stream = nanocode_sync::stream::iter(vec![Ok(sse.into_bytes())]);
            Ok(Response::new(
                StatusCode::OK,
                HeaderMap::new(),
                Box::pin(stream),
            ))
        })
    }
}

const EXPECTED_PI_1_8_0_PROMPT: &str = "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.\n\n<tools>\n- read: Read file contents\n- bash: Execute bash commands (ls, grep, find, etc.)\n- edit: Make precise file edits with exact text replacement, including multiple disjoint edits in one call\n- write: Create or overwrite files\n\nAdditional tools may be available.\n</tools>\n\n<rules>\n- Use bash for file operations like ls, rg, find\n- Use read to examine files instead of cat or sed.\n- You can inspect PI_* environment variables for current model and session details.\n- Use edit for targeted changes. Batch changes to one file in a single call.\n- Each edits[].oldText must exactly and uniquely match the original file. Keep matches short and non-overlapping; merge nearby changes without including large unchanged regions.\n- Use write only for new files or complete rewrites.\n- Be concise in your responses\n- Show file paths clearly when working with files\n</rules>\n\n<cwd>\n/workspace\n</cwd>";

fn run_checks(seed: u64, mutation: PiParityMutation) -> Result<(u64, PiParityStats), String> {
    let clock = Arc::new(Clock::new());
    host::entered(seed, &clock, || run_checks_inner(seed, &clock, mutation))
}

fn run_checks_inner(
    seed: u64,
    clock: &Arc<Clock>,
    mutation: PiParityMutation,
) -> Result<(u64, PiParityStats), String> {
    let mut stats = PiParityStats::default();
    let mut digest = fnv(FNV_OFFSET, &seed.to_le_bytes());

    let mut prompt = build_system_prompt(&SystemPromptOptions {
        cwd: "/workspace".to_owned(),
        selected_tools: HAND_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
        extra_tools: Vec::new(),
        append_system_prompt: None,
        context_files: Vec::new(),
        custom_prompt: None,
    });
    if mutation == PiParityMutation::PromptDrift {
        prompt.push_str(" drift");
    }
    if prompt != EXPECTED_PI_1_8_0_PROMPT {
        return Err(format!(
            "Pi 1.8.0 system prompt drift:\nexpected:\n{EXPECTED_PI_1_8_0_PROMPT}\ngot:\n{prompt}"
        ));
    }
    let ctx_prompt = build_system_prompt(&SystemPromptOptions {
        cwd: "/workspace".to_owned(),
        selected_tools: vec!["bash".to_owned(), "grep".to_owned()],
        extra_tools: Vec::new(),
        append_system_prompt: None,
        context_files: vec![nanocode_backend_pi::ContextFile {
            path: "AGENTS.md".to_owned(),
            content: "Always run checks.".to_owned(),
        }],
        custom_prompt: None,
    });
    if !ctx_prompt.contains(
        "<project_instructions path=\"AGENTS.md\">\nAlways run checks.\n</project_instructions>",
    ) || ctx_prompt.contains("## AGENTS.md")
        || ctx_prompt.contains("Prefer grep/find/ls tools over bash")
    {
        return Err(format!(
            "Pi 1.8.0 project_instructions/rules drift: {ctx_prompt}"
        ));
    }
    let empty_tools_prompt = build_system_prompt(&SystemPromptOptions {
        cwd: "/workspace".to_owned(),
        selected_tools: vec!["unknown_tool".to_owned()],
        extra_tools: Vec::new(),
        append_system_prompt: None,
        context_files: Vec::new(),
        custom_prompt: None,
    });
    if !empty_tools_prompt
        .contains("<tools>\n(none)\n\nAdditional tools may be available.\n</tools>")
    {
        return Err(format!(
            "Pi 1.8.0 empty tools note drift: {empty_tools_prompt}"
        ));
    }
    stats.prompt_checks += 3;
    digest = fnv(digest, prompt.as_bytes());
    digest = fnv(digest, ctx_prompt.as_bytes());

    let specs = builtin_tool_specs();
    let expected_names = ["read", "bash", "edit", "write"];
    let actual_names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    if actual_names != expected_names {
        return Err(format!("Pi 1.8.0 tool names mismatch: {actual_names:?}"));
    }
    if description("read") != Some(READ_DESCRIPTION)
        || description("bash") != Some(BASH_DESCRIPTION)
        || description("edit") != Some(EDIT_DESCRIPTION)
        || description("write") != Some(WRITE_DESCRIPTION)
    {
        return Err("Pi 1.8.0 tool description mismatch".to_owned());
    }
    let mut edit_schema = parameters("edit").ok_or_else(|| "missing edit schema".to_owned())?;
    if mutation == PiParityMutation::ToolSchemaDrift {
        edit_schema = json!({ "type": "object" });
    }
    let required = edit_schema
        .get("required")
        .and_then(Value::as_array)
        .ok_or_else(|| "edit schema missing required array".to_owned())?;
    if required != &vec![json!("path"), json!("edits")] {
        return Err(format!("edit schema required mismatch: {required:?}"));
    }
    let item_req = edit_schema
        .pointer("/properties/edits/items/required")
        .and_then(Value::as_array)
        .ok_or_else(|| "edit items missing required array".to_owned())?;
    if item_req != &vec![json!("oldText"), json!("newText")] {
        return Err(format!("edit items required mismatch: {item_req:?}"));
    }
    stats.schema_checks += 4;
    digest = fnv(digest, edit_schema.to_string().as_bytes());

    let many_lines = (1..=2500)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let head_limit = if mutation == PiParityMutation::TruncationDrift {
        1000
    } else {
        DEFAULT_MAX_LINES
    };
    let head = truncate_head(&many_lines, head_limit, DEFAULT_MAX_BYTES);
    if !head.truncated
        || head.truncated_by != Some(TruncatedBy::Lines)
        || head.output_lines != DEFAULT_MAX_LINES
        || head.total_lines != 2500
    {
        return Err(format!("truncate_head parity failed: {head:?}"));
    }
    let tail = truncate_tail(&many_lines, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    if !tail.truncated
        || tail.truncated_by != Some(TruncatedBy::Lines)
        || tail.output_lines != DEFAULT_MAX_LINES
        || !tail.content.ends_with("line 2500")
    {
        return Err(format!("truncate_tail parity failed: {tail:?}"));
    }
    if format_size(51_200) != "50.0KB" || format_size(512) != "512B" {
        return Err("format_size parity failed".to_owned());
    }
    stats.tool_checks += 3;

    let crlf_bom = "\u{FEFF}let a = \u{201C}hello\u{201D};\r\nlet b = 2;\r\n";
    let fuzzy_old = if mutation == PiParityMutation::EditFuzzyDrift {
        "NON_EXISTENT_TEXT"
    } else {
        "let a = \"hello\";   "
    };
    let edited = apply_edits(
        crlf_bom,
        "demo.ts",
        &[EditItem {
            old_text: fuzzy_old.to_owned(),
            new_text: "let a = \"world\";".to_owned(),
        }],
    )?;
    if edited != "\u{FEFF}let a = \"world\";\r\nlet b = 2;\r\n" {
        return Err(format!("edit fuzzy/CRLF/BOM parity failed: {edited:?}"));
    }
    let overlap_err = apply_edits(
        "abcdef",
        "x.txt",
        &[
            EditItem {
                old_text: "abcd".to_owned(),
                new_text: "1".to_owned(),
            },
            EditItem {
                old_text: "cdef".to_owned(),
                new_text: "2".to_owned(),
            },
        ],
    );
    if !overlap_err
        .err()
        .is_some_and(|msg| msg.contains("overlap in x.txt"))
    {
        return Err("edit overlap detection failed".to_owned());
    }
    let (_, legacy_edits) = prepare_edit_arguments(&json!({
        "path": "a.txt",
        "oldText": "foo",
        "newText": "bar"
    }))?;
    if legacy_edits.len() != 1 || legacy_edits[0].old_text != "foo" {
        return Err("edit legacy argument coercion failed".to_owned());
    }
    stats.tool_checks += 3;

    let msgs = vec![
        PiMessage::user_text("Inspect README.md"),
        PiMessage::Assistant {
            content: vec![PiContent::ToolCall {
                id: "call_1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({ "path": "README.md" }),
            }],
            model: Some("claude-opus-5-5".to_owned()),
            provider: Some(ProviderKind::Anthropic),
        },
        PiMessage::ToolResult {
            tool_call_id: "call_1".to_owned(),
            tool_name: "read".to_owned(),
            content: vec![PiContent::Text {
                text: "hello".to_owned(),
            }],
            is_error: false,
        },
    ];

    let mut anthropic_req = anthropic::build_request(
        "claude-opus-5-5",
        &prompt,
        &msgs,
        &specs,
        Thinking::High,
        64_000,
        true,
    );
    if mutation == PiParityMutation::AnthropicWireDrift {
        if let Some(obj) = anthropic_req.as_object_mut() {
            obj.remove("thinking");
        }
    }
    let anthropic_json = anthropic_req;
    let sys_arr = anthropic_json
        .get("system")
        .and_then(Value::as_array)
        .ok_or_else(|| "Anthropic system must be array of text blocks".to_owned())?;
    if sys_arr.len() != 2
        || sys_arr[0].get("text").and_then(Value::as_str)
            != Some("You are Claude Code, Anthropic's official CLI for Claude.")
        || sys_arr[1].get("text").and_then(Value::as_str) != Some(EXPECTED_PI_1_8_0_PROMPT)
        || sys_arr[1]
            .pointer("/cache_control/type")
            .and_then(Value::as_str)
            != Some("ephemeral")
    {
        return Err(format!(
            "Anthropic subscription system parity failed: {sys_arr:?}"
        ));
    }
    if anthropic_json
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        != Some("adaptive")
        || anthropic_json
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            != Some("high")
        || anthropic_json
            .pointer("/context_management/edits/0/type")
            .and_then(Value::as_str)
            != Some("clear_thinking_20251015")
        || anthropic_json
            .pointer("/context_management/edits/0/keep")
            .and_then(Value::as_str)
            != Some("all")
    {
        return Err(format!(
            "Anthropic adaptive thinking parity failed: {anthropic_json}"
        ));
    }
    for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
        let cap = nanocode_backend_pi::types::default_max_output_tokens(model);
        if cap != 128_000 {
            return Err(format!(
                "Pi default_max_output_tokens({model}) must be 128_000, got {cap}"
            ));
        }
    }
    for beta in [
        "effort-2025-11-24",
        "context-management-2025-06-27",
        "thinking-token-count-2026-05-13",
        "prompt-caching-scope-2026-01-05",
    ] {
        if !nanocode_backend_pi::DEFAULT_ANTHROPIC_BETAS.contains(beta)
            || !nanocode_backend_pi::SUBSCRIPTION_ANTHROPIC_BETAS.contains(beta)
        {
            return Err(format!("Pi Anthropic betas missing {beta:?}"));
        }
    }
    let headless_req = anthropic::build_request_with_options(
        "claude-opus-5-5",
        &prompt,
        &msgs,
        &specs,
        Thinking::Max,
        128_000,
        true,
        nanocode_backend_pi::AnthropicRequestOptions {
            headless: true,
            cache_retention: nanocode_backend_pi::CacheRetention::Long,
        },
    );
    if headless_req
        .pointer("/thinking/display")
        .and_then(Value::as_str)
        != Some("omitted")
        || headless_req
            .pointer("/output_config/effort")
            .and_then(Value::as_str)
            != Some("max")
        || headless_req
            .pointer("/system/1/cache_control/ttl")
            .and_then(Value::as_str)
            != Some("1h")
        || headless_req
            .pointer("/tools/3/cache_control/ttl")
            .and_then(Value::as_str)
            != Some("1h")
    {
        return Err(format!(
            "Pi Anthropic headless/1h cache parity failed: {headless_req}"
        ));
    }
    let tool_arr = anthropic_json
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| "Anthropic tools missing".to_owned())?;
    if tool_arr.len() != 4
        || tool_arr[0].get("name").and_then(Value::as_str) != Some("Read")
        || tool_arr[3]
            .pointer("/cache_control/type")
            .and_then(Value::as_str)
            != Some("ephemeral")
    {
        return Err(format!(
            "Anthropic OAuth tool remapping / cache_control failed: {tool_arr:?}"
        ));
    }
    if anthropic::from_claude_code_name("Read", &specs) != "read" {
        return Err("Anthropic reverse tool name mapping failed".to_owned());
    }
    stats.wire_checks += 4;
    digest = fnv(digest, anthropic_json.to_string().as_bytes());

    let openai_endpoint = OpenAiEndpoint {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: Some("test-key".to_owned()),
        subscription: false,
        model_prefix: None,
    };
    let mut openai_body = openai::build_request_body(
        &openai_endpoint,
        openai::OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: "sess-pi-1",
            thinking: Thinking::Xhigh,
            max_output_tokens: Some(32_000),
        },
        &prompt,
        &msgs,
        &specs,
    );
    if mutation == PiParityMutation::OpenAiWireDrift {
        if let Some(obj) = openai_body.as_object_mut() {
            obj.insert("instructions".to_owned(), Value::String(prompt.clone()));
        }
    }
    if openai_body.get("instructions").is_some() {
        return Err("OpenAI Responses must keep system prompt in leading developer item, not top-level instructions".to_owned());
    }
    if openai_body.pointer("/input/0/role").and_then(Value::as_str) != Some("developer")
        || openai_body
            .pointer("/input/0/content")
            .and_then(Value::as_str)
            != Some(EXPECTED_PI_1_8_0_PROMPT)
        || openai_body.get("store").and_then(Value::as_bool) != Some(false)
        || openai_body.get("stream").and_then(Value::as_bool) != Some(true)
        || openai_body
            .get("parallel_tool_calls")
            .and_then(Value::as_bool)
            != Some(true)
        || openai_body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            != Some("xhigh")
        || openai_body
            .pointer("/tools/0/strict")
            .and_then(Value::as_bool)
            != Some(false)
        || openai_body.get("prompt_cache_key").and_then(Value::as_str) != Some("sess-pi-1")
    {
        return Err(format!(
            "OpenAI Responses wire parity failed: {openai_body}"
        ));
    }
    let openai_max_body = openai::build_request_body(
        &openai_endpoint,
        openai::OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: "sess-pi-1",
            thinking: Thinking::Max,
            max_output_tokens: Some(32_000),
        },
        &prompt,
        &msgs,
        &specs,
    );
    if openai_max_body
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        != Some("max")
    {
        return Err(format!(
            "Pi OpenAI Thinking::Max clamped instead of 'max': {openai_max_body}"
        ));
    }
    if nanocode_backend_pi::default_max_output_tokens("gpt-6.2-astra") != 128_000
        || nanocode_backend_pi::default_max_output_tokens("gpt-6.2-sol") != 128_000
    {
        return Err("Pi GPT-6.2 default_max_output_tokens must be 128_000".to_owned());
    }
    let long_session = "s".repeat(96);
    let oai_clamped = openai::build_request_body(
        &openai_endpoint,
        openai::OpenAiRequestOptions {
            model: "gpt-6.2-sol",
            session_id: &long_session,
            thinking: Thinking::None,
            max_output_tokens: Some(4),
        },
        &prompt,
        &msgs,
        &specs,
    );
    if oai_clamped
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::len)
        != Some(64)
        || oai_clamped.get("max_output_tokens").and_then(Value::as_u64) != Some(16)
        || oai_clamped
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            != Some("none")
        || oai_clamped.get("include").is_some()
    {
        return Err(format!(
            "Pi OpenAI clamping/none-reasoning parity failed: {oai_clamped}"
        ));
    }
    let anth_opus46 = anthropic::build_request(
        "claude-opus-4-6",
        &prompt,
        &msgs,
        &specs,
        Thinking::Xhigh,
        64_000,
        false,
    );
    let anth_sonnet45 = anthropic::build_request(
        "claude-sonnet-4-5",
        &prompt,
        &msgs,
        &specs,
        Thinking::High,
        32_000,
        false,
    );
    let anth_haiku45 = anthropic::build_request(
        "claude-haiku-4-5",
        &prompt,
        &msgs,
        &specs,
        Thinking::High,
        16_000,
        false,
    );
    if anth_opus46
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        != Some("high")
        || anth_sonnet45
            .pointer("/thinking/type")
            .and_then(Value::as_str)
            != Some("enabled")
        || anth_sonnet45.get("output_config").is_some()
        || anth_sonnet45.get("context_management").is_some()
        || anth_haiku45.get("thinking").is_some()
    {
        return Err(format!(
            "Pi Anthropic model-aware thinking parity failed: opus46={anth_opus46} sonnet45={anth_sonnet45} haiku45={anth_haiku45}"
        ));
    }
    stats.wire_checks += 9;
    digest = fnv(digest, openai_body.to_string().as_bytes());
    digest = fnv(digest, openai_max_body.to_string().as_bytes());
    digest = fnv(digest, oai_clamped.to_string().as_bytes());

    let cp_format = PiCheckpointFormat;
    if cp_format.family() != HarnessFamily::new(FAMILY) {
        return Err("PiCheckpointFormat family mismatch".to_owned());
    }
    let payload =
        PiCheckpointPayload::new("gpt-6.2-astra".to_owned(), Thinking::Xhigh, msgs.clone());
    let val = payload.to_value();
    if !cp_format.owns(&val) || val.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err("PiCheckpointFormat owns() failed".to_owned());
    }
    let extract = PiExtract::new(HAND_TOOLS.iter().map(|s| (*s).to_owned()).collect());
    let model_resp = PiModelResponse {
        content: vec![PiContent::ToolCall {
            id: "tc_1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({ "command": "echo hi" }),
        }],
        usage: PiUsage {
            input_tokens: 100,
            cached_input_tokens: 50,
            cache_write_input_tokens: 0,
            output_tokens: 25,
            reasoning_output_tokens: 10,
        },
        stop_reason: Some("tool_use".to_owned()),
        reported_model: Some("gpt-6.2-astra".to_owned()),
        provider: None,
    };
    let raw_resp =
        RawValue::from_string(serde_json::to_string(&model_resp).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let extracted = extract.blocks(&raw_resp)?;
    let roundtrip = extract.response(&extracted.blocks)?;
    if roundtrip.get() != raw_resp.get() {
        return Err("PiExtract roundtrip mismatch".to_owned());
    }
    if extract.intended(&extracted.blocks, 1).map(|i| i.tool) != Some("bash".to_owned()) {
        return Err("PiExtract intended tool mismatch".to_owned());
    }
    stats.durability_checks += 3;

    let files = Arc::new(MemFiles::new());
    let shell = Arc::new(MockShell);
    let sse_turn_1 = concat!(
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_w1\",\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\",\\\"content\\\":\\\"hi pi\\\"}\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":20},\"output_tokens\":15,\"output_tokens_details\":{\"reasoning_tokens\":5}}}}\n\n",
    ).to_owned();
    let sse_turn_2 = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"All done!\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"All done!\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-6.2-astra\",\"status\":\"completed\",\"usage\":{\"input_tokens\":120,\"input_tokens_details\":{\"cached_tokens\":80},\"output_tokens\":8,\"output_tokens_details\":{\"reasoning_tokens\":0}}}}\n\n",
    ).to_owned();
    let sender = Arc::new(ScriptedOpenAiSender::new(vec![sse_turn_1, sse_turn_2]));
    let tools =
        host_tools(PathBuf::from("/workspace"), files.clone(), shell).map_err(|e| e.to_string())?;
    let harness = PiHarness::new()
        .openai(openai_endpoint)
        .sender(sender.clone())
        .workspace("/workspace")
        .tools(tools);

    let e2e_result = std::cell::RefCell::new(None);
    let step_probe = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let step_ref = Arc::clone(&step_probe);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, "pi_parity"));
    let task: Task<'_> = Box::pin(async {
        let res = async {
            use nanocode::pi::PiBuilder;
            let kv = SimSql::open(seed, clock);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let runtime = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store)
                .pi(harness)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let step = Arc::clone(&step_ref);
            step.store(1, std::sync::atomic::Ordering::Relaxed);
            let (agent, events) = runtime
                .spawn()
                .thinking(Thinking::High)
                .build()
                .await
                .map_err(|e| e.to_string())?;
            step.store(2, std::sync::atomic::Ordering::Relaxed);
            drop(events);
            let turn = agent
                .prompt("Write hello.txt")
                .await
                .map_err(|e| e.to_string())?;
            step.store(3, std::sync::atomic::Ordering::Relaxed);
            let result = turn.result().await.map_err(|e| e.to_string())?;
            step.store(4, std::sync::atomic::Ordering::Relaxed);
            let read_back = nanocode_backend_pi_tools::read::run(
                files.as_ref(),
                Path::new("/workspace"),
                &json!({ "path": "hello.txt" }),
            )
            .await?;
            let text = match read_back {
                ReadOutput::Text(t) => t,
                ReadOutput::Image { text, .. } => text,
            };
            let _ = agent.shutdown().await;
            Ok::<_, String>((result.final_message, text, sender.captured().len()))
        }
        .await;
        e2e_result.replace(Some(res));
    });
    let ended = executor.run(vec![task], Some(clock.now_ns() + 30_000_000_000));
    while !host::spawned().is_empty() {}
    let (final_msg, written_content, captured_len) =
        e2e_result.into_inner().ok_or_else(|| {
            format!(
                "PiHarness E2E task did not complete (ended={ended:?}, step={}, captured={})",
                step_probe.load(std::sync::atomic::Ordering::Relaxed),
                sender.captured().len()
            )
        })??;

    if final_msg != "All done!" || written_content != "hi pi" || captured_len != 2 {
        return Err(format!(
            "PiHarness E2E tool loop failed: final={final_msg:?} file={written_content:?} calls={captured_len}"
        ));
    }
    stats.tool_checks += 2;
    stats.durability_checks += 1;
    digest = fnv(digest, final_msg.as_bytes());

    // 10. PiExtract includes canonical HAND_TOOLS even when remote tools are uppercase-only,
    //     and PiFold replays ModelOut + EffectResult for mid-turn crash resume without duplicating User.
    {
        use nanocode_backend_pi::{
            PiContent, PiDecision, PiExtract, PiFold, PiModelResponse, PiUsage,
        };
        use nanocode_durability::facts::{
            BlockRef, Decision, DurableFold, EffectResult, Fact, Folded, Intent, IntentTarget,
            ModelOut,
        };
        use nanocode_gates::Extract;

        let extract = PiExtract::new(vec!["Bash".to_owned(), "Read".to_owned()]);
        let reply = PiModelResponse {
            content: vec![
                PiContent::ToolCall {
                    id: "call_1".to_owned(),
                    name: "bash".to_owned(),
                    arguments: serde_json::json!({"command": "echo hi"}),
                },
                PiContent::ToolCall {
                    id: "call_2".to_owned(),
                    name: "read".to_owned(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                },
            ],
            usage: PiUsage {
                input_tokens: 100,
                output_tokens: 25,
                cached_input_tokens: 40,
                cache_write_input_tokens: 0,
                reasoning_output_tokens: 10,
            },
            stop_reason: Some("tool_use".to_owned()),
            reported_model: Some("gpt-6.2-sol".to_owned()),
            provider: None,
        };
        let raw = serde_json::value::to_raw_value(&reply)
            .map_err(|e| format!("pi extract raw encode failed: {e}"))?;
        let extracted = extract
            .blocks(raw.as_ref())
            .map_err(|e| format!("PiExtract::blocks failed: {e}"))?;
        if extracted.blocks.len() != 3 {
            return Err(format!(
                "PiExtract::blocks expected 3 blocks (native + 2 tool_uses), got {}",
                extracted.blocks.len()
            ));
        }
        let intended0 = extract
            .intended(&extracted.blocks, 1)
            .ok_or_else(|| "PiExtract::intended(1) missing".to_owned())?;
        let intended1 = extract
            .intended(&extracted.blocks, 2)
            .ok_or_else(|| "PiExtract::intended(2) missing".to_owned())?;
        if intended0.tool != "bash"
            || intended0.block != 0
            || intended1.tool != "read"
            || intended1.block != 1
        {
            return Err(format!(
                "PiExtract::intended mismatch: ({}, {}) ({}, {})",
                intended0.tool, intended0.block, intended1.tool, intended1.block
            ));
        }

        let mut fold = PiFold::default();
        let f1 = Fact::Decision(Decision::Backend(PiDecision::TurnStarted {
            request_id: "req-1".to_owned(),
            prompt: vec![PiContent::Text {
                text: "fix bug".to_owned(),
            }],
            steers: Vec::new(),
        }));
        let f2: Fact<Box<serde_json::value::RawValue>, PiDecision> = Fact::ModelOut(ModelOut {
            turn: "req-1".to_owned(),
            response: raw,
            content: None,
            duration_ns: Some(1_000),
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        });
        let f3: Fact<Box<serde_json::value::RawValue>, PiDecision> = Fact::Intent(Intent {
            turn: Some("req-1".to_owned()),
            call_id: "call_1".to_owned(),
            tool: "bash".to_owned(),
            target: IntentTarget::ToolUse(BlockRef {
                model_out: 2,
                block: 0,
            }),
            cell: false,
        });
        let out1 = serde_json::value::to_raw_value(&serde_json::json!({
            "tool_name": "bash",
            "content": [{"type": "text", "text": "hi"}],
            "is_error": false,
            "success": true,
        }))
        .map_err(|e| e.to_string())?;
        let f4: Fact<Box<serde_json::value::RawValue>, PiDecision> =
            Fact::EffectResult(EffectResult {
                call_id: "call_1".to_owned(),
                output: out1,
                duration_ns: Some(500),
                status: Some("completed".to_owned()),
                tool: Some("bash".to_owned()),
                structured_result: None,
            });
        fold.apply(1, f1.seen()).map_err(|e| e.to_string())?;
        fold.apply(2, f2.seen()).map_err(|e| e.to_string())?;
        fold.apply(3, f3.seen()).map_err(|e| e.to_string())?;
        fold.apply(4, f4.seen()).map_err(|e| e.to_string())?;
        let pending = fold.pending_tool_calls();
        if fold.active_turn.as_deref() != Some("req-1")
            || fold.messages.len() != 3
            || pending.len() != 1
            || pending[0].id != "call_2"
        {
            return Err(format!(
                "PiFold mid-turn resume mismatch: active={:?} msgs={} pending={:?}",
                fold.active_turn,
                fold.messages.len(),
                pending
            ));
        }
        let _ = Folded::<PiFold>::default();
        stats.durability_checks += 2;
        digest = fnv(digest, b"pi_fold_mid_turn_resume_ok");
    }

    // 11. PiHarness Anthropic E2E: headless display=omitted, 128k max_tokens,
    //     stop_reason=max_tokens continuation (no fatal abort), and deadline reminder injection.
    {
        let sse_max_tokens = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":80,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"part 1 \"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":64000}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let sse_done = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":160,\"cache_read_input_tokens\":120,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"part 2 done\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let anth_sender = Arc::new(ScriptedOpenAiSender::new(vec![
            sse_max_tokens.to_owned(),
            sse_done.to_owned(),
        ]));
        let now_ms = nanocode_platform::unix_millis();
        // Deadline at 60% elapsed (40s remaining of 100s) triggers the 50% reminder immediately.
        let deadline = nanocode_backend_pi::Deadline::new(
            now_ms + 40_000,
            std::time::Duration::from_secs(100),
        );
        let anth_harness = PiHarness::new()
            .anthropic(nanocode_backend_pi::AnthropicEndpoint {
                base_url: "https://sim.anthropic.local".to_owned(),
                api_key: Some("sim-oat-key".to_owned()),
                subscription: true,
            })
            .anthropic_sender(anth_sender.clone())
            .headless(true)
            .deadline(deadline)
            .workspace("/workspace");

        let anth_result = std::cell::RefCell::new(None);
        let mut anth_exec = Executor::new(Arc::clone(clock), Rng::derive(seed, "pi_anth_e2e"));
        let anth_task: Task<'_> = Box::pin(async {
            let res = async {
                use nanocode::pi::PiBuilder;
                let kv = SimSql::open(seed.wrapping_add(17), clock);
                let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
                let runtime = nanocode::Nanocode::builder()
                    .runner_management(false)
                    .durability(store)
                    .pi(anth_harness)
                    .for_backend::<nanocode::pi::Pi>()
                    .model("claude-opus-5-5".to_owned())
                    .workspace("/workspace")
                    .build()
                    .map_err(|e| e.to_string())?;
                let (agent, events) = runtime
                    .spawn()
                    .thinking(Thinking::Max)
                    .build()
                    .await
                    .map_err(|e| e.to_string())?;
                drop(events);
                let turn = agent
                    .prompt("Solve task")
                    .await
                    .map_err(|e| e.to_string())?;
                let result = turn.result().await.map_err(|e| e.to_string())?;
                let _ = agent.shutdown().await;
                Ok::<_, String>(result.final_message)
            }
            .await;
            anth_result.replace(Some(res));
        });
        let _ = anth_exec.run(vec![anth_task], Some(clock.now_ns() + 30_000_000_000));
        while !host::spawned().is_empty() {}
        let final_msg = anth_result
            .into_inner()
            .ok_or_else(|| "PiHarness Anthropic E2E task did not complete".to_owned())??;
        let captured = anth_sender.captured();
        if final_msg != "part 2 done" || captured.len() != 2 {
            return Err(format!(
                "PiHarness max_tokens continuation failed: final={final_msg:?} calls={}",
                captured.len()
            ));
        }
        let req0 = &captured[0];
        let req1 = &captured[1];
        if req0.get("max_tokens").and_then(Value::as_u64) != Some(128_000)
            || req0.pointer("/thinking/display").and_then(Value::as_str) != Some("omitted")
            || req0
                .pointer("/output_config/effort")
                .and_then(Value::as_str)
                != Some("max")
            || req0
                .pointer("/context_management/edits/0/type")
                .and_then(Value::as_str)
                != Some("clear_thinking_20251015")
        {
            return Err(format!("PiHarness Anthropic wire parity failed: {req0}"));
        }
        let req0_str = req0.to_string();
        let req1_str = req1.to_string();
        if !req0_str.contains("Time limit:") || !req1_str.contains("Output token limit hit") {
            return Err(format!(
                "PiHarness deadline or max_tokens continuation prompt missing: req0_has_dl={} req1_has_cont={}",
                req0_str.contains("Time limit:"),
                req1_str.contains("Output token limit hit")
            ));
        }
        stats.wire_checks += 3;
        digest = fnv(digest, b"pi_anth_max_tokens_deadline_ok");
    }

    {
        use nanocode_backend_pi::google::{self, GoogleEndpoint, GoogleRequestOptions};
        let mut routed = ProviderKind::for_model("gemini-4-neon");
        if mutation == PiParityMutation::GoogleWireDrift {
            routed = ProviderKind::OpenAi;
        }
        if routed != ProviderKind::Google
            || ProviderKind::for_model("gemini-3-flash") != ProviderKind::Google
            || nanocode_backend_pi::default_context_window("gemini-4-neon") != 1_048_576
            || nanocode_backend_pi::default_max_output_tokens("gemini-4-neon") != 65_536
            || nanocode_backend_pi::default_context_window("gpt-5.4") != 500_000
            || nanocode_backend_pi::default_context_window("gpt-6.2-sol") != 500_000
        {
            return Err(format!(
                "Pi model routing/limits parity failed: routed={routed:?}"
            ));
        }
        if !nanocode_http::layer::retry::retryable_status_with_body(
            401,
            r#"authentication failed (status=503): {"error":"Too many concurrent requests"}"#,
        ) || !nanocode_http::layer::retry::retryable_status_with_body(401, "upstream overloaded")
            || !nanocode_http::layer::retry::retryable_status_with_body(
                403,
                "<!DOCTYPE html><html><head><title>Just a moment...</title></head><body>cf-ray</body></html>",
            )
            || !nanocode_http::layer::retry::retryable_status_with_body(
                403,
                "<html><head><title>Attention Required! | Cloudflare</title></head></html>",
            )
            || nanocode_http::layer::retry::retryable_status_with_body(
                401,
                r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
            )
            || nanocode_http::layer::retry::retryable_status_with_body(
                403,
                r#"{"error":{"type":"permission_error","message":"Forbidden"}}"#,
            )
        {
            return Err("HTTP transient 401/403 retry classification invariant failed".to_owned());
        }
        let google_msgs = vec![
            PiMessage::user_text("Inspect main.rs"),
            PiMessage::Assistant {
                content: vec![
                    PiContent::Thinking {
                        thinking: "checking file".to_owned(),
                        signature: Some("QUJDRA==".to_owned()),
                    },
                    PiContent::GoogleThoughtSignature {
                        signature: "RVZHSA==".to_owned(),
                        tool_call_id: Some("call_g1".to_owned()),
                    },
                    PiContent::ToolCall {
                        id: "call_g1".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "main.rs" }),
                    },
                ],
                model: Some("gemini-4-neon".to_owned()),
                provider: Some(ProviderKind::Google),
            },
            PiMessage::ToolResult {
                tool_call_id: "call_g1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![PiContent::Text {
                    text: "fn main() {}".to_owned(),
                }],
                is_error: false,
            },
        ];
        let const_tool = nanocode_backend_pi::PiToolSpec {
            name: "mode".to_owned(),
            description: "Select mode".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "kind": { "const": "fast" }
                }
            }),
        };
        let gbody = google::build_request_body(
            GoogleRequestOptions {
                model: "gemini-4-neon",
                thinking: Thinking::Xhigh,
                max_output_tokens: 65_536,
            },
            &prompt,
            &google_msgs,
            &[const_tool],
        );
        if gbody
            .pointer("/systemInstruction/parts/0/text")
            .and_then(Value::as_str)
            != Some(EXPECTED_PI_1_8_0_PROMPT)
            || gbody
                .pointer("/generationConfig/thinkingConfig/thinkingLevel")
                .and_then(Value::as_str)
                != Some("XHIGH")
            || gbody
                .pointer("/toolConfig/functionCallingConfig/mode")
                .and_then(Value::as_str)
                != Some("VALIDATED")
            || gbody.pointer(
                "/tools/0/functionDeclarations/0/parametersJsonSchema/properties/kind/enum",
            ) != Some(&json!(["fast"]))
            || gbody
                .pointer("/contents/1/parts/0/thoughtSignature")
                .and_then(Value::as_str)
                != Some("QUJDRA==")
            || gbody
                .pointer("/contents/1/parts/1/thoughtSignature")
                .and_then(Value::as_str)
                != Some("RVZHSA==")
            || gbody
                .pointer("/contents/2/parts/0/functionResponse/id")
                .and_then(Value::as_str)
                != Some("call_g1")
        {
            return Err(format!("Pi Google wire parity failed: {gbody}"));
        }
        let g25_body = google::build_request_body(
            GoogleRequestOptions {
                model: "gemini-2.5-pro",
                thinking: Thinking::High,
                max_output_tokens: 65_536,
            },
            "",
            &[PiMessage::user_text("hi")],
            &[],
        );
        if g25_body
            .pointer("/generationConfig/thinkingConfig/thinkingBudget")
            .and_then(Value::as_u64)
            != Some(32_768)
        {
            return Err(format!(
                "Pi Gemini 2.5 thinkingBudget parity failed: {g25_body}"
            ));
        }
        let g_sse = "data: {\"modelVersion\":\"gemini-4-neon\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"plan\",\"thoughtSignature\":\"QUJDRA==\"},{\"text\":\"Done!\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":120,\"cachedContentTokenCount\":40,\"candidatesTokenCount\":15,\"thoughtsTokenCount\":5}}\n\n";
        let parsed = google::parse_sse_stream(g_sse).map_err(|e| e.to_string())?;
        if parsed.text() != "Done!"
            || parsed.usage.input_tokens != 80
            || parsed.usage.cached_input_tokens != 40
            || parsed.usage.output_tokens != 20
            || parsed.usage.reasoning_output_tokens != 5
            || parsed.stop_reason.as_deref() != Some("stop")
        {
            return Err(format!("Pi Google SSE parse parity failed: {parsed:?}"));
        }
        let g_sender = Arc::new(ScriptedOpenAiSender::new(vec![g_sse.to_owned()]));
        let g_harness = PiHarness::new()
            .google(GoogleEndpoint {
                base_url: "https://sim.google.local/v1beta".to_owned(),
                api_key: Some("sim-google-key".to_owned()),
            })
            .google_sender(g_sender.clone())
            .workspace("/workspace");
        let g_result = std::cell::RefCell::new(None);
        let mut g_exec = Executor::new(Arc::clone(clock), Rng::derive(seed, "pi_google_e2e"));
        let g_task: Task<'_> = Box::pin(async {
            let res = async {
                use nanocode::pi::PiBuilder;
                let kv = SimSql::open(seed.wrapping_add(31), clock);
                let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
                let runtime = nanocode::Nanocode::builder()
                    .runner_management(false)
                    .durability(store)
                    .pi(g_harness)
                    .for_backend::<nanocode::pi::Pi>()
                    .model("gemini-4-neon".to_owned())
                    .workspace("/workspace")
                    .build()
                    .map_err(|e| e.to_string())?;
                let (agent, events) = runtime
                    .spawn()
                    .thinking(Thinking::High)
                    .build()
                    .await
                    .map_err(|e| e.to_string())?;
                drop(events);
                let turn = agent
                    .prompt("Hello Gemini")
                    .await
                    .map_err(|e| e.to_string())?;
                let result = turn.result().await.map_err(|e| e.to_string())?;
                let _ = agent.shutdown().await;
                Ok::<_, String>(result.final_message)
            }
            .await;
            g_result.replace(Some(res));
        });
        let _ = g_exec.run(vec![g_task], Some(clock.now_ns() + 30_000_000_000));
        while !host::spawned().is_empty() {}
        let g_final = g_result
            .into_inner()
            .ok_or_else(|| "PiHarness Google E2E task did not complete".to_owned())??;
        if g_final != "Done!" || g_sender.captured().len() != 1 {
            return Err(format!("PiHarness Google E2E failed: final={g_final:?}"));
        }
        stats.wire_checks += 4;
        digest = fnv(digest, gbody.to_string().as_bytes());
    }

    {
        use nanocode_backend_pi::driver::{
            build_compaction_prompt, build_turn_prefix_prompt, extract_file_ops,
            format_file_ops_xml, plan_compaction_split, truncate_tool_result_for_summary,
            validate_compaction_response,
        };
        let prior_summary = PiMessage::user_text(
            "The conversation history before this point was compacted into the following summary:

<summary>
## Goal
Ship parser

<read-files>
old.rs
</read-files>
</summary>",
        );
        let mut compact_msgs = vec![
            prior_summary,
            PiMessage::user_text("Continue work"),
            PiMessage::Assistant {
                content: vec![
                    PiContent::ToolCall {
                        id: "c1".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/a.rs" }),
                    },
                    PiContent::ToolCall {
                        id: "c2".to_owned(),
                        name: "edit".to_owned(),
                        arguments: json!({ "path": "src/a.rs" }),
                    },
                    PiContent::ToolCall {
                        id: "c3".to_owned(),
                        name: "read".to_owned(),
                        arguments: json!({ "path": "src/b.rs" }),
                    },
                ],
                model: Some("claude-opus-5-5".to_owned()),
                provider: Some(ProviderKind::Anthropic),
            },
            PiMessage::ToolResult {
                tool_call_id: "c1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![PiContent::Text {
                    text: "x".repeat(5_000),
                }],
                is_error: false,
            },
            PiMessage::Assistant {
                content: vec![PiContent::Text {
                    text: "Recent reply".to_owned(),
                }],
                model: Some("claude-opus-5-5".to_owned()),
                provider: Some(ProviderKind::Anthropic),
            },
        ];
        if mutation == PiParityMutation::CompactionDrift {
            compact_msgs.truncate(2);
        }
        let plan = plan_compaction_split(&compact_msgs, 50)
            .ok_or_else(|| "compaction split plan missing".to_owned())?;
        if plan.previous_summary.is_none() || plan.turn_start_idx != Some(1) {
            return Err(format!("compaction plan mismatch: {plan:?}"));
        }
        let update_prompt = build_compaction_prompt("new msgs", plan.previous_summary.as_deref());
        let prefix_prompt = build_turn_prefix_prompt("prefix msgs");
        if !update_prompt.contains("<previous-summary>")
            || !update_prompt.contains(nanocode_backend_pi::UPDATE_SUMMARIZATION_PROMPT)
            || !prefix_prompt.contains(nanocode_backend_pi::TURN_PREFIX_SUMMARIZATION_PROMPT)
        {
            return Err("compaction update/turn-prefix prompt mismatch".to_owned());
        }
        let ops = extract_file_ops(&compact_msgs[1..], plan.previous_summary.as_deref());
        let xml = format_file_ops_xml(&ops);
        if !xml.contains(
            "<read-files>
old.rs
src/b.rs
</read-files>",
        ) || !xml.contains(
            "<modified-files>
src/a.rs
</modified-files>",
        ) || xml.contains(
            "<read-files>
old.rs
src/a.rs",
        ) {
            return Err(format!("compaction file ops XML mismatch: {xml}"));
        }
        let trunc = truncate_tool_result_for_summary(&"a".repeat(3_500));
        if !trunc.ends_with("[... 1500 more characters truncated]") {
            return Err(format!(
                "compaction 2000-char tool truncation mismatch: {trunc}"
            ));
        }
        let length_resp = PiModelResponse {
            content: vec![PiContent::Text {
                text: "partial".to_owned(),
            }],
            usage: PiUsage::default(),
            stop_reason: Some("max_tokens".to_owned()),
            reported_model: None,
            provider: None,
        };
        if validate_compaction_response(&length_resp, "Summarization").is_ok() {
            return Err("compaction must reject max_tokens truncated summary".to_owned());
        }
        let uncached = anthropic::build_request_uncached(
            "claude-opus-5-5",
            nanocode_backend_pi::SUMMARIZATION_SYSTEM_PROMPT,
            &[PiMessage::user_text("summarize")],
            &[],
            Thinking::Low,
            4096,
            true,
            nanocode_backend_pi::AnthropicRequestOptions::default(),
        );
        if uncached.to_string().contains("cache_control") {
            return Err(format!(
                "uncached compaction request must omit cache_control: {uncached}"
            ));
        }
        stats.durability_checks += 4;
        digest = fnv(digest, xml.as_bytes());
    }

    {
        use nanocode::RuntimeBackend;
        use nanocode_backend_pi::{PiDecision, PiFold, default_thinking_for_model};
        use nanocode_durability::facts::{DurableFold, Fact, ModelOut};

        let harness_default = PiHarness::new().default_thinking();
        if harness_default.is_some()
            || default_thinking_for_model("claude-opus-5-5") != Thinking::Medium
            || default_thinking_for_model("claude-fable-5-2") != Thinking::Medium
            || default_thinking_for_model("claude-sonnet-5-5") != Thinking::Medium
            || default_thinking_for_model("claude-fable-5-5") != Thinking::High
            || default_thinking_for_model("gpt-6.2-astra") != Thinking::Medium
            || default_thinking_for_model("gemini-4-neon") != Thinking::High
            || default_thinking_for_model("gemini-4-argon") != Thinking::Medium
            || default_thinking_for_model("claude-haiku-4-5") != Thinking::None
        {
            return Err(format!(
                "Pi default_thinking parity failed: harness={harness_default:?}"
            ));
        }
        let reasoning_only = PiModelResponse {
            content: vec![PiContent::Thinking {
                thinking: "deep thought".to_owned(),
                signature: Some("sig_keep".to_owned()),
            }],
            usage: PiUsage::default(),
            stop_reason: Some("max_tokens".to_owned()),
            reported_model: Some("claude-opus-5-5".to_owned()),
            provider: None,
        };
        let raw = serde_json::value::to_raw_value(&reasoning_only).map_err(|e| e.to_string())?;
        let mut fold = PiFold::default();
        let fact: Fact<Box<serde_json::value::RawValue>, PiDecision> = Fact::ModelOut(ModelOut {
            turn: "req-r".to_owned(),
            response: raw,
            content: None,
            duration_ns: Some(100),
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        });
        fold.apply(1, fact.seen()).map_err(|e| e.to_string())?;
        let mut kept = fold.messages.len();
        if mutation == PiParityMutation::FoldReasoningDrift {
            kept = 0;
        }
        if kept != 1 {
            return Err(format!(
                "PiFold dropped reasoning-only assistant message: kept={kept}"
            ));
        }
        stats.durability_checks += 2;
        digest = fnv(digest, b"pi_fold_reasoning_default_thinking_ok");
    }

    {
        check_pi_cancel_on_admission(seed, clock, mutation)?;
        stats.durability_checks += 5;
        digest = fnv(digest, b"pi_cancel_on_admission_ok");
    }

    Ok((digest, stats))
}

struct PiNoTools;

impl nanocode_gates::Tools for PiNoTools {
    fn effect(&self, _tool: &str) -> nanocode_turnlog::EffectClass {
        nanocode_turnlog::EffectClass::External
    }
}

struct GatedOpenAiSender {
    entered: Arc<nanocode_sync::Signal>,
    release: Arc<nanocode_sync::Signal>,
    reply: String,
    calls: std::sync::atomic::AtomicU64,
}

impl Sender for GatedOpenAiSender {
    fn send(&self, _request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.entered.fire();
            self.release.wait().await;
            let mut headers = HeaderMap::new();
            headers.insert(
                nanocode_http::header::CONTENT_TYPE,
                nanocode_http::header::HeaderValue::from_static("text/event-stream"),
            );
            let body = self.reply.clone();
            Ok(Response::new(
                StatusCode::OK,
                headers,
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(body.into_bytes()) },
                )),
            ))
        })
    }
}

fn check_pi_cancel_on_admission(
    seed: u64,
    clock: &Arc<Clock>,
    mutation: PiParityMutation,
) -> Result<(), String> {
    use nanocode::pi::PiBuilder;
    use nanocode_agent_core::events::AgentEventKind;
    use nanocode_agent_core::{NanocodeError, PromptRequest};
    use nanocode_backend_pi::{PiDecision, PiFold};
    use nanocode_durability::facts::{
        BlockRef, Decision, Fact, FactLogs, Folded, Intent, IntentTarget, ModelOut, commit_fact,
        fold_facts,
    };
    use nanocode_gatelog::{Codec, MemoryGates, ThinkingRetention};
    use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, SharedGates, Window};

    nanocode_backend_pi::sim::mutate(
        if mutation == PiParityMutation::CancelAdmissionCorruptsState {
            nanocode_backend_pi::sim::Mutation::CancelAdmissionCorruptsState
        } else {
            nanocode_backend_pi::sim::Mutation::None
        },
    );

    let sse_done = concat!(
        r#"data: {"type":"response.output_text.delta","delta":"All done!"}"#,
        "\n\n",
        r#"data: {"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"All done!"}]}}"#,
        "\n\n",
        r#"data: {"type":"response.completed","response":{"model":"gpt-6.2-astra","status":"completed","usage":{"input_tokens":40,"input_tokens_details":{"cached_tokens":0},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":0}}}}"#,
        "\n\n",
    )
    .to_owned();

    let result_cell = std::cell::RefCell::new(None);
    let mut executor = Executor::new(
        Arc::clone(clock),
        Rng::derive(seed, "pi_cancel_on_admission"),
    );
    let task: Task<'_> = Box::pin(async {
        let res: Result<(), String> = async {
            let openai_endpoint = OpenAiEndpoint {
                base_url: "https://api.openai.com/v1".to_owned(),
                api_key: Some("test-key".to_owned()),
                subscription: false,
                model_prefix: None,
            };

            let gates = Arc::new(MemoryGates::new());
            let facts = Arc::new(GateFacts::new(GateConfig {
                store: Arc::clone(&gates) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: Default::default(),
                    seen: Window::Turns(8),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(PiExtract::new(
                    HAND_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
                )),
                tools: Arc::new(PiNoTools),
                workspace: None,
            }));
            let store = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
                .map_err(|e| e.to_string())?;
            let files = Arc::new(MemFiles::new());
            let sender = Arc::new(ScriptedOpenAiSender::new(vec![sse_done.clone()]));
            let tools = host_tools(PathBuf::from("/workspace"), files, Arc::new(MockShell))
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .openai(openai_endpoint.clone())
                .sender(sender.clone())
                .workspace("/workspace")
                .tools(tools);
            let runtime = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store)
                .pi(harness)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent, mut turn_events) = runtime
                .spawn()
                .session_id("pi-fresh-session")
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let turn = agent
                .prompt(
                    PromptRequest::new("never run")
                        .request_id("pi-fresh-cancel")
                        .cancel_on_admission(),
                )
                .await
                .map_err(|e| e.to_string())?;
            match turn.result().await {
                Err(NanocodeError::TurnCancelled) => {}
                other => {
                    return Err(format!(
                        "fresh Pi cancel_on_admission ended {other:?}, expected TurnCancelled"
                    ));
                }
            }
            let mut saw_started = false;
            let mut saw_failed_cancelled = false;
            while let Some(ev) = turn_events.try_recv() {
                if ev.kind == AgentEventKind::RunStarted {
                    saw_started = true;
                }
                if ev.kind == AgentEventKind::RunFailed
                    && serde_json::from_str::<Value>(ev.payload.get())
                        .ok()
                        .and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
                        .as_deref()
                        == Some("cancelled")
                {
                    saw_failed_cancelled = true;
                }
            }
            if saw_started || !saw_failed_cancelled {
                return Err(format!(
                    "fresh Pi cancel_on_admission events wrong: started={saw_started} failed_cancelled={saw_failed_cancelled}"
                ));
            }
            if !sender.captured().is_empty() {
                return Err("fresh Pi cancel_on_admission called the model".to_owned());
            }
            let fresh_log = facts.scoped("pi-fresh-session", true);
            let folded = fold_facts::<PiFold>(fresh_log.as_ref())
                .await
                .map_err(|e| e.to_string())?;
            if folded.state().active_turn.is_some() || !folded.state().messages.is_empty() {
                return Err(format!(
                    "fresh Pi cancel_on_admission mutated FactLog: active={:?} msgs={}",
                    folded.state().active_turn,
                    folded.state().messages.len()
                ));
            }
            let _ = agent.shutdown().await;

            let resume_session = "pi-resume-session";
            let resume_req = "pi-resumed-cancel";
            let resume_log = facts.scoped(resume_session, true);
            let pending_reply = PiModelResponse {
                content: vec![PiContent::ToolCall {
                    id: "call_pending".to_owned(),
                    name: "bash".to_owned(),
                    arguments: json!({ "command": "echo hi" }),
                }],
                usage: PiUsage::default(),
                stop_reason: Some("tool_use".to_owned()),
                reported_model: Some("gpt-6.2-astra".to_owned()),
                provider: None,
            };
            let raw_pending =
                serde_json::value::to_raw_value(&pending_reply).map_err(|e| e.to_string())?;
            let (folded, _) = commit_fact(
                resume_log.as_ref(),
                Folded::<PiFold>::default(),
                Fact::Decision(Decision::Backend(PiDecision::TurnStarted {
                    request_id: resume_req.to_owned(),
                    prompt: vec![PiContent::Text {
                        text: "run tool".to_owned(),
                    }],
                    steers: Vec::new(),
                })),
            )
            .await
            .map_err(|e| e.to_string())?;
            let (folded, model_seq) = commit_fact(
                resume_log.as_ref(),
                folded,
                Fact::ModelOut(ModelOut {
                    turn: resume_req.to_owned(),
                    response: raw_pending,
                    content: None,
                    duration_ns: Some(100),
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                    replayed: false,
                }),
            )
            .await
            .map_err(|e| e.to_string())?;
            let _ = commit_fact(
                resume_log.as_ref(),
                folded,
                Fact::Intent(Intent {
                    turn: Some(resume_req.to_owned()),
                    call_id: "call_pending".to_owned(),
                    tool: "bash".to_owned(),
                    target: IntentTarget::ToolUse(BlockRef {
                        model_out: model_seq,
                        block: 0,
                    }),
                    cell: false,
                }),
            )
            .await
            .map_err(|e| e.to_string())?;

            let store2 = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
                .map_err(|e| e.to_string())?;
            let sender2 = Arc::new(ScriptedOpenAiSender::new(vec![sse_done.clone()]));
            let tools2 = host_tools(
                PathBuf::from("/workspace"),
                Arc::new(MemFiles::new()),
                Arc::new(MockShell),
            )
            .map_err(|e| e.to_string())?;
            let harness2 = PiHarness::new()
                .openai(openai_endpoint.clone())
                .sender(sender2.clone())
                .workspace("/workspace")
                .tools(tools2);
            let runtime2 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store2)
                .pi(harness2)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent2, _events2) = runtime2
                .spawn()
                .session_id(resume_session)
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let resumed_turn = agent2
                .prompt(
                    PromptRequest::new("run tool")
                        .request_id(resume_req)
                        .cancel_on_admission(),
                )
                .await
                .map_err(|e| e.to_string())?;
            match resumed_turn.result().await {
                Err(NanocodeError::TurnCancelled) => {}
                other => {
                    return Err(format!(
                        "resumed Pi cancel_on_admission ended {other:?}, expected TurnCancelled"
                    ));
                }
            }
            if !sender2.captured().is_empty() {
                return Err("resumed Pi cancel_on_admission called the model".to_owned());
            }
            let folded_after = fold_facts::<PiFold>(resume_log.as_ref())
                .await
                .map_err(|e| e.to_string())?;
            if folded_after.state().active_turn.is_some()
                || !folded_after.state().pending_tool_calls().is_empty()
            {
                return Err(format!(
                    "resumed Pi cancel_on_admission left FactLog open: active={:?} pending={:?}",
                    folded_after.state().active_turn,
                    folded_after.state().pending_tool_calls()
                ));
            }
            let next_result = agent2
                .prompt(PromptRequest::new("follow up").request_id("pi-after-cancel"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            if next_result.final_message != "All done!" {
                return Err(format!(
                    "Pi turn after resumed cancel returned {:?}",
                    next_result.final_message
                ));
            }
            let _ = agent2.shutdown().await;

            let entered = Arc::new(nanocode_sync::Signal::new());
            let release = Arc::new(nanocode_sync::Signal::new());
            let gated_sender = Arc::new(GatedOpenAiSender {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                reply: sse_done.clone(),
                calls: std::sync::atomic::AtomicU64::new(0),
            });
            let tools3 = host_tools(
                PathBuf::from("/workspace"),
                Arc::new(MemFiles::new()),
                Arc::new(MockShell),
            )
            .map_err(|e| e.to_string())?;
            let harness3 = PiHarness::new()
                .openai(openai_endpoint.clone())
                .sender(gated_sender.clone())
                .workspace("/workspace")
                .tools(tools3);
            let kv3 = SimSql::open(seed, clock);
            let store3 = nanocode::session_store(kv3.store()).map_err(|e| e.to_string())?;
            let runtime3 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store3)
                .pi(harness3)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent3, mut busy_events) = runtime3
                .spawn()
                .session_id("pi-busy-session")
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let running = agent3
                .prompt(PromptRequest::new("first").request_id("pi-running"))
                .await
                .map_err(|e| e.to_string())?;
            let running_control = running.control();
            entered.wait().await;
            let busy_cancel = agent3
                .prompt(
                    PromptRequest::new("second")
                        .request_id("pi-busy-cancel")
                        .cancel_on_admission(),
                )
                .await
                .map_err(|e| format!("busy Pi cancel_on_admission rejected: {e}"))?;
            match busy_cancel.result().await {
                Err(NanocodeError::TurnCancelled) => {}
                other => {
                    return Err(format!(
                        "busy Pi cancel_on_admission ended {other:?}, expected TurnCancelled"
                    ));
                }
            }
            let mut saw_busy_failed = false;
            while let Some(ev) = busy_events.try_recv() {
                if ev.kind == AgentEventKind::RunFailed
                    && serde_json::from_str::<Value>(ev.payload.get())
                        .ok()
                        .and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
                        .as_deref()
                        == Some("cancelled")
                {
                    saw_busy_failed = true;
                }
            }
            if !saw_busy_failed {
                return Err("busy Pi cancel_on_admission emitted no RunFailed cancelled".to_owned());
            }
            release.fire();
            let first_done = running
                .result()
                .await
                .map_err(|e| format!("running turn failed: {e}"))?;
            if first_done.final_message != "All done!" {
                return Err(format!(
                    "running Pi turn ended with {:?}",
                    first_done.final_message
                ));
            }
            if gated_sender.calls.load(std::sync::atomic::Ordering::Acquire) != 1 {
                return Err("busy Pi cancel_on_admission made an extra model call".to_owned());
            }
            match running_control.steer("too late").await {
                Err(NanocodeError::TurnNotSteerable) => {}
                other => {
                    return Err(format!(
                        "idle Pi steer returned {other:?}, expected TurnNotSteerable"
                    ));
                }
            }
            let _ = agent3.shutdown().await;

            let sd_entered = Arc::new(nanocode_sync::Signal::new());
            let sd_release = Arc::new(nanocode_sync::Signal::new());
            let sd_sender = Arc::new(GatedOpenAiSender {
                entered: Arc::clone(&sd_entered),
                release: Arc::clone(&sd_release),
                reply: sse_done.clone(),
                calls: std::sync::atomic::AtomicU64::new(0),
            });
            let tools4 = host_tools(
                PathBuf::from("/workspace"),
                Arc::new(MemFiles::new()),
                Arc::new(MockShell),
            )
            .map_err(|e| e.to_string())?;
            let store4 = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
                .map_err(|e| e.to_string())?;
            let harness4 = PiHarness::new()
                .openai(openai_endpoint.clone())
                .sender(sd_sender)
                .workspace("/workspace")
                .tools(tools4);
            let runtime4 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store4)
                .pi(harness4)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent4, _events4) = runtime4
                .spawn()
                .session_id("pi-shutdown-session")
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let sd_turn = agent4
                .prompt(PromptRequest::new("interrupted by shutdown").request_id("pi-sd-req"))
                .await
                .map_err(|e| e.to_string())?;
            sd_entered.wait().await;
            agent4.shutdown().await.map_err(|e| e.to_string())?;
            match sd_turn.result().await {
                Err(NanocodeError::TurnCancelled) => {}
                other => {
                    return Err(format!(
                        "Pi shutdown turn ended {other:?}, expected TurnCancelled"
                    ));
                }
            }
            let sd_log = facts.scoped("pi-shutdown-session", true);
            let sd_folded = fold_facts::<PiFold>(sd_log.as_ref())
                .await
                .map_err(|e| e.to_string())?;
            if sd_folded.state().active_turn.as_deref() != Some("pi-sd-req") {
                return Err(format!(
                    "Pi shutdown closed active_turn in FactLog: {:?}",
                    sd_folded.state().active_turn
                ));
            }

            let mc_entered = Arc::new(nanocode_sync::Signal::new());
            let mc_release = Arc::new(nanocode_sync::Signal::new());
            let mc_sender = Arc::new(GatedOpenAiSender {
                entered: Arc::clone(&mc_entered),
                release: Arc::clone(&mc_release),
                reply: sse_done,
                calls: std::sync::atomic::AtomicU64::new(0),
            });
            let tools5 = host_tools(
                PathBuf::from("/workspace"),
                Arc::new(MemFiles::new()),
                Arc::new(MockShell),
            )
            .map_err(|e| e.to_string())?;
            let store5 = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
                .map_err(|e| e.to_string())?;
            let harness5 = PiHarness::new()
                .openai(openai_endpoint)
                .sender(mc_sender)
                .workspace("/workspace")
                .tools(tools5);
            let runtime5 = nanocode::Nanocode::builder()
                .runner_management(false)
                .durability(store5)
                .pi(harness5)
                .for_backend::<nanocode::pi::Pi>()
                .model("gpt-6.2-astra".to_owned())
                .workspace("/workspace")
                .build()
                .map_err(|e| e.to_string())?;
            let (agent5, _events5) = runtime5
                .spawn()
                .session_id("pi-midcancel-session")
                .build()
                .await
                .map_err(|e| e.to_string())?;
            let mc_turn = agent5
                .prompt(PromptRequest::new("cancelled mid-run").request_id("pi-mc-req"))
                .await
                .map_err(|e| e.to_string())?;
            let mc_control = mc_turn.control();
            mc_entered.wait().await;
            mc_control.cancel().await.map_err(|e| e.to_string())?;
            match mc_control.steer("during cancel").await {
                Err(NanocodeError::TurnNotSteerable) => {}
                other => {
                    return Err(format!(
                        "cancelling Pi steer returned {other:?}, expected TurnNotSteerable"
                    ));
                }
            }
            match mc_turn.result().await {
                Err(NanocodeError::TurnCancelled) => {}
                other => {
                    return Err(format!(
                        "Pi mid-run cancel ended {other:?}, expected TurnCancelled"
                    ));
                }
            }
            let mc_log = facts.scoped("pi-midcancel-session", true);
            let mc_folded = fold_facts::<PiFold>(mc_log.as_ref())
                .await
                .map_err(|e| e.to_string())?;
            if mc_folded.state().active_turn.is_some() {
                return Err(format!(
                    "Pi mid-run cancel left active_turn open in FactLog: {:?}",
                    mc_folded.state().active_turn
                ));
            }
            let _ = agent5.shutdown().await;
            Ok(())
        }
        .await;
        result_cell.replace(Some(res));
    });
    let ended = executor.run(vec![task], Some(clock.now_ns() + 30_000_000_000));
    while !host::spawned().is_empty() {}
    nanocode_backend_pi::sim::mutate(nanocode_backend_pi::sim::Mutation::None);
    result_cell
        .into_inner()
        .ok_or_else(|| format!("Pi cancel_on_admission task did not complete (ended={ended:?})"))?
}

pub fn judge(
    seed: u64,
    mutation: PiParityMutation,
    twice: bool,
    verbose: bool,
    totals: &mut PiParityStats,
) -> Option<String> {
    let first = run_checks(seed, mutation);
    match first {
        Ok((digest, stats)) => {
            totals.add(&stats);
            if verbose {
                println!("seed {seed} digest {digest:016x} pi_parity stats={stats:?}");
            }
            if !twice {
                return None;
            }
            match run_checks(seed, mutation) {
                Ok((second_digest, _)) if second_digest == digest => None,
                Ok((second_digest, _)) => Some(format!(
                    "pi_parity :: nondeterminism: digest {digest:016x} then {second_digest:016x}"
                )),
                Err(error) => Some(format!("pi_parity :: {error}")),
            }
        }
        Err(error) => Some(format!("pi_parity :: {error}")),
    }
}

pub fn replay(seed: u64, mutation: PiParityMutation) -> String {
    let mut command = format!("nanocode-sim --scenario pi_parity --seed {seed}");
    if mutation != PiParityMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: PiParityMutation,
    totals: &PiParityStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=pi_parity mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        PiParityMutation::None if failed == 0 => ExitCode::SUCCESS,
        PiParityMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
