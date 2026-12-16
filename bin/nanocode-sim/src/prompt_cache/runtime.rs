use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use nanocode_agent_core::AgentHandle;
use nanocode_code_mode::{
    CodeModeToolset, ToolContext, ToolOutput, ToolOutputBody, ToolOutputContent,
    code_mode::{CellJournals, CodeModeRuntime},
    code_mode_description::{ExecLayout, exec_description_with},
    code_mode_spec::exec_spec_with,
    embedded::{
        CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeObserver, CodeModeUpdate,
        EmbeddedToolMode, HostFuture, OwnedToolContext,
    },
};
use nanocode_durability::{
    FactLog,
    facts::{
        Decision, Fact, Input as FactInput, InputKind, Marker, ModelOut, Outcome as FactOutcome,
        StoredFact, TurnStatus, Value as FactValue,
    },
};
use nanocode_gatelog::{
    AtRisk, Block, Codec, Entry, GateStore, InputClass, LiveContext, MemoryGates, Outcome, Session,
    ThinkingRetention, Writer,
};
use nanocode_gates::{
    Extract, GateConfig, GateFacts, Messages, Policy, SharedGates, Tools as GateTools, Window,
    cells::GateCells,
};
use nanocode_subagents::{AgentId, AgentTask, DEFAULT_MAX_SUBAGENTS, start_agents_observed};
use nanocode_sync::Atom;
use nanocode_tool_host::{
    TextPins, Tool, ToolDefinition, ToolExposure, ToolInput, ToolResult, Tools,
    effects::EffectClass, embedded::EmbeddedToolRuntime, runtime::ToolRuntime,
};
use serde_json::{Value, json};

use crate::{
    agents::AgentsMutation,
    executor::{Clock, Ended, Executor},
    host,
    rng::{Rng, fnv},
    scripted::{Ledger, Script, ScriptedFactory, simulated_model},
};

use super::{PromptCacheMutation, PromptCacheStats};

const OBSERVER_SPINS_MAX: usize = 512;

pub fn run(
    seed: u64,
    _mutation: PromptCacheMutation,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    check_gates_compaction_context_notice(seed, stats, digest)?;
    check_gatelog_reply_cancel_thinking(seed, stats, digest)?;
    check_tool_host_nested_tools_sorted(seed, stats, digest)?;
    check_tool_host_direct_tools_sorted(seed, stats, digest)?;
    check_tool_host_code_mode_pins(seed, stats, digest)?;
    check_code_mode_exec_desc_platform_drift(seed, stats, digest)?;
    check_code_mode_replay_wall_time(seed, stats, digest)?;
    check_subagents_id_after_preamble(seed, stats, digest)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 1. gates_compaction_context_notice_dropped
// ---------------------------------------------------------------------------

struct NoGateEffects;

impl GateTools for NoGateEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::None
    }
}

async fn append_fact(log: &dyn FactLog, after: u64, fact: StoredFact) -> Result<u64, String> {
    log.append(after, Box::new(move |_, sink| sink.append(fact)))
        .await
        .map_err(|error| format!("gates append: {error}"))
}

