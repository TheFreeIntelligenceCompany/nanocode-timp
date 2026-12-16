use std::{ops::Range, process::ExitCode, sync::Arc};

use nanocode::claude::{
    CacheControl, CacheTtl, ClaudeToolSpec, ContentBlock, Effort, FrozenWireProfile, Message,
    MessageLayout, MessagesRequest, OutputConfig, Role, ToolDefinition as ClaudeToolDef,
    ToolResultContent, WireCache, check_cache_ttl, messages_headers,
};
use nanocode_backend_codex::{
    builtin_tools::StandardTool,
    client::{
        __private::{ManagedSessionState, final_message_for_sim, shared_request_prefix},
        ContentItem, MessagePhase, MessageRole, Model, ModelConfig, ResponseItem, Thinking,
        ToolDefinition as CodexToolDef,
        responses::{RequestProfile, ResponsesInput, render_json_for_sim},
        transport::host::HostConnectRequest,
    },
    developer_context_for_sim,
};
use nanocode_http::types::header::HeaderMap;
use serde_json::{Value, json};

use crate::{
    executor::Clock,
    host,
    rng::{FNV_OFFSET, Rng, fnv},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessBisectMutation {
    None,
    DropColdThinkingMax,
    InPlaceToolResultMutation,
    StringifyImageAsText,
    RefusalSurfaceDrift,
    EarlyStopWithoutTool,
    ResetPersistentBudget,
    AllowUltraForPersistent,
}

impl HarnessBisectMutation {
    const ALL: &[Self] = &[
        Self::DropColdThinkingMax,
        Self::InPlaceToolResultMutation,
        Self::StringifyImageAsText,
        Self::RefusalSurfaceDrift,
        Self::EarlyStopWithoutTool,
        Self::ResetPersistentBudget,
        Self::AllowUltraForPersistent,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "drop_cold_thinking_max" => Some(Self::DropColdThinkingMax),
            "in_place_tool_result_mutation" => Some(Self::InPlaceToolResultMutation),
            "stringify_image_as_text" => Some(Self::StringifyImageAsText),
            "refusal_surface_drift" => Some(Self::RefusalSurfaceDrift),
            "early_stop_without_tool" => Some(Self::EarlyStopWithoutTool),
            "reset_persistent_budget" => Some(Self::ResetPersistentBudget),
            "allow_ultra_for_persistent" => Some(Self::AllowUltraForPersistent),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::DropColdThinkingMax => "drop_cold_thinking_max",
            Self::InPlaceToolResultMutation => "in_place_tool_result_mutation",
            Self::StringifyImageAsText => "stringify_image_as_text",
            Self::RefusalSurfaceDrift => "refusal_surface_drift",
            Self::EarlyStopWithoutTool => "early_stop_without_tool",
            Self::ResetPersistentBudget => "reset_persistent_budget",
            Self::AllowUltraForPersistent => "allow_ultra_for_persistent",
        }
    }

    pub fn names() -> String {
        Self::ALL
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[derive(Clone, Debug, Default)]
pub struct HarnessBisectStats {
    pub seeds: u64,
    pub thinking_checks: u64,
    pub cache_turns: u64,
    pub image_checks: u64,
    pub refusal_surface_checks: u64,
    pub early_stop_checks: u64,
}

impl HarnessBisectStats {
    pub fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.thinking_checks += other.thinking_checks;
        self.cache_turns += other.cache_turns;
        self.image_checks += other.image_checks;
        self.refusal_surface_checks += other.refusal_surface_checks;
        self.early_stop_checks += other.early_stop_checks;
    }
}

struct Outcome {
    digest: u64,
    wrong: Option<String>,
    stats: HarnessBisectStats,
    shape: String,
}

fn claude_tools() -> Vec<ClaudeToolSpec> {
    vec![
        ClaudeToolSpec::Client(ClaudeToolDef {
            name: "Bash".to_owned(),
            description: Arc::from("Run shell commands."),
            input_schema: json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            })
            .into(),
            defer_loading: false,
            strict: Some(false),
            cache_control: None,
        }),
        ClaudeToolSpec::Client(ClaudeToolDef {
            name: "Read".to_owned(),
            description: Arc::from("Read files and images."),
            input_schema: json!({
                "type": "object",
                "properties": {"file_path": {"type": "string"}},
                "required": ["file_path"]
            })
            .into(),
            defer_loading: false,
            strict: Some(false),
            cache_control: None,
        }),
    ]
}