fn check_gates_compaction_context_notice(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:gates-compaction-context-notice");
    let day = rng.range(1, 28);
    let token = rng.draw();
    let after_call = rng.range(0, 4);
    let session_id = format!("pc-gates-notice-{seed:016x}-{token:08x}");
    let turn_id = format!("turn-{seed}-{}", rng.range(1, 99));
    let notice_text = format!("Date rollover notice: 2026-12-{day:02} token={token:016x}");

    let clock = Clock::new();
    let replayed_notices = host::entered(
        seed ^ 0x101,
        &clock,
        || -> Result<Vec<String>, String> {
            let outcome: Arc<Atom<Option<Result<Vec<String>, String>>>> = Arc::new(Atom::new(None));
            let outcome_slot = Arc::clone(&outcome);
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            let notice_text = notice_text.clone();
            let mut executor = Executor::new(
                Arc::clone(&clock),
                Rng::derive(seed, "runtime:gates-compaction-exec"),
            );
            let ended = executor.run(
                vec![Box::pin(async move {
                    let res: Result<Vec<String>, String> = async {
                        let store = Arc::new(MemoryGates::new());
                        let policy = Policy {
                            codec: Codec::Plain,
                            at_risk: AtRisk::DISABLED,
                            seen: Window::Turns(8),
                            thinking: ThinkingRetention::Session,
                        };
                        let extract: Arc<dyn Extract> = Arc::new(Messages::new(Vec::new()));

                        let writer_facts = GateFacts::new(GateConfig {
                            store: Arc::clone(&store) as SharedGates,
                            policy,
                            extract: Arc::clone(&extract),
                            tools: Arc::new(NoGateEffects),
                            workspace: None,
                        });
                        let writer_log = writer_facts.log(&session_id);

                        let template_raw = serde_json::value::to_raw_value(&json!({
                            "rendering": {
                                "request": {
                                    "model": "claude-sonnet-4-6",
                                    "max_tokens": 1024,
                                    "messages": [],
                                    "tools": []
                                }
                            }
                        }))
                        .map_err(|error| format!("template raw: {error}"))?;
                        let seq = append_fact(
                            &*writer_log,
                            0,
                            Fact::Decision(Decision::Backend(template_raw)),
                        )
                        .await?;

                        let prompt_raw = serde_json::value::to_raw_value(&json!({
                            "instruction": format!("check context notice across compaction {seed}")
                        }))
                        .map_err(|error| format!("prompt raw: {error}"))?;
                        let null_raw = serde_json::value::to_raw_value(&Value::Null)
                            .map_err(|error| format!("null raw: {error}"))?;
                        let seq = append_fact(
                            &*writer_log,
                            seq,
                            Fact::Input(FactInput {
                                turn: turn_id.clone(),
                                kind: InputKind::Prompt,
                                value: FactValue::Inline(prompt_raw),
                                metadata: FactValue::Inline(null_raw),
                                hand: None,
                                first: None,
                                session_id: None,
                                item_id: None,
                            }),
                        )
                        .await?;

                        let seq = append_fact(
                            &*writer_log,
                            seq,
                            Fact::Marker(Marker::ContextNotice {
                                turn: turn_id.clone(),
                                role: "user".to_owned(),
                                text: notice_text.clone(),
                                after_model_call_index: Some(after_call),
                            }),
                        )
                        .await?;

                        let compacting_raw = serde_json::value::to_raw_value(&json!({
                            "compacting": { "retained": 0 }
                        }))
                        .map_err(|error| format!("compacting raw: {error}"))?;
                        let seq = append_fact(
                            &*writer_log,
                            seq,
                            Fact::Decision(Decision::Backend(compacting_raw)),
                        )
                        .await?;

                        let summary_response_raw = serde_json::value::to_raw_value(&json!({
                            "id": format!("msg_compact_{seed}"),
                            "role": "assistant",
                            "model": "claude-sonnet-4-6",
                            "stop_reason": "end_turn",
                            "usage": { "input_tokens": 16, "output_tokens": 8 },
                            "content": [{ "type": "text", "text": format!("Compaction summary {seed}") }]
                        }))
                        .map_err(|error| format!("summary response raw: {error}"))?;
                        let seq = append_fact(
                            &*writer_log,
                            seq,
                            Fact::ModelOut(ModelOut {
                                turn: turn_id.clone(),
                                response: FactValue::Inline(summary_response_raw),
                                content: None,
                                duration_ns: None,
                                attempt: None,
                                time_to_first_event_ns: None,
                                time_to_first_output_ns: None,
                                replayed: false,
                            }),
                        )
                        .await?;
                        let finished_raw = serde_json::value::to_raw_value(&Value::Null)
                            .map_err(|error| format!("finished raw: {error}"))?;
                        let _seq = append_fact(
                            &*writer_log,
                            seq,
                            Fact::Marker(Marker::Status {
                                turn: turn_id.clone(),
                                status: TurnStatus::Finished {
                                    last: seq,
                                    outcome: FactOutcome::Completed,
                                    result: finished_raw,
                                    cost_usd: None,
                                },
                            }),
                        )
                        .await?;

                        drop(writer_log);
                        drop(writer_facts);

                        // Reopen cold via a fresh GateFacts instance over the same GateStore.
                        let reader_facts = GateFacts::new(GateConfig {
                            store: Arc::clone(&store) as SharedGates,
                            policy,
                            extract,
                            tools: Arc::new(NoGateEffects),
                            workspace: None,
                        });
                        let reader_log = reader_facts.log(&session_id);
                        let replay = reader_log
                            .replay()
                            .await
                            .map_err(|error| format!("gates replay after compaction: {error}"))?;

                        let mut found = Vec::new();
                        for (_, fact) in &replay.facts {
                            if let Fact::Marker(Marker::ContextNotice {
                                turn,
                                role,
                                text,
                                after_model_call_index,
                            }) = fact
                            {
                                found.push(format!(
                                    "{turn}|{role}|{text}|{}",
                                    after_model_call_index
                                        .map(|v| v.to_string())
                                        .unwrap_or_default()
                                ));
                            }
                        }
                        drop(reader_log);
                        drop(reader_facts);
                        Ok(found)
                    }
                    .await;
                    let mut res = Some(res);
                    outcome_slot.update(|slot| *slot = res.take());
                })],
                None,
            );
            if ended != Ended::Finished {
                return Err(format!(
                    "gates_compaction_context_notice_dropped: executor ended as {ended:?}"
                ));
            }
            outcome.update(|slot| slot.take()).ok_or_else(|| {
                "gates_compaction_context_notice_dropped: task produced no result".to_owned()
            })?
        },
    )?;

    let expected = format!("{turn_id}|user|{notice_text}|{after_call}");
    if !replayed_notices.iter().any(|item| item == &expected) {
        return Err(format!(
            "gates_compaction_context_notice_dropped: expected ContextNotice {expected:?} across compaction replay, got {replayed_notices:?}"
        ));
    }

    for entry in &replayed_notices {
        *digest = fnv(*digest, entry.as_bytes());
    }
    stats.runtime_checks += 1;
    stats.compactions += 1;
    stats.cold_resumes += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 2. gatelog_reply_cancel_loses_thinking
// ---------------------------------------------------------------------------

fn check_gatelog_reply_cancel_thinking(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:gatelog-reply-cancel-thinking");
    let token = rng.draw();
    let session_id = format!("pc-gatelog-think-{seed:016x}");
    let mut client_id = [0_u8; 16];
    client_id[..8].copy_from_slice(&seed.to_le_bytes());
    client_id[8..].copy_from_slice(&token.to_le_bytes());

    let thinking_text = format!("chain-of-thought reasoning step token={token:016x}");
    let thinking_sig = format!("sig-{:016x}", rng.draw()).into_bytes();
    let redacted_payload = format!("redacted-blob-{:016x}", rng.draw()).into_bytes();
    let answer_text = format!("final visible reply seed={seed} nonce={:08x}", rng.draw());
    let prompt_bytes = format!("prompt payload {seed} {token:016x}").into_bytes();

    let mut writer = Writer::new(
        Session::new(&session_id),
        LiveContext::default(),
        Codec::Plain,
        AtRisk::DISABLED,
    )
    .with_thinking(ThinkingRetention::Turn);

    writer
        .input(InputClass::Prompt, client_id, &prompt_bytes)
        .map_err(|error| format!("gatelog input: {error:?}"))?;
    writer
        .output(
            0,
            vec![
                Block::Thinking {
                    text: thinking_text.clone(),
                    signature: thinking_sig.clone(),
                },
                Block::Redacted(redacted_payload.clone()),
                Block::Text(answer_text.clone()),
            ],
            rng.range(10, 500),
            true,
        )
        .map_err(|error| format!("gatelog output: {error:?}"))?;

    let encoded_len = {
        let encoded = writer
            .reply(Outcome::Completed)
            .map_err(|error| format!("gatelog reply: {error:?}"))?;
        encoded.bytes.len()
    };

    writer
        .cancel_sending()
        .map_err(|error| format!("gatelog cancel_sending: {error:?}"))?;

    let mut restored_blocks: Option<&[Block]> = None;
    for entry in writer.pending() {
        match entry {
            Entry::Output { call: 0, blocks } => {
                restored_blocks = Some(blocks.as_slice());
            }
            Entry::Close(outcome) => {
                return Err(format!(
                    "gatelog_reply_cancel_loses_thinking: unexpected Entry::Close({outcome:?}) remained pending after cancel_sending"
                ));
            }
            _ => {}
        }
    }

    let blocks = restored_blocks.ok_or_else(|| {
        "gatelog_reply_cancel_loses_thinking: Entry::Output missing from pending after cancel_sending"
            .to_owned()
    })?;
    let has_thinking = blocks.iter().any(|block| {
        matches!(
            block,
            Block::Thinking { text, signature }
                if text == &thinking_text && signature == &thinking_sig
        )
    });
    let has_redacted = blocks
        .iter()
        .any(|block| matches!(block, Block::Redacted(bytes) if bytes == &redacted_payload));
    let has_text = blocks
        .iter()
        .any(|block| matches!(block, Block::Text(text) if text == &answer_text));

    if !has_thinking || !has_redacted || !has_text {
        return Err(format!(
            "gatelog_reply_cancel_loses_thinking: cancelled reply lost thinking blocks (has_thinking={has_thinking}, has_redacted={has_redacted}, has_text={has_text}, blocks={blocks:?})"
        ));
    }

    *digest = fnv(*digest, &encoded_len.to_le_bytes());
    *digest = fnv(*digest, thinking_text.as_bytes());
    *digest = fnv(*digest, &thinking_sig);
    *digest = fnv(*digest, &redacted_payload);
    *digest = fnv(*digest, answer_text.as_bytes());
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared stub tool & helpers for tool-host checks (3, 4, 5)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StubTool {
    name: String,
    description: String,
    schema: Value,
}

impl StubTool {
    fn new(name: impl Into<String>, description: impl Into<String>, field: &str) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            schema: json!({
                "type": "object",
                "properties": {
                    field: { "type": "string", "description": "Input parameter" }
                },
                "required": [field],
                "additionalProperties": false
            }),
        }
    }
}

impl Tool for StubTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            self.name.clone(),
            self.description.clone(),
            self.schema.clone(),
        )
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _input: ToolInput,
        _context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let name = self.name.clone();
        Box::pin(async move { Ok(ToolOutput::text(format!("ok:{name}"))) })
    }
}

fn shuffle<T>(rng: &mut Rng, items: &mut [T]) {
    for i in (1..items.len()).rev() {
        let j = rng.pick(i + 1);
        items.swap(i, j);
    }
}

fn two_distinct_orders(rng: &mut Rng, len: usize) -> (Vec<usize>, Vec<usize>) {
    let mut a: Vec<usize> = (0..len).collect();
    let mut b: Vec<usize> = (0..len).collect();
    shuffle(rng, &mut a);
    shuffle(rng, &mut b);
    if a == b && len >= 2 {
        b.swap(0, len - 1);
    }
    (a, b)
}

// ---------------------------------------------------------------------------
// 3. tool_host_nested_tools_unsorted
// ---------------------------------------------------------------------------

fn check_tool_host_nested_tools_sorted(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:tool-host-nested-order");
    let names = [
        "zeta_scan",
        "alpha_read",
        "mu_query",
        "beta_edit",
        "omega_stat",
        "delta_diff",
        "gamma_list",
        "kappa_grep",
    ];
    let tools_pool: Vec<StubTool> = names
        .iter()
        .map(|name| {
            let tag = rng.draw();
            StubTool::new(
                *name,
                format!("Tool {name} deterministic doc tag={tag:08x}"),
                "query",
            )
        })
        .collect();

    let (order_a, order_b) = two_distinct_orders(&mut rng, tools_pool.len());

    let build_specs = |order: &[usize]| -> Result<Vec<ToolDefinition>, String> {
        let mut builder = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::CodeModeOnly);
        for &idx in order {
            builder = builder.tool(tools_pool[idx].clone());
        }
        let built = builder
            .build()
            .map_err(|error| format!("tools build nested: {error}"))?;
        let runtime =
            ToolRuntime::new_with_tools(PathBuf::from("/sim-workspace"), Vec::new(), &built);
        Ok(runtime.model_specs("pc-nested-session"))
    };

    let specs_a = build_specs(&order_a)?;
    let specs_b = build_specs(&order_b)?;

    let bytes_a =
        serde_json::to_vec(&specs_a).map_err(|error| format!("serialize specs_a: {error}"))?;
    let bytes_b =
        serde_json::to_vec(&specs_b).map_err(|error| format!("serialize specs_b: {error}"))?;

    if bytes_a != bytes_b {
        return Err(
            "tool_host_nested_tools_unsorted: two different registration orders produced different Code Mode model_specs bytes"
                .to_owned(),
        );
    }

    let exec_desc = specs_a
        .iter()
        .find(|spec| spec.name() == "exec")
        .map(ToolDefinition::description)
        .ok_or_else(|| "tool_host_nested_tools_unsorted: missing exec spec".to_owned())?;

    let mut sorted_names = names.to_vec();
    sorted_names.sort_unstable();
    let mut prev_pos = 0usize;
    for name in &sorted_names {
        let marker = format!("### `{name}`");
        let pos = exec_desc.find(&marker).ok_or_else(|| {
            format!("tool_host_nested_tools_unsorted: exec description missing heading {marker}")
        })?;
        if pos < prev_pos {
            return Err(format!(
                "tool_host_nested_tools_unsorted: nested tool {name} appeared out of sorted order in exec description"
            ));
        }
        prev_pos = pos;
    }

    *digest = fnv(*digest, &bytes_a);
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 4. tool_host_direct_tools_unsorted
// ---------------------------------------------------------------------------