fn strip_cache_control(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            for child in map.values_mut() {
                strip_cache_control(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_cache_control(item);
            }
        }
        _ => {}
    }
}

fn check_thinking_propagation(
    seed: u64,
    mutation: HarnessBisectMutation,
    stats: &mut HarnessBisectStats,
    digest: &mut u64,
) -> Result<(), String> {
    let claude_phases = ["cold", "warm-reuse", "queued", "hibernation-resume"];
    let session = format!("sim-hb-thinking-{seed}");
    let profile = FrozenWireProfile::for_sim(false, session.clone());
    let cache = WireCache::default();

    for (index, phase) in claude_phases.iter().enumerate() {
        let effort = if mutation == HarnessBisectMutation::DropColdThinkingMax && index == 0 {
            None
        } else {
            Some(Effort::Max)
        };
        let mut request = MessagesRequest {
            model: "claude-opus-5-5".to_owned(),
            max_tokens: 4096,
            cache_control: Some(CacheControl::ephemeral()),
            output_config: effort.map(|effort| OutputConfig {
                effort: Some(effort),
                format: None,
            }),
            speed: None,
            tool_choice: None,
            thinking: Some(json!({"type": "adaptive"})),
            context_management: None,
            compaction: None,
            diagnostics: None,
            system: Some(Arc::new(json!([
                {"type": "text", "text": format!("Thinking check {seed}")}
            ]))),
            messages: Vec::new(),
            container: None,
            tools: claude_tools(),
            effort_updates: true,
        };
        request
            .cache_prefix_with(MessageLayout::default(), false)
            .map_err(|error| format!("claude cache_prefix_with failed: {error}"))?;
        let messages = vec![Message::text(
            Role::User,
            format!("phase={phase} seed={seed}"),
        )];
        let wire = profile
            .view()
            .prepare_cached_wire(&request, &messages, true, Some(&cache))
            .map_err(|error| format!("claude prepare_cached_wire failed: {error}"))?;
        let body: Value = serde_json::from_str(wire.body())
            .map_err(|error| format!("claude wire json failed: {error}"))?;
        let wire_effort = body
            .get("output_config")
            .and_then(|cfg| cfg.get("effort"))
            .and_then(Value::as_str);
        if wire_effort != Some("max") {
            return Err(format!(
                "claude thinking=max lost on phase={phase}: output_config.effort={wire_effort:?}"
            ));
        }
        stats.thinking_checks += 1;
        *digest = fnv(*digest, wire.body().as_bytes());
    }

    let codex_models = [Model::Astra62, Model::Sol62];
    for model in codex_models {
        let mut cfg = ModelConfig::for_sim(model);
        cfg.thinking = if mutation == HarnessBisectMutation::DropColdThinkingMax {
            Thinking::Low
        } else {
            Thinking::Max
        };
        let tools: Vec<CodexToolDef> = [
            StandardTool::ExecCommand,
            StandardTool::WriteStdin,
            StandardTool::ApplyPatch,
        ]
        .into_iter()
        .map(StandardTool::definition)
        .collect();
        let prefix = shared_request_prefix("hb-thinking-key", tools, "Codex thinking guard")
            .map_err(|error| format!("codex shared_request_prefix failed: {error}"))?;
        let req_profile = RequestProfile::new(
            format!("sim-codex-thinking-{seed}"),
            "hb-thinking-key",
            prefix,
        );
        let conv = ManagedSessionState::new(vec![
            ResponseItem::message(
                MessageRole::User,
                [ContentItem::InputText {
                    text: format!("verify thinking=max seed={seed}").into_boxed_str(),
                }],
            ),
            ResponseItem::configuration_update(model.wire_thinking(cfg.thinking)),
        ]);
        let req_hist = conv.generation_request();
        let canonical = ResponsesInput::history(req_profile.prefix(), req_hist.full(), None);
        let wire = render_json_for_sim(&cfg, model, canonical, None, &req_profile)
            .map_err(|error| format!("codex render_json_for_sim failed: {error}"))?;
        let has_max_update = wire
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("type").and_then(Value::as_str) == Some("configuration_update")
                        && item
                            .get("reasoning")
                            .and_then(|r| r.get("effort"))
                            .and_then(Value::as_str)
                            == Some("max")
                })
            });
        if cfg.thinking != Thinking::Max || !has_max_update {
            return Err(format!(
                "codex thinking=max lost for model={}: cfg={:?} wire_max={has_max_update}",
                model.as_str(),
                cfg.thinking
            ));
        }
        stats.thinking_checks += 1;
        *digest = fnv(*digest, wire.to_string().as_bytes());
    }
    Ok(())
}