fn check_tool_host_direct_tools_sorted(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:tool-host-direct-order");
    let names = [
        "tau_fetch",
        "alpha_open",
        "sigma_send",
        "delta_sync",
        "lambda_eval",
        "epsilon_log",
        "beta_check",
    ];
    let tools_pool: Vec<StubTool> = names
        .iter()
        .map(|name| {
            let tag = rng.draw();
            StubTool::new(
                *name,
                format!("Direct tool {name} doc tag={tag:08x}"),
                "payload",
            )
        })
        .collect();

    let (order_a, order_b) = two_distinct_orders(&mut rng, tools_pool.len());

    // (a) ToolRuntime DirectOnly path
    let build_runtime_specs = |order: &[usize]| -> Result<Vec<ToolDefinition>, String> {
        let mut builder = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::DirectOnly);
        for &idx in order {
            builder = builder.tool(tools_pool[idx].clone());
        }
        let built = builder
            .build()
            .map_err(|error| format!("tools build direct: {error}"))?;
        let runtime =
            ToolRuntime::new_with_tools(PathBuf::from("/sim-workspace"), Vec::new(), &built);
        Ok(runtime.model_specs("pc-direct-session"))
    };

    let rt_a = build_runtime_specs(&order_a)?;
    let rt_b = build_runtime_specs(&order_b)?;
    let rt_bytes_a =
        serde_json::to_vec(&rt_a).map_err(|error| format!("serialize direct rt_a: {error}"))?;
    let rt_bytes_b =
        serde_json::to_vec(&rt_b).map_err(|error| format!("serialize direct rt_b: {error}"))?;
    if rt_bytes_a != rt_bytes_b {
        return Err(
            "tool_host_direct_tools_unsorted: ToolRuntime direct model_specs varied with registration order"
                .to_owned(),
        );
    }

    // (b) EmbeddedToolRuntime DirectOnly path
    let build_embedded_specs = |order: &[usize]| -> Result<Vec<ToolDefinition>, String> {
        let mut builder = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::DirectOnly);
        for &idx in order {
            builder = builder.tool(tools_pool[idx].clone());
        }
        let built = builder
            .build()
            .map_err(|error| format!("embedded tools build direct: {error}"))?;
        let embedded = EmbeddedToolRuntime::new_with_tools(
            PathBuf::from("/sim-workspace"),
            Vec::new(),
            &built,
        );
        Ok(embedded.model_specs("pc-embedded-direct-session"))
    };

    let emb_a = build_embedded_specs(&order_a)?;
    let emb_b = build_embedded_specs(&order_b)?;
    let emb_bytes_a =
        serde_json::to_vec(&emb_a).map_err(|error| format!("serialize emb_a: {error}"))?;
    let emb_bytes_b =
        serde_json::to_vec(&emb_b).map_err(|error| format!("serialize emb_b: {error}"))?;
    if emb_bytes_a != emb_bytes_b {
        return Err(
            "tool_host_direct_tools_unsorted: EmbeddedToolRuntime direct model_specs varied with registration order"
                .to_owned(),
        );
    }

    let mut expected_names = names.to_vec();
    expected_names.sort_unstable();
    let actual_rt_names: Vec<&str> = rt_a.iter().map(ToolDefinition::name).collect();
    let actual_emb_names: Vec<&str> = emb_a.iter().map(ToolDefinition::name).collect();
    if actual_rt_names != expected_names || actual_emb_names != expected_names {
        return Err(format!(
            "tool_host_direct_tools_unsorted: expected sorted direct tools {expected_names:?}, got runtime={actual_rt_names:?} embedded={actual_emb_names:?}"
        ));
    }

    *digest = fnv(*digest, &rt_bytes_a);
    *digest = fnv(*digest, &emb_bytes_a);
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. tool_host_code_mode_pins_skipped
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RecordingCodeModePins {
    pinned: Atom<BTreeMap<String, Arc<str>>>,
    code_mode_calls: AtomicU64,
}