fn check_persistent_budget(seed: u64, mutation: HarnessBisectMutation) -> Result<(), String> {
    use nanocode_backend_codex::sim::{BudgetPhase, persistent_budget_update};
    use std::time::{Duration, UNIX_EPOCH};

    let budget = ModelConfig::persistent_turn_budget(Model::Astra63)
        .ok_or("Astra 6.3 lost its persistent budget")?;
    let refresh = u64::from(
        budget
            .effective_refresh_interval_seconds()
            .ok_or("Astra 6.3 lost its budget refresh")?,
    );
    let start = UNIX_EPOCH + Duration::from_secs(seed % u64::from(u32::MAX));
    let update = |history: &[ResponseItem], phase, elapsed, active| {
        persistent_budget_update(
            budget,
            active,
            history.iter(),
            phase,
            start + Duration::from_secs(elapsed),
        )
        .map_err(|error| error.to_string())
    };
    let other = ResponseItem::message(
        MessageRole::Developer,
        [ContentItem::input_text(
            "<developer_instructions>Other instructions</developer_instructions>",
        )],
    );
    let first = update(&[], BudgetPhase::Start, 0, true)?.ok_or("no initial persistent budget")?;
    let encoded = serde_json::to_vec(&first).map_err(|error| error.to_string())?;
    let restored = serde_json::from_slice(&encoded).map_err(|error| error.to_string())?;
    let ResponseItem::Message { content, .. } = &first else {
        return Err("the persistent budget must be a developer message".into());
    };
    let [ContentItem::InputText { text }] = content.as_slice() else {
        return Err("expected a single budget text block".into());
    };
    let changed =
        |text| ResponseItem::message(MessageRole::Developer, [ContentItem::input_text(text)]);
    let legacy = changed(text.replace(&budget.instructions, "earlier instructions"));
    if update(&[legacy], BudgetPhase::Continue, refresh - 1, true)?.is_some() {
        return Err("a change to the instructions reset the deadline".into());
    }
    let malformed = changed(text.replace(" UTC", " invalid"));
    if update(&[malformed], BudgetPhase::Continue, 0, true).is_ok() {
        return Err("an invalid stored deadline was silently replaced".into());
    }
    let history = [restored, other];
    if update(&history, BudgetPhase::Continue, refresh - 1, true)?.is_some() {
        return Err("a resumed request renewed its deadline early".into());
    }
    let source = if mutation == HarnessBisectMutation::ResetPersistentBudget {
        &[][..]
    } else {
        history.as_slice()
    };
    let compacted = update(source, BudgetPhase::Compact, refresh - 1, true)?
        .ok_or("compaction dropped the persistent budget")?;
    if serde_json::to_vec(&compacted).map_err(|error| error.to_string())? != encoded {
        return Err("compaction after resume reset the persistent deadline".into());
    }
    let renewal = update(&[compacted], BudgetPhase::Continue, refresh, true)?
        .ok_or("missed the first persistent renewal")?;
    let renewed = [first, renewal];
    let compacted = update(&renewed, BudgetPhase::Compact, refresh + 1, true)?;
    let expected = update(&[], BudgetPhase::Start, refresh, true)?;
    if serde_json::to_value(compacted).map_err(|error| error.to_string())?
        != serde_json::to_value(expected).map_err(|error| error.to_string())?
    {
        return Err("compaction lost the renewed persistent deadline".into());
    }
    let removed = update(&renewed, BudgetPhase::Continue, refresh + 1, false)?
        .ok_or("switching out of persistent mode kept the previous budget")?;
    if update(&[removed], BudgetPhase::Continue, refresh + 2, false)?.is_some() {
        return Err("persistent removal was not idempotent".into());
    }
    Ok(())
}

fn check_persistent_policy(mutation: HarnessBisectMutation) -> Result<(), String> {
    use nanocode_subagents::SpawnPolicy;
    let policy = SpawnPolicy {
        max_thinking: Some(Thinking::Persistent),
        ..SpawnPolicy::default()
    };
    let mut offered = policy.offered_thinking();
    if mutation == HarnessBisectMutation::AllowUltraForPersistent {
        offered.push(Thinking::Ultra);
    }
    for thinking in Thinking::ALL {
        let expected = !matches!(thinking, Thinking::None | Thinking::Ultra);
        if offered.contains(&thinking) != expected
            || policy.admit_thinking(thinking).is_ok() != expected
        {
            return Err(format!(
                "persistent subagent policy misclassified {thinking}"
            ));
        }
    }
    for (mode, other) in [
        (Thinking::Ultra, Thinking::Persistent),
        (Thinking::Persistent, Thinking::Ultra),
    ] {
        let only = SpawnPolicy {
            min_thinking: Some(mode),
            max_thinking: Some(mode),
            ..SpawnPolicy::default()
        };
        if only.offered_thinking() != [mode] || only.admit_thinking(other).is_ok() {
            return Err(format!("{mode} and {other} are distinct opt-ins"));
        }
    }
    Ok(())
}

fn check_append_only_cache_prefix(
    seed: u64,
    rng: &mut Rng,
    mutation: HarnessBisectMutation,
    stats: &mut HarnessBisectStats,
    digest: &mut u64,
) -> Result<(), String> {
    let (explicit_5m_outlived, _) = check_cache_ttl(420)?;
    if explicit_5m_outlived {
        return Err("explicit 5m cache TTL unexpectedly outlived 420s".to_owned());
    }

    let turns = 32 + (rng.draw() % 12) as usize;
    let session = format!("sim-hb-cache-{seed}");
    let profile = FrozenWireProfile::for_sim(false, session.clone());
    let cache = WireCache::default();

    let mut request = MessagesRequest {
        model: "claude-opus-5-5".to_owned(),
        max_tokens: 4096,
        cache_control: Some(CacheControl {
            ttl: Some(CacheTtl::OneHour),
            ..CacheControl::ephemeral()
        }),
        output_config: Some(OutputConfig {
            effort: Some(Effort::Max),
            format: None,
        }),
        speed: None,
        tool_choice: None,
        thinking: Some(json!({"type": "adaptive"})),
        context_management: None,
        compaction: None,
        diagnostics: None,
        system: Some(Arc::new(json!([
            {
                "type": "text",
                "text": format!("Stable 11k system prompt seed={seed}"),
                "cache_control": {"type": "ephemeral", "ttl": "1h"}
            }
        ]))),
        messages: Vec::new(),
        container: None,
        tools: claude_tools(),
        effort_updates: false,
    };
    request.apply_cache_ttl();
    request
        .cache_prefix_with(MessageLayout::default(), false)
        .map_err(|error| format!("cache_prefix_with failed: {error}"))?;

    let mut messages: Vec<Message> = vec![Message::text(
        Role::User,
        format!("Solve arcane-timeout seed={seed}"),
    )];
    let mut prev_canonical: Vec<String> = Vec::new();
    let mutate_at = 16;

    for turn in 0..turns {
        stats.cache_turns += 1;
        let call_id = format!("toolu_cache_{seed}_{turn}");
        messages.push(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "Bash".to_owned(),
                input: json!({"command": format!("probe {turn}")}).into(),
                extra: Default::default(),
            }],
            output_config: None,
        });
        messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: call_id,
                content: ToolResultContent::Text(format!(
                    "turn {turn} log: {}",
                    "a".repeat(256 + ((turn * 37) % 128))
                )),
                is_error: None,
                extra: Default::default(),
            }],
            output_config: None,
        });

        if mutation == HarnessBisectMutation::InPlaceToolResultMutation && turn == mutate_at {
            if let Some(earlier) = messages.get_mut(2) {
                earlier.content = vec![ContentBlock::ToolResult {
                    tool_use_id: format!("toolu_cache_{seed}_0"),
                    content: ToolResultContent::Text(
                        "[Old tool result content cleared]".to_owned(),
                    ),
                    is_error: None,
                    extra: Default::default(),
                }];
            }
        }

        let wire = profile
            .view()
            .prepare_cached_wire(&request, &messages, true, Some(&cache))
            .map_err(|error| format!("prepare_cached_wire turn {turn} failed: {error}"))?;
        let _headers = messages_headers(HeaderMap::new(), &wire, None, &session, false)
            .map_err(|error| format!("messages_headers turn {turn} failed: {error}"))?;
        let mut body: Value = serde_json::from_str(wire.body())
            .map_err(|error| format!("wire body turn {turn} invalid json: {error}"))?;
        let wire_messages = body
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| format!("wire body turn {turn} missing messages"))?;
        let mut current_canonical = Vec::with_capacity(wire_messages.len());
        for message in wire_messages.iter_mut() {
            strip_cache_control(message);
            current_canonical.push(message.to_string());
        }
        for (idx, prev) in prev_canonical.iter().enumerate() {
            if current_canonical.get(idx) != Some(prev) {
                return Err(format!(
                    "append-only prefix violated at turn {turn} message index {idx} (in-place mutation busts cached prefix)"
                ));
            }
        }
        prev_canonical = current_canonical;
        *digest = fnv(*digest, &(turn as u64).to_le_bytes());
    }
    Ok(())
}