impl TextPins for RecordingCodeModePins {
    fn pin(&self, key: &str, _contract: &str, text: &str) -> Option<Arc<str>> {
        if key != "exec" && key != "wait" {
            return None;
        }
        self.code_mode_calls.fetch_add(1, Ordering::SeqCst);
        self.pinned.update(|map| {
            let entry = map.entry(key.to_owned()).or_insert_with(|| Arc::from(text));
            Some(Arc::clone(entry))
        })
    }
}

struct StubEmbeddedCodeHost {
    definitions: Vec<ToolDefinition>,
}

impl CodeModeHost for StubEmbeddedCodeHost {
    fn tool_mode(&self) -> EmbeddedToolMode {
        EmbeddedToolMode::CodeOnly
    }

    fn supports_cells(&self) -> bool {
        true
    }

    fn tool_definitions(
        &self,
        _session_id: &str,
    ) -> Result<Vec<ToolDefinition>, CodeModeHostError> {
        Ok(self.definitions.clone())
    }

    fn execute<'a>(
        &'a self,
        _source: &'a str,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async { Err(CodeModeHostError::new("unused in pin test")) })
    }
}

fn check_tool_host_code_mode_pins(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:tool-host-code-mode-pins");
    let v1_tag = rng.draw();
    let v2_tag = rng.draw();

    // (a) ToolRuntime pin_code_mode path
    let rt_pins = Arc::new(RecordingCodeModePins::default());
    let build_rt = |desc: String| -> Result<Vec<ToolDefinition>, String> {
        let built = Tools::builder()
            .without_defaults()
            .exposure(ToolExposure::CodeModeOnly)
            .text_pins(Arc::clone(&rt_pins) as Arc<dyn TextPins>)
            .tool(StubTool::new("alpha_probe", desc, "target"))
            .tool(StubTool::new(
                "beta_inspect",
                format!("Stable companion seed={seed}"),
                "key",
            ))
            .build()
            .map_err(|error| format!("tools build pins rt: {error}"))?;
        let runtime =
            ToolRuntime::new_with_tools(PathBuf::from("/sim-workspace"), Vec::new(), &built);
        Ok(runtime.model_specs("pc-pins-rt"))
    };

    let rt_v1 = build_rt(format!("Version 1 description tag={v1_tag:016x}"))?;
    let rt_v2 = build_rt(format!("Version 2 DRIFTED description tag={v2_tag:016x}"))?;
    let rt_exec_v1 = rt_v1
        .iter()
        .find(|spec| spec.name() == "exec")
        .map(ToolDefinition::description)
        .ok_or_else(|| "tool_host_code_mode_pins_skipped: missing rt exec v1".to_owned())?;
    let rt_exec_v2 = rt_v2
        .iter()
        .find(|spec| spec.name() == "exec")
        .map(ToolDefinition::description)
        .ok_or_else(|| "tool_host_code_mode_pins_skipped: missing rt exec v2".to_owned())?;

    if rt_pins.code_mode_calls.load(Ordering::SeqCst) == 0 || rt_exec_v1 != rt_exec_v2 {
        return Err(format!(
            "tool_host_code_mode_pins_skipped: ToolRuntime exec description was not pinned (pin_calls={}, equal={})",
            rt_pins.code_mode_calls.load(Ordering::SeqCst),
            rt_exec_v1 == rt_exec_v2
        ));
    }

    // (b) EmbeddedToolRuntime pin_code_mode path
    let emb_pins = Arc::new(RecordingCodeModePins::default());
    let build_emb = |desc: String| -> Result<Vec<ToolDefinition>, String> {
        let host_defs = vec![
            StubTool::new("alpha_probe", desc, "target").definition(),
            StubTool::new(
                "beta_inspect",
                format!("Stable companion seed={seed}"),
                "key",
            )
            .definition(),
        ];
        let built = Tools::builder()
            .without_defaults()
            .text_pins(Arc::clone(&emb_pins) as Arc<dyn TextPins>)
            .code_mode_host(StubEmbeddedCodeHost {
                definitions: host_defs,
            })
            .build()
            .map_err(|error| format!("tools build pins emb: {error}"))?;
        let embedded = EmbeddedToolRuntime::new_with_tools(
            PathBuf::from("/sim-workspace"),
            Vec::new(),
            &built,
        );
        Ok(embedded.model_specs("pc-pins-emb"))
    };

    let emb_v1 = build_emb(format!("Embedded v1 description tag={v1_tag:016x}"))?;
    let emb_v2 = build_emb(format!("Embedded v2 DRIFTED description tag={v2_tag:016x}"))?;
    let emb_exec_v1 = emb_v1
        .iter()
        .find(|spec| spec.name() == "exec")
        .map(ToolDefinition::description)
        .ok_or_else(|| "tool_host_code_mode_pins_skipped: missing emb exec v1".to_owned())?;
    let emb_exec_v2 = emb_v2
        .iter()
        .find(|spec| spec.name() == "exec")
        .map(ToolDefinition::description)
        .ok_or_else(|| "tool_host_code_mode_pins_skipped: missing emb exec v2".to_owned())?;

    if emb_pins.code_mode_calls.load(Ordering::SeqCst) == 0 || emb_exec_v1 != emb_exec_v2 {
        return Err(format!(
            "tool_host_code_mode_pins_skipped: EmbeddedToolRuntime exec description was not pinned (pin_calls={}, equal={})",
            emb_pins.code_mode_calls.load(Ordering::SeqCst),
            emb_exec_v1 == emb_exec_v2
        ));
    }

    *digest = fnv(*digest, rt_exec_v2.as_bytes());
    *digest = fnv(*digest, emb_exec_v2.as_bytes());
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 6. code_mode_exec_desc_platform_drift
// ---------------------------------------------------------------------------

fn check_code_mode_exec_desc_platform_drift(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:code-mode-exec-desc-platform");
    let headless = rng.chance(500_000);
    let omit_copy = rng.chance(500_000);
    let layout = ExecLayout {
        heading: Some(Arc::from(format!("## Seeded Tools ({seed})"))),
        undeclared: Arc::from([]),
        headless,
        omit_copy,
    };
    let defs = vec![
        StubTool::new(
            "exec_command",
            format!("Run command deterministic seed={seed}"),
            "cmd",
        )
        .definition(),
        StubTool::new(
            "inspect_state",
            format!("Inspect state nonce={:08x}", rng.draw()),
            "key",
        )
        .definition(),
    ];

    let full_desc = exec_description_with(&defs, &[], false, true, false, &layout);
    let full_desc_repeat = exec_description_with(&defs, &[], false, true, false, &layout);
    let compact_desc = exec_description_with(&defs, &[], false, true, true, &layout);
    let spec = exec_spec_with(&defs, &[], false, true, false, &layout);

    if full_desc != full_desc_repeat {
        return Err(
            "code_mode_exec_desc_platform_drift: exec_description_with is nondeterministic"
                .to_owned(),
        );
    }

    const NODE_BUILTINS_FRAGMENT: &str = "subset of Node's built-in modules and no npm";
    const NODE_PATH_FRAGMENT: &str = "`node:path`";
    const NO_NODE_COMPACT_FRAGMENT: &str = "strict-mode JavaScript engine with no Node, no file system, no network access and no console";

    if !full_desc.contains(NODE_BUILTINS_FRAGMENT) || !full_desc.contains(NODE_PATH_FRAGMENT) {
        return Err(
            "code_mode_exec_desc_platform_drift: full exec description missing Node builtins paragraph"
                .to_owned(),
        );
    }
    if !compact_desc.contains(NODE_BUILTINS_FRAGMENT)
        || compact_desc.contains(NO_NODE_COMPACT_FRAGMENT)
    {
        return Err(
            "code_mode_exec_desc_platform_drift: compact exec description drifted away from Node builtins"
                .to_owned(),
        );
    }
    if !spec.description().contains(NODE_BUILTINS_FRAGMENT) {
        return Err(
            "code_mode_exec_desc_platform_drift: exec_spec_with missing Node builtins paragraph"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, full_desc.as_bytes());
    *digest = fnv(*digest, compact_desc.as_bytes());
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 7. code_mode_replay_wall_time_resets
// ---------------------------------------------------------------------------

struct HoldToolset {
    release: Arc<AtomicBool>,
}

impl CodeModeToolset for HoldToolset {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![json!({
            "kind": "function",
            "name": "hold",
            "tool_name": "hold",
            "description": "Holds until released"
        })]
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        if name != "hold" {
            return Box::pin(async { ToolOutput::error("unexpected tool") });
        }
        if !self.release.load(Ordering::SeqCst) {
            return Box::pin(std::future::pending());
        }
        Box::pin(async { ToolOutput::text("released-ok") })
    }
}

struct NullCodeModeObserver;

impl CodeModeObserver for NullCodeModeObserver {
    fn update(&mut self, _update: CodeModeUpdate<'_>) {}
}

fn sim_cell_context(session: &str, call_id: &str) -> OwnedToolContext {
    OwnedToolContext {
        instruction_revision: None,
        model: String::new(),
        session_id: session.to_owned(),
        root_session_id: None,
        call_id: call_id.to_owned(),
        turn_id: None,
        history: Arc::default(),
        output_token_budget: nanocode_code_mode::contract::DEFAULT_TOOL_OUTPUT_TOKENS,
        host_context: None,
        tool_settings: Default::default(),
        cell_gate: None,
        deferred_output: false,
    }
}

fn spin_cell<T>(
    future: &mut Pin<&mut impl Future<Output = T>>,
    spawned: &mut Vec<nanocode_platform::HostFuture>,
    clock: &Clock,
) -> Option<T> {
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..OBSERVER_SPINS_MAX {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return Some(value);
        }
        spawned.extend(host::spawned().into_iter().map(|(future, _)| future));
        spawned.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
        if !clock.advance_to_next() {
            std::thread::yield_now();
        }
    }
    None
}

fn render_output_text(output: &ToolOutputBody) -> String {
    match output {
        ToolOutputBody::Text(text) => text.clone(),
        ToolOutputBody::Content(items) => items
            .iter()
            .filter_map(|item| match item {
                ToolOutputContent::InputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
    }
}

fn parse_wall_time_seconds(rendered: &str) -> Option<f64> {
    let line = rendered
        .lines()
        .find(|line| line.starts_with("Wall time "))?;
    let rest = line.strip_prefix("Wall time ")?;
    let number = rest.strip_suffix(" seconds")?;
    number.parse::<f64>().ok()
}

fn check_code_mode_replay_wall_time(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:code-mode-replay-wall-time");
    let yield_ms = rng.range(120, 350);
    let advance_ms = rng.range(4_000, 6_500);
    let session_id = format!("pc-cell-wall-{seed:016x}");
    let call_id = format!("exec-wall-{seed:016x}");
    let source = format!(
        "// @exec: {{\"yield_time_ms\": {yield_ms}}}\nconst res = await tools.hold({{}});\ntext(res);\n"
    );

    let clock = Clock::new();
    let rendered = host::entered(seed ^ 0x707, &clock, || -> Result<String, String> {
        let store = Arc::new(MemoryGates::new());
        let release = Arc::new(AtomicBool::new(false));
        let toolset = Arc::new(HoldToolset {
            release: Arc::clone(&release),
        });

        let mut first = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
        first.set_journals(CellJournals::with_sink(GateCells::new_sync(
            Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>,
        )));

        let mut spawned = Vec::new();
        {
            let exec = first.execute(
                &source,
                Arc::clone(&toolset) as Arc<dyn CodeModeToolset>,
                sim_cell_context(&session_id, &call_id),
            );
            let mut exec = std::pin::pin!(exec);
            let execution = spin_cell(&mut exec, &mut spawned, &clock).ok_or_else(|| {
                "code_mode_replay_wall_time_resets: initial exec never yielded".to_owned()
            })?;
            if !execution.cell.is_some_and(|cell| cell.running) {
                return Err(
                    "code_mode_replay_wall_time_resets: initial exec finished instead of yielding"
                        .to_owned(),
                );
            }
        }
        // Drop the first runtime and all its background tasks to force cold journal revival.
        spawned.clear();
        drop(first);

        // Advance simulated wall clock across the cold pause, then release the nested tool.
        clock.skip(Duration::from_millis(advance_ms));
        release.store(true, Ordering::SeqCst);

        let mut second = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(2)));
        second.set_journals(CellJournals::with_sink(GateCells::new_sync(
            Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>,
        )));

        let mut observer = NullCodeModeObserver;
        let recovered = {
            let recover = second.recover_with_updates(
                Arc::clone(&toolset) as Arc<dyn CodeModeToolset>,
                sim_cell_context(&session_id, &call_id),
                &mut observer,
            );
            let mut recover = std::pin::pin!(recover);
            spin_cell(&mut recover, &mut spawned, &clock)
                .ok_or_else(|| {
                    "code_mode_replay_wall_time_resets: recover_with_updates never settled"
                        .to_owned()
                })?
                .ok_or_else(|| {
                    "code_mode_replay_wall_time_resets: recover_with_updates returned None"
                        .to_owned()
                })?
        };
        spawned.clear();
        drop(second);

        Ok(render_output_text(&recovered.output))
    })?;

    let reported_s = parse_wall_time_seconds(&rendered).ok_or_else(|| {
        format!(
            "code_mode_replay_wall_time_resets: recovered output lacked Wall time header: {rendered:?}"
        )
    })?;
    let expected_min_s = ((yield_ms + advance_ms) as f64 / 1000.0) - 0.5;
    if reported_s < expected_min_s {
        return Err(format!(
            "code_mode_replay_wall_time_resets: recovered Wall time reset to {reported_s:.1}s (expected >= {expected_min_s:.1}s for yield={yield_ms}ms + advance={advance_ms}ms); output={rendered:?}"
        ));
    }

    *digest = fnv(*digest, rendered.as_bytes());
    stats.runtime_checks += 1;
    stats.cold_resumes += 1;
    Ok(())
}

// ---------------------------------------------------------------------------
// 8. subagents_id_before_preamble
// ---------------------------------------------------------------------------

fn extract_prompt_text(value: &Value) -> String {
    fn collect(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(s) => out.push(s.clone()),
            Value::Array(items) => {
                for item in items {
                    collect(item, out);
                }
            }
            Value::Object(map) => {
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    out.push(text.to_owned());
                    return;
                }
                for key in [
                    "instruction",
                    "Text",
                    "Content",
                    "prompt",
                    "input",
                    "message",
                    "content",
                    "parts",
                    "blocks",
                ] {
                    if let Some(child) = map.get(key) {
                        collect(child, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    collect(value, &mut parts);
    parts.join("\n")
}

fn check_subagents_id_after_preamble(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "runtime:subagents-id-before-preamble");
    let root_session = format!("pc-subagent-root-{seed:016x}");
    let sibling_count = usize::try_from(rng.range(2, 4)).unwrap_or(2);
    let task_a = format!("Analyze shard A nonce={:08x}", rng.draw());
    let task_b = format!("Analyze shard B nonce={:08x}", rng.draw());

    let clock = Clock::new();
    let captured = host::entered(
        seed ^ 0x808,
        &clock,
        || -> Result<Vec<(AgentId, String)>, String> {
            let script = Script {
                steps_max: 1,
                step_latency_ms_min: 5_000,
                step_latency_ms_max: 5_000,
                restore_latency_ms_max: 10,
                shutdown_latency_ms_max: 10,
                mutation: AgentsMutation::None,
            };
            let ledger = Ledger::new(seed ^ 0x809, script, Arc::clone(&clock));
            let (registry, control, _updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
            let root = AgentHandle::new(
                root_session.as_str(),
                simulated_model(),
                Arc::new(ScriptedFactory::new(Arc::clone(&ledger))),
            );

            let mut tasks = Vec::with_capacity(sibling_count);
            for index in 0..sibling_count {
                let task_text = if index == sibling_count - 2 {
                    task_a.clone()
                } else if index == sibling_count - 1 {
                    task_b.clone()
                } else {
                    format!("Warmup sibling {index} seed={seed}")
                };
                tasks.push(AgentTask {
                    role: format!("worker-{index}"),
                    task: task_text,
                    output_schema: Value::Object(serde_json::Map::new()),
                });
            }

            let observed_sessions: Arc<Atom<Vec<String>>> = Arc::new(Atom::new(Vec::new()));
            let observed_sink = Arc::clone(&observed_sessions);
            let outcome: Arc<Atom<Option<Result<Vec<(AgentId, String)>, String>>>> =
                Arc::new(Atom::new(None));
            let outcome_slot = Arc::clone(&outcome);

            let task_ledger = Arc::clone(&ledger);
            let task_root_session = root_session.clone();
            let mut executor = Executor::new(
                Arc::clone(&clock),
                Rng::derive(seed, "runtime:subagents-exec"),
            );
            let ended = executor.run(
            vec![Box::pin(async move {
                let res = async {
                    let reports = start_agents_observed(
                        &root,
                        &registry,
                        &task_root_session,
                        tasks,
                        move |child_session| {
                            observed_sink.update(|list| list.push(child_session.to_owned()));
                        },
                    )
                    .await
                    .map_err(|error| format!("start_agents_observed: {error}"))?;

                    let sessions = observed_sessions.read(Clone::clone);
                    if reports.len() != sessions.len() || reports.len() < 2 {
                        return Err(format!(
                            "subagents_id_before_preamble: expected >=2 reports matching sessions, got {} reports and {} sessions",
                            reports.len(),
                            sessions.len()
                        ));
                    }

                    let mut prompts = Vec::with_capacity(reports.len());
                    for (report, child_session) in reports.iter().zip(&sessions) {
                        let (_, input) = task_ledger
                            .pending_turn(child_session)
                            .ok_or_else(|| {
                                format!(
                                    "subagents_id_before_preamble: missing pending turn for child {} ({child_session})",
                                    report.agent_id
                                )
                            })?;
                        prompts.push((report.agent_id, extract_prompt_text(&input)));
                    }

                    control.cancel_all(&task_root_session).await;
                    Ok(prompts)
                }
                .await;
                let mut res = Some(res);
                outcome_slot.update(|slot| *slot = res.take());
            })],
            None,
        );
            if ended != Ended::Finished {
                return Err(format!(
                    "subagents_id_before_preamble: executor ended as {ended:?}"
                ));
            }
            outcome
                .update(|slot| slot.take())
                .ok_or_else(|| "subagents_id_before_preamble: task produced no result".to_owned())?
        },
    )?;

    let (id_a, prompt_a) = &captured[captured.len() - 2];
    let (id_b, prompt_b) = &captured[captured.len() - 1];
    if id_a == id_b {
        return Err(format!(
            "subagents_id_before_preamble: sibling subagents received duplicate ID {id_a}"
        ));
    }

    const ID_MARKER: &str = "Your agent ID is ";
    const TASK_MARKER: &str = "\n\nDelegated task:\n";

    fn split_prompt<'a>(id: AgentId, prompt: &'a str) -> Result<(&'a str, &'a str), String> {
        let id_pos = prompt.find(ID_MARKER).ok_or_else(|| {
            format!("subagents_id_before_preamble: prompt for agent {id} missing {ID_MARKER:?}")
        })?;
        let task_pos = prompt.find(TASK_MARKER).ok_or_else(|| {
            format!("subagents_id_before_preamble: prompt for agent {id} missing {TASK_MARKER:?}")
        })?;
        if id_pos >= task_pos {
            return Err(format!(
                "subagents_id_before_preamble: agent {id} ID marker appeared after Delegated task"
            ));
        }
        let expected_id_clause = format!("{ID_MARKER}{id}.");
        let after_id = &prompt[id_pos..task_pos];
        let between_id_and_task = after_id.strip_prefix(&expected_id_clause).ok_or_else(|| {
            format!(
                "subagents_id_before_preamble: expected clause {expected_id_clause:?}, got {after_id:?}"
            )
        })?;
        Ok((&prompt[..id_pos], between_id_and_task))
    }

    let (prefix_a, tail_a) = split_prompt(*id_a, prompt_a)?;
    let (prefix_b, tail_b) = split_prompt(*id_b, prompt_b)?;

    if prefix_a != prefix_b {
        return Err(format!(
            "subagents_id_before_preamble: sibling preambles before {ID_MARKER:?} diverged"
        ));
    }
    for required in [
        "Act as a specialist subagent.",
        "The runtime automatically places agents you delegate beneath you in the task tree.",
        "send_agent_message",
        "submit_result({output})",
        "If the receipt says superseded, follow the updated instructions instead.",
    ] {
        if !prefix_a.contains(required) {
            return Err(format!(
                "subagents_id_before_preamble: static preamble before {ID_MARKER:?} is missing {required:?} (ID was placed too early, breaking cross-sibling prompt cache prefix sharing)"
            ));
        }
    }
    if !tail_a.is_empty() || !tail_b.is_empty() {
        return Err(format!(
            "subagents_id_before_preamble: static text remained between agent ID and Delegated task: tail_a={tail_a:?}, tail_b={tail_b:?}"
        ));
    }

    *digest = fnv(*digest, prefix_a.as_bytes());
    *digest = fnv(*digest, id_a.to_string().as_bytes());
    *digest = fnv(*digest, id_b.to_string().as_bytes());
    stats.runtime_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}