fn check_code_mode_image_forwarding(
    seed: u64,
    mutation: HarnessBisectMutation,
    stats: &mut HarnessBisectStats,
    digest: &mut u64,
) -> Result<(), String> {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
    let session = format!("sim-hb-image-{seed}");
    let profile = FrozenWireProfile::for_sim(false, session);
    let mut request = MessagesRequest {
        model: "claude-sonnet-5-5".to_owned(),
        max_tokens: 4096,
        cache_control: Some(CacheControl::ephemeral()),
        output_config: Some(OutputConfig {
            effort: Some(Effort::Max),
            format: None,
        }),
        speed: None,
        tool_choice: None,
        thinking: None,
        context_management: None,
        compaction: None,
        diagnostics: None,
        system: Some(Arc::new(
            json!([{"type": "text", "text": "Inspect layout PNG"}]),
        )),
        messages: Vec::new(),
        container: None,
        tools: claude_tools(),
        effort_updates: false,
    };
    request
        .cache_prefix_with(MessageLayout::default(), false)
        .map_err(|error| format!("image cache_prefix_with failed: {error}"))?;

    let tool_result_blocks = if mutation == HarnessBisectMutation::StringifyImageAsText {
        vec![json!({
            "type": "text",
            "text": serde_json::to_string(&json!({
                "content": [{
                    "type": "input_image",
                    "image_url": format!("data:image/png;base64,{png_b64}"),
                    "detail": "auto"
                }]
            }))
            .expect("json")
        })]
    } else {
        vec![
            json!({"type": "text", "text": "Script completed
Wall time 0.1 seconds
Output:
"}),
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": png_b64
                }
            }),
        ]
    };

    let messages = vec![
        Message::text(
            Role::User,
            format!("Recreate target-layout.png seed={seed}"),
        ),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: format!("toolu_img_{seed}"),
                name: "Read".to_owned(),
                input: json!({"file_path": "/app/target-layout.png"}).into(),
                extra: Default::default(),
            }],
            output_config: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: format!("toolu_img_{seed}"),
                content: ToolResultContent::Blocks(tool_result_blocks),
                is_error: None,
                extra: Default::default(),
            }],
            output_config: None,
        },
    ];

    let wire = profile
        .view()
        .prepare_cached_wire(&request, &messages, true, None)
        .map_err(|error| format!("image wire build failed: {error}"))?;
    let body: Value = serde_json::from_str(wire.body())
        .map_err(|error| format!("image wire json failed: {error}"))?;

    let mut multimodal_images = 0usize;
    let mut stringified_text_images = 0usize;
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result")
                        && let Some(inner) = block.get("content").and_then(Value::as_array)
                    {
                        for item in inner {
                            match item.get("type").and_then(Value::as_str) {
                                Some("image") => {
                                    let valid = item
                                        .get("source")
                                        .and_then(|s| s.get("type"))
                                        .and_then(Value::as_str)
                                        == Some("base64");
                                    if valid {
                                        multimodal_images += 1;
                                    }
                                }
                                Some("text") => {
                                    let text = item
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    if text.contains("data:image/")
                                        || text.contains(r#""input_image""#)
                                    {
                                        stringified_text_images += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    if multimodal_images == 0 || stringified_text_images > 0 {
        return Err(format!(
            "Code Mode image-block forwarding failed: multimodal_images={multimodal_images} stringified_text_images={stringified_text_images}"
        ));
    }
    stats.image_checks += 1;
    *digest = fnv(*digest, wire.body().as_bytes());
    Ok(())
}

fn check_codex_refusal_surface(
    seed: u64,
    mutation: HarnessBisectMutation,
    stats: &mut HarnessBisectStats,
    digest: &mut u64,
) -> Result<(), String> {
    let standard_tools = [
        StandardTool::ExecCommand,
        StandardTool::WriteStdin,
        StandardTool::UpdatePlan,
        StandardTool::ApplyPatch,
        StandardTool::ViewImage,
    ];
    let mut tool_names: Vec<String> = standard_tools
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    if mutation == HarnessBisectMutation::RefusalSurfaceDrift {
        tool_names.push("undocumented_safety_tool".to_owned());
    }
    let expected = [
        "exec_command",
        "write_stdin",
        "update_plan",
        "apply_patch",
        "view_image",
    ];
    if tool_names.len() != expected.len()
        || tool_names
            .iter()
            .zip(expected.iter())
            .any(|(actual, want)| actual != want)
    {
        return Err(format!(
            "Codex tool surface drifted from canonical 5-tool baseline: {tool_names:?}"
        ));
    }

    let mut cfg = ModelConfig::for_sim(Model::Sol62);
    cfg.thinking = Thinking::Max;
    let dev = developer_context_for_sim(&cfg, false);
    let dev_json = serde_json::to_string(&dev).map_err(|error| error.to_string())?;
    let session_key = format!("hb-refusal-{seed}");
    let host_req = HostConnectRequest::new(
        "https://example.invalid/responses",
        "tok",
        None,
        false,
        &session_key,
        None,
    );
    let headers = host_req.http_headers().map_err(|error| error.to_string())?;
    if headers.get("x-codex-beta-features").is_none() {
        return Err("Codex responses-lite missing x-codex-beta-features header".to_owned());
    }

    for model in [Model::Astra62, Model::Sol62] {
        let mut upstream_cfg = ModelConfig::for_sim(model);
        upstream_cfg.codesign = false;
        let upstream_base = upstream_cfg.base_system_prompt();
        let mut hcfg = ModelConfig::for_sim(model);
        hcfg.codesign = true;
        hcfg.headless = mutation != HarnessBisectMutation::RefusalSurfaceDrift;
        let base = hcfg.base_system_prompt();
        if base.as_ref() != upstream_base.as_ref() {
            return Err(format!(
                "Codex headless base prompt for {model:?} mutated upstream prompt in place"
            ));
        }
        let full = hcfg.system_prompt();
        if !full.starts_with(upstream_base.as_ref()) {
            return Err(format!(
                "Codex headless prompt for {model:?} did not preserve upstream prompt prefix verbatim"
            ));
        }
        if !full.contains("explicitly authorized") {
            return Err(format!(
                "Codex headless prompt for {model:?} missing appended authorized-sandbox guidance"
            ));
        }
        *digest = fnv(*digest, full.as_bytes());
    }

    stats.refusal_surface_checks += 1;
    *digest = fnv(*digest, dev_json.as_bytes());
    Ok(())
}

fn check_early_stop_guard(
    seed: u64,
    mutation: HarnessBisectMutation,
    stats: &mut HarnessBisectStats,
    digest: &mut u64,
) -> Result<(), String> {
    let commentary = vec![ResponseItem::Message {
        id: None,
        status: None,
        phase: Some(MessagePhase::Commentary),
        role: MessageRole::Assistant,
        content: vec![ContentItem::OutputText {
            text: format!("inspecting solver before editing seed={seed}").into(),
            annotations: None,
            logprobs: None,
        }],
        internal_chat_message_metadata_passthrough: None,
    }];
    let ended_early = if mutation == HarnessBisectMutation::EarlyStopWithoutTool {
        Some("premature stop".to_owned())
    } else {
        final_message_for_sim(&commentary)
    };
    if ended_early.is_some() {
        return Err(format!(
            "commentary-only assistant turn terminated early: {ended_early:?}"
        ));
    }

    let parity = nanocode::claude::check_claude_parity(120_000.0)?;
    let expected_1m = 1_000_000 - (128_000 + 13_000);
    if parity.compaction_threshold_1m != expected_1m {
        return Err(format!(
            "Claude 1M default compaction threshold {} drifted from upstream Claude Code {}",
            parity.compaction_threshold_1m, expected_1m
        ));
    }

    stats.early_stop_checks += 1;
    *digest = fnv(*digest, &seed.to_le_bytes());
    Ok(())
}

fn run_seed(seed: u64, mutation: HarnessBisectMutation) -> Outcome {
    let clock = Arc::new(Clock::new());
    host::entered(seed, &clock, || run_seed_inner(seed, mutation))
}

fn run_seed_inner(seed: u64, mutation: HarnessBisectMutation) -> Outcome {
    let mut rng = Rng::derive(seed, "harness_bisect");
    let mut stats = HarnessBisectStats {
        seeds: 1,
        ..HarnessBisectStats::default()
    };
    let mut digest = fnv(FNV_OFFSET, &seed.to_le_bytes());

    let wrong = check_thinking_propagation(seed, mutation, &mut stats, &mut digest)
        .and_then(|()| check_persistent_budget(seed, mutation))
        .and_then(|()| check_persistent_policy(mutation))
        .and_then(|()| {
            check_append_only_cache_prefix(seed, &mut rng, mutation, &mut stats, &mut digest)
        })
        .and_then(|()| check_code_mode_image_forwarding(seed, mutation, &mut stats, &mut digest))
        .and_then(|()| check_codex_refusal_surface(seed, mutation, &mut stats, &mut digest))
        .and_then(|()| check_early_stop_guard(seed, mutation, &mut stats, &mut digest))
        .err();

    let shape = format!(
        "thinking={} cache_turns={} images={} refusal={} early_stop={}",
        stats.thinking_checks,
        stats.cache_turns,
        stats.image_checks,
        stats.refusal_surface_checks,
        stats.early_stop_checks
    );
    Outcome {
        digest,
        wrong,
        stats,
        shape,
    }
}

pub fn judge(
    seed: u64,
    mutation: HarnessBisectMutation,
    twice: bool,
    verbose: bool,
    totals: &mut HarnessBisectStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} {} stats={:?}",
            first.digest, first.shape, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = run_seed(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: HarnessBisectMutation) -> String {
    let mut command = format!("nanocode-sim --scenario harness_bisect --seed {seed}");
    if mutation != HarnessBisectMutation::None {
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
    mutation: HarnessBisectMutation,
    totals: &HarnessBisectStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=harness_bisect mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        HarnessBisectMutation::None if failed == 0 => ExitCode::SUCCESS,
        HarnessBisectMutation::None => ExitCode::FAILURE,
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
