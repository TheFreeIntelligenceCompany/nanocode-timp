use std::{collections::VecDeque, future::Future, path::PathBuf, sync::Arc, time::Duration};

use nanocode::{
    FunctionHandler, FunctionTool, Nanocode, PromptRequest, Thinking, Tools,
    pi::{
        AnthropicEndpoint, CacheRetention, ContextFile, FAMILY, HAND_TOOLS, OpenAiEndpoint, Pi,
        PiBuilder, PiCheckpointPayload, PiContent, PiExtract, PiHarness, PiMessage, ProviderKind,
        anthropic, openai,
    },
};
use nanocode_agent_core::{HarnessFamily, Lineage, ModelSelection, Origin, SessionCheckpoint};
use nanocode_backend_pi::{GoogleEndpoint, google};
use nanocode_gatelog::{Codec, Key, MemoryGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_http::{
    StatusCode,
    layer::{BoxFuture, Error as HttpError, Request, Response, Sender},
};
use nanocode_sync::Atom;
use nanocode_tool_host::effects::{EffectClass, Recovered};
use serde_json::{Map, Value, json};

use crate::{
    executor::{Clock, Ended, Executor, Task},
    host,
    rng::{Rng, fnv},
    sqlstore::SimSql,
    steercarry::event_stream,
};

use super::{PromptCacheMutation, PromptCacheStats};

const CLAUDE_MODEL: &str = "claude-opus-5-5";
const GEMINI_ALIAS_MODEL: &str = "gemini-3.1-pro-preview";
const GEMINI_DATED_MODEL: &str = "gemini-3.1-pro-preview-05-20";

struct NoEffects;

impl nanocode_gates::Tools for NoEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::None
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        _key: &'a Key,
    ) -> nanocode::HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async { Ok(Recovered::NotDispatched) })
    }
}

struct DummyHandler;

impl FunctionHandler for DummyHandler {
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let name = name.to_owned();
        Box::pin(async move { Ok(Value::String(format!("ok:{name}"))) })
    }
}

struct ScriptedSseSender {
    replies: Atom<VecDeque<String>>,
    bodies: Atom<Vec<Value>>,
}

impl ScriptedSseSender {
    fn new(replies: Vec<String>) -> Self {
        Self {
            replies: Atom::new(VecDeque::from(replies)),
            bodies: Atom::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<Value> {
        (*self.bodies.get()).clone()
    }
}

impl Sender for ScriptedSseSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            let raw = request.body.collect().await?;
            let body: Value = serde_json::from_slice(&raw)
                .map_err(|error| HttpError::new(format!("invalid pi request json: {error}")))?;
            self.bodies.update(|seen| seen.push(body.clone()));
            let sse = self
                .replies
                .update(VecDeque::pop_front)
                .ok_or_else(|| HttpError::new("ScriptedSseSender ran out of scripted replies"))?;
            Ok(Response::new(
                StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn anthropic_sse(model: &str, text: &str) -> String {
    let start = json!({
        "type": "message_start",
        "message": {
            "id": "msg_sim",
            "model": model,
            "usage": {
                "input_tokens": 120,
                "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 80,
                "output_tokens": 1
            }
        }
    });
    let blk_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {"type": "text", "text": ""}
    });
    let blk_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": text}
    });
    let blk_stop = json!({"type": "content_block_stop", "index": 0});
    let msg_delta = json!({
        "type": "message_delta",
        "delta": {"stop_reason": "end_turn"},
        "usage": {"output_tokens": 12}
    });
    let msg_stop = json!({"type": "message_stop"});
    format!(
        "data: {start}\n\ndata: {blk_start}\n\ndata: {blk_delta}\n\ndata: {blk_stop}\n\ndata: {msg_delta}\n\ndata: {msg_stop}\n\n"
    )
}

fn openai_sse(model: &str, text: &str) -> String {
    let delta = json!({"type": "response.output_text.delta", "delta": text});
    let done_item = json!({
        "type": "response.output_item.done",
        "item": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "model": model,
            "status": "completed",
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": {"cached_tokens": 20},
                "output_tokens": 10,
                "output_tokens_details": {"reasoning_tokens": 0}
            }
        }
    });
    format!("data: {delta}\n\ndata: {done_item}\n\ndata: {completed}\n\n")
}

fn google_sse(reported_model: &str, thinking: Option<(&str, &str)>, text: &str) -> String {
    let mut parts = Vec::new();
    if let Some((thought, sig)) = thinking {
        parts.push(json!({
            "thought": true,
            "text": thought,
            "thoughtSignature": sig,
        }));
    }
    parts.push(json!({"text": text}));
    let chunk = json!({
        "candidates": [{
            "content": {"role": "model", "parts": parts},
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 100,
            "cachedContentTokenCount": 0,
            "candidatesTokenCount": 15,
            "thoughtsTokenCount": 8
        },
        "modelVersion": reported_model,
    });
    format!("data: {chunk}\n\n")
}

fn open_pi_gatelog(gates: &Arc<MemoryGates>) -> Arc<GateFacts> {
    Arc::new(
        GateFacts::new(GateConfig {
            store: Arc::clone(gates) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: Default::default(),
                seen: Window::Turns(8),
                thinking: ThinkingRetention::Session,
            },
            extract: Arc::new(PiExtract::new(
                HAND_TOOLS.iter().map(|s| (*s).to_owned()).collect(),
            )),
            tools: Arc::new(NoEffects),
            workspace: None,
        })
        .pin_model_boundaries(),
    )
}

fn run_sim<T>(
    seed: u64,
    clock: &Arc<Clock>,
    label: &str,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let result = std::cell::RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, label));
    let task: Task<'_> = Box::pin(async {
        result.replace(Some(work.await));
    });
    let deadline = clock.now_ns().saturating_add(86_400_000_000_000);
    let ended = executor.run(vec![task], Some(deadline));
    drop(executor);
    loop {
        let spawned = host::spawned();
        if spawned.is_empty() {
            break;
        }
        drop(spawned);
    }
    match (ended, result.into_inner()) {
        (Ended::Finished, Some(res)) => res,
        (other, Some(Err(err))) => Err(format!("{label} ended {other:?}: {err}")),
        (other, _) => Err(format!("{label} did not finish cleanly: {other:?}")),
    }
}

fn sim_uuid(rng: &mut Rng) -> String {
    let a = rng.draw();
    let b = rng.draw();
    format!(
        "{:08x}-{:04x}-7{:03x}-8{:03x}-{:012x}",
        (a >> 32) as u32,
        ((a >> 16) & 0xffff) as u16,
        (a & 0x0fff) as u16,
        ((b >> 48) & 0x0fff) as u16,
        b & 0x0000_ffff_ffff_ffff,
    )
}

fn shuffle<T>(rng: &mut Rng, items: &mut [T]) {
    let n = items.len();
    for i in (1..n).rev() {
        let j = (rng.draw() as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn anthropic_endpoint() -> AnthropicEndpoint {
    AnthropicEndpoint {
        base_url: "https://api.anthropic.com".to_owned(),
        api_key: Some("sim-key".to_owned()),
        subscription: false,
    }
}

fn openai_endpoint() -> OpenAiEndpoint {
    OpenAiEndpoint {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: Some("sim-key".to_owned()),
        subscription: false,
        model_prefix: None,
    }
}

fn google_endpoint() -> GoogleEndpoint {
    GoogleEndpoint {
        base_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
        api_key: Some("sim-key".to_owned()),
    }
}

fn has_one_hour_ttl(body: &Value) -> bool {
    let sys_1h = body["system"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|b| b.pointer("/cache_control/ttl") == Some(&json!("1h")))
    });
    let tools_1h = body["tools"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|t| t.pointer("/cache_control/ttl") == Some(&json!("1h")))
    });
    sys_1h || tools_1h
}

fn check_resume_rebuilds_prefix(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0001, "pi");
    let session_id = sim_uuid(&mut rng);
    let inst_v1 = format!("PI_INST_V1_{:016x}", rng.draw());
    let inst_v2 = format!("PI_INST_V2_{:016x}", rng.draw());
    let ctx_v1 = format!("PI_CTX_V1_{:016x}", rng.draw());
    let ctx_v2 = format!("PI_CTX_V2_{:016x}", rng.draw());
    let desc_v1 = format!("Pi tool v1 {:08x}", rng.draw() as u32);
    let desc_v2 = format!("Pi tool v2 {:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0001, &clock);
    // SIMULATED_START_UNIX_SECS = 1_794_441_600 = 2026-11-12 00:00:00 UTC.
    // Advance to 23:55 UTC on Day 1.
    clock.skip(Duration::from_secs(23 * 3600 + 55 * 60));

    let gates = Arc::new(MemoryGates::new());
    let workspace = PathBuf::from(format!("/workspace/pi-resume-{seed}"));

    let body1 = run_sim(seed, &clock, "pi_resume_turn1", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let inst_v1 = inst_v1.clone();
        let ctx_v1 = ctx_v1.clone();
        let desc_v1 = desc_v1.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "day1-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .tool(FunctionTool::new(
                    "probe_alpha",
                    desc_v1,
                    json!({"type": "object", "properties": {"a": {"type": "string"}}}),
                    Arc::new(DummyHandler),
                ))
                .build()
                .map_err(|e| format!("pi resume tools v1: {e}"))?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools)
                .context_files(vec![ContextFile {
                    path: "AGENTS.md".to_owned(),
                    content: ctx_v1,
                }]);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .instructions(inst_v1)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi resume runtime v1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi resume spawn v1: {e}"))?;
            let res = agent
                .prompt(PromptRequest::new("hello day 1").request_id("pi-res-t1"))
                .await
                .map_err(|e| format!("pi resume prompt1: {e}"))?
                .result()
                .await
                .map_err(|e| format!("pi resume result1: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            if res.final_message != "day1-ok" {
                return Err(format!(
                    "pi resume turn1 unexpected reply: {:?}",
                    res.final_message
                ));
            }
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi resume turn1 captured no request".to_owned())
        }
    })?;

    // Advance 10 minutes across UTC midnight -> 00:05 UTC on Day 2 (2026-11-13).
    clock.skip(Duration::from_secs(10 * 60));

    let body2 = run_sim(seed, &clock, "pi_resume_turn2", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let inst_v2 = inst_v2.clone();
        let ctx_v2 = ctx_v2.clone();
        let desc_v2 = desc_v2.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "day2-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .tool(FunctionTool::new(
                    "probe_alpha",
                    desc_v2,
                    json!({"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "integer"}}}),
                    Arc::new(DummyHandler),
                ))
                .tool(FunctionTool::new(
                    "probe_beta",
                    "Added after midnight resume",
                    json!({"type": "object", "properties": {}}),
                    Arc::new(DummyHandler),
                ))
                .build()
                .map_err(|e| format!("pi resume tools v2: {e}"))?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools)
                .context_files(vec![ContextFile {
                    path: "AGENTS.md".to_owned(),
                    content: ctx_v2,
                }]);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .instructions(inst_v2)
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi resume runtime v2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi resume spawn v2: {e}"))?;
            let res = agent
                .prompt(PromptRequest::new("hello day 2").request_id("pi-res-t2"))
                .await
                .map_err(|e| format!("pi resume prompt2: {e}"))?
                .result()
                .await
                .map_err(|e| format!("pi resume result2: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            if res.final_message != "day2-ok" {
                return Err(format!(
                    "pi resume turn2 unexpected reply: {:?}",
                    res.final_message
                ));
            }
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi resume turn2 captured no request".to_owned())
        }
    })?;

    // Compare system text & tools ignoring cache_control ttl differences (since >5m elapsed between turns).
    let sys_texts = |body: &Value| -> Result<Vec<String>, String> {
        body["system"]
            .as_array()
            .ok_or_else(|| "pi resume missing system array".to_owned())?
            .iter()
            .map(|b| {
                b["text"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "pi resume system block missing text".to_owned())
            })
            .collect()
    };
    let tool_defs = |body: &Value| -> Result<Vec<Value>, String> {
        let arr = body["tools"]
            .as_array()
            .ok_or_else(|| "pi resume missing tools array".to_owned())?;
        Ok(arr
            .iter()
            .map(|t| {
                let mut cloned = t.clone();
                if let Some(obj) = cloned.as_object_mut() {
                    obj.remove("cache_control");
                }
                cloned
            })
            .collect())
    };

    let sys1 = sys_texts(&body1)?;
    let sys2 = sys_texts(&body2)?;
    if sys1 != sys2 {
        return Err(
            "pi_resume_rebuilds_prefix: Turn 2 system_prompt diverged from Turn 1 after midnight GateLog resume"
                .to_owned(),
        );
    }
    let sys1_joined = sys1.join("\n");
    if !sys1_joined.contains(&inst_v1)
        || !sys1_joined.contains(&ctx_v1)
        || sys1_joined.contains(&inst_v2)
        || sys1_joined.contains(&ctx_v2)
    {
        return Err(
            "pi_resume_rebuilds_prefix: pinned system_prompt did not preserve Day 1 instructions/context"
                .to_owned(),
        );
    }

    let tools1_str = serde_json::to_string(&tool_defs(&body1)?).map_err(|e| e.to_string())?;
    let tools2_str = serde_json::to_string(&tool_defs(&body2)?).map_err(|e| e.to_string())?;
    if tools1_str != tools2_str {
        return Err(
            "pi_resume_rebuilds_prefix: Turn 2 tools[] diverged from Turn 1 after midnight GateLog resume"
                .to_owned(),
        );
    }
    if tools2_str.contains("probe_beta") {
        return Err(
            "pi_resume_rebuilds_prefix: Turn 2 tools[] leaked post-resume probe_beta".to_owned(),
        );
    }

    let msgs2_str = serde_json::to_string(&body2["messages"]).map_err(|e| e.to_string())?;
    if !msgs2_str.contains("<system-reminder>")
        || !msgs2_str.contains("Current UTC date is now 2026-11-13.")
    {
        return Err(
            "pi_resume_rebuilds_prefix: Turn 2 missing trailing <system-reminder> drift/date notice"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, sys1_joined.as_bytes());
    *digest = fnv(*digest, tools1_str.as_bytes());
    stats.pi_checks += 1;
    stats.cold_resumes += 1;
    stats.midnight_rollovers += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_google_alias_strips_thought_signature(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0002, "pi");
    let session_id = sim_uuid(&mut rng);
    let thought_text = format!("reasoning step {:016x}", rng.draw());
    // 32 ASCII alnum chars -> divisible by 4, satisfies is_valid_thought_signature.
    let thought_sig = format!(
        "SIG0{:012x}{:016x}",
        rng.draw() & 0x0000_ffff_ffff_ffff,
        rng.draw()
    );
    let answer_1 = format!("answer-one-{:08x}", rng.draw() as u32);

    // 1. Direct wire builder check with dated alias reported_model vs configured alias.
    let direct_msgs = vec![
        PiMessage::user_text("first question"),
        PiMessage::Assistant {
            content: vec![
                PiContent::Thinking {
                    thinking: thought_text.clone(),
                    signature: Some(thought_sig.clone()),
                },
                PiContent::Text {
                    text: answer_1.clone(),
                },
            ],
            model: Some(GEMINI_DATED_MODEL.to_owned()),
            provider: Some(ProviderKind::Google),
        },
        PiMessage::user_text("follow up"),
    ];
    let direct_body = google::build_request_body(
        google::GoogleRequestOptions {
            model: GEMINI_ALIAS_MODEL,
            thinking: Thinking::High,
            max_output_tokens: 16_384,
        },
        "system prompt",
        &direct_msgs,
        &[],
    );
    let has_thought_sig = |body: &Value| -> bool {
        body["contents"].as_array().is_some_and(|contents| {
            contents.iter().any(|c| {
                c["role"].as_str() == Some("model")
                    && c["parts"].as_array().is_some_and(|parts| {
                        parts.iter().any(|p| {
                            p["thought"] == Value::Bool(true)
                                && p["thoughtSignature"].as_str() == Some(thought_sig.as_str())
                        })
                    })
            })
        })
    };
    if !has_thought_sig(&direct_body) {
        return Err(
            "pi_google_alias_strips_thought_signature: direct google::build_request_body stripped thoughtSignature on dated model alias"
                .to_owned(),
        );
    }

    // 2. Full durable GateLog Turn 1 -> cold-reopen -> Turn 2 on Pi Google Gemini.
    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0002, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = PathBuf::from(format!("/workspace/pi-google-{seed}"));

    run_sim(seed, &clock, "pi_google_turn1", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let thought_text = thought_text.clone();
        let thought_sig = thought_sig.clone();
        let answer_1 = answer_1.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![google_sse(
                GEMINI_DATED_MODEL,
                Some((&thought_text, &thought_sig)),
                &answer_1,
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .google(google_endpoint())
                .google_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::High)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(GEMINI_ALIAS_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi google runtime1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi google spawn1: {e}"))?;
            let res = agent
                .prompt(PromptRequest::new("question 1").request_id("pi-goog-t1"))
                .await
                .map_err(|e| format!("pi google prompt1: {e}"))?
                .result()
                .await
                .map_err(|e| format!("pi google result1: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            if res.final_message != answer_1 {
                return Err(format!(
                    "pi google turn1 reply mismatch: {:?}",
                    res.final_message
                ));
            }
            Ok(())
        }
    })?;

    let turn2_body = run_sim(seed, &clock, "pi_google_turn2", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![google_sse(
                GEMINI_DATED_MODEL,
                None,
                "answer-two",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .google(google_endpoint())
                .google_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::High)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(GEMINI_ALIAS_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi google runtime2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi google spawn2: {e}"))?;
            agent
                .prompt(PromptRequest::new("question 2").request_id("pi-goog-t2"))
                .await
                .map_err(|e| format!("pi google prompt2: {e}"))?
                .result()
                .await
                .map_err(|e| format!("pi google result2: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi google turn2 captured no body".to_owned())
        }
    })?;

    if !has_thought_sig(&turn2_body) {
        return Err(
            "pi_google_alias_strips_thought_signature: resumed Turn 2 Gemini request stripped thoughtSignature or rewrote Thinking to plain text"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, direct_body.to_string().as_bytes());
    *digest = fnv(*digest, turn2_body.to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_resume_drops_one_hour_cache(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0003, "pi");
    let session_id = sim_uuid(&mut rng);
    let p1 = format!("t1-{:08x}", rng.draw() as u32);
    let p2 = format!("t2-{:08x}", rng.draw() as u32);
    let p3 = format!("t3-{:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0003, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = PathBuf::from(format!("/workspace/pi-1h-{seed}"));

    let (body1, body2) = run_sim(seed, &clock, "pi_1h_turns12", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        let clock = Arc::clone(&clock);
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![
                anthropic_sse(CLAUDE_MODEL, "r1"),
                anthropic_sse(CLAUDE_MODEL, "r2"),
            ]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .cache_retention(CacheRetention::Long)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi 1h runtime1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi 1h spawn1: {e}"))?;
            agent
                .prompt(PromptRequest::new(p1).request_id("pi-1h-t1"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;

            clock.skip(Duration::from_secs(6 * 60));

            agent
                .prompt(PromptRequest::new(p2).request_id("pi-1h-t2"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;

            let mut captured = sender.captured();
            if captured.len() != 2 {
                return Err(format!("pi 1h expected 2 requests, got {}", captured.len()));
            }
            let b2 = captured.pop().expect("b2");
            let b1 = captured.pop().expect("b1");
            Ok((b1, b2))
        }
    })?;

    if !has_one_hour_ttl(&body1) || !has_one_hour_ttl(&body2) {
        return Err(
            "pi_resume_drops_one_hour_cache: CacheRetention::Long must emit ttl=1h on Turns 1 and 2"
                .to_owned(),
        );
    }

    // Advance 10m and cold-reopen GateLog.
    clock.skip(Duration::from_secs(10 * 60));

    let body3 = run_sim(seed, &clock, "pi_1h_turn3", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "r3",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi 1h runtime2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi 1h spawn2: {e}"))?;
            agent
                .prompt(PromptRequest::new(p3).request_id("pi-1h-t3"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi 1h turn3 captured no request".to_owned())
        }
    })?;

    if !has_one_hour_ttl(&body3) {
        return Err(
            "pi_resume_drops_one_hour_cache: Turn 3 dropped ttl=1h after cold GateLog resume"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, body2["system"].to_string().as_bytes());
    *digest = fnv(*digest, body3["system"].to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_subagent_promotes_one_hour_cache(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0004, "pi");
    let root_id = sim_uuid(&mut rng);
    let subagent_id = sim_uuid(&mut rng);
    let p1 = format!("sub-t1-{:08x}", rng.draw() as u32);
    let p2 = format!("sub-t2-{:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0004, &clock);
    let workspace = PathBuf::from(format!("/workspace/pi-sub-{seed}"));

    let (body1, body2) = run_sim(seed, &clock, "pi_subagent_1h", {
        let clock = Arc::clone(&clock);
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![
                anthropic_sse(CLAUDE_MODEL, "sub-r1"),
                anthropic_sse(CLAUDE_MODEL, "sub-r2"),
            ]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let kv = SimSql::open(seed, &clock);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .durability(store)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi subagent runtime: {e}"))?;

            let lineage = Lineage::new(root_id.clone(), Some(root_id), Origin::Subagent, 1);
            let payload =
                PiCheckpointPayload::new(CLAUDE_MODEL.to_owned(), Thinking::Low, Vec::new())
                    .to_value();
            let checkpoint = SessionCheckpoint::native(
                subagent_id.clone(),
                ModelSelection::new(HarnessFamily::new(FAMILY), CLAUDE_MODEL),
                Thinking::Low,
                lineage,
                subagent_id,
                None,
                true,
                payload,
            );
            let (agent, _events) = runtime
                .resume(checkpoint)
                .await
                .map_err(|e| format!("pi subagent resume: {e}"))?;

            agent
                .prompt(PromptRequest::new(p1).request_id("pi-sub-t1"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;

            // Advance >5m. Subagents MUST NOT promote to 1h cache.
            clock.skip(Duration::from_secs(6 * 60));

            agent
                .prompt(PromptRequest::new(p2).request_id("pi-sub-t2"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;

            let mut captured = sender.captured();
            if captured.len() != 2 {
                return Err(format!(
                    "pi subagent expected 2 requests, got {}",
                    captured.len()
                ));
            }
            let b2 = captured.pop().expect("b2");
            let b1 = captured.pop().expect("b1");
            Ok((b1, b2))
        }
    })?;

    if has_one_hour_ttl(&body1) || has_one_hour_ttl(&body2) {
        return Err(
            "pi_subagent_promotes_one_hour_cache: Pi Anthropic subagent promoted to ttl=1h"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, body1["system"].to_string().as_bytes());
    *digest = fnv(*digest, body2["system"].to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_openai_retention_missing(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0005, "pi");
    let models = ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-5.4", "gpt-4.1"];
    let model = models[(rng.draw() as usize) % models.len()];
    let session_id = sim_uuid(&mut rng);
    let prompt = format!("oai retention check {:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0005, &clock);
    let workspace = PathBuf::from(format!("/workspace/pi-oai-ret-{seed}"));

    let (short_body, long_body) = run_sim(seed, &clock, "pi_openai_retention", {
        let session_id = session_id.clone();
        let clock_inner = Arc::clone(&clock);
        let workspace = workspace.clone();
        async move {
            let sender_short = Arc::new(ScriptedSseSender::new(vec![openai_sse(model, "ok")]));
            let tools_short = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness_short = PiHarness::new()
                .openai(openai_endpoint())
                .sender(Arc::clone(&sender_short) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools_short);
            let kv_short = SimSql::open(seed, &clock_inner);
            let store_short =
                nanocode::session_store(kv_short.store()).map_err(|e| e.to_string())?;
            let runtime_short = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace.clone())
                .durability(store_short)
                .pi(harness_short)
                .for_backend::<Pi>()
                .model(model.to_owned())
                .build()
                .map_err(|e| format!("pi oai short runtime: {e}"))?;
            let (agent_short, _events) = runtime_short
                .spawn()
                .session_id(session_id.clone())
                .build()
                .await
                .map_err(|e| format!("pi oai short spawn: {e}"))?;
            agent_short
                .prompt(PromptRequest::new(prompt.clone()).request_id("pi-oai-short"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent_short.shutdown().await.map_err(|e| e.to_string())?;
            let short_req = sender_short
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi oai short captured no request".to_owned())?;

            let sender_long = Arc::new(ScriptedSseSender::new(vec![openai_sse(model, "ok")]));
            let tools_long = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness_long = PiHarness::new()
                .openai(openai_endpoint())
                .sender(Arc::clone(&sender_long) as Arc<dyn Sender>)
                .cache_retention(CacheRetention::Long)
                .workspace(workspace.clone())
                .tools(tools_long);
            let kv_long = SimSql::open(seed ^ 1, &clock_inner);
            let store_long = nanocode::session_store(kv_long.store()).map_err(|e| e.to_string())?;
            let runtime_long = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .durability(store_long)
                .pi(harness_long)
                .for_backend::<Pi>()
                .model(model.to_owned())
                .build()
                .map_err(|e| format!("pi oai long runtime: {e}"))?;
            let (agent_long, _events) = runtime_long
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi oai long spawn: {e}"))?;
            agent_long
                .prompt(PromptRequest::new(prompt).request_id("pi-oai-long"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent_long.shutdown().await.map_err(|e| e.to_string())?;
            let long_req = sender_long
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi oai long captured no request".to_owned())?;
            Ok((short_req, long_req))
        }
    })?;

    if short_body.get("prompt_cache_retention").is_some()
        || short_body.get("prompt_cache_options").is_some()
    {
        return Err(format!(
            "pi_short_retention_emits_long_cache: default Short retention for {model} must omit prompt_cache_retention and prompt_cache_options, got retention={:?} options={:?}",
            short_body.get("prompt_cache_retention"),
            short_body.get("prompt_cache_options")
        ));
    }
    if short_body.get("prompt_cache_key").and_then(Value::as_str) != Some(session_id.as_str()) {
        return Err(format!(
            "pi_openai_retention_missing: short prompt_cache_key mismatch: {:?}",
            short_body.get("prompt_cache_key")
        ));
    }
    if model.starts_with("gpt-6") {
        if long_body
            .pointer("/prompt_cache_options/ttl")
            .and_then(Value::as_str)
            != Some("30m")
        {
            return Err(format!(
                "pi_openai_retention_missing: expected prompt_cache_options.ttl=30m for {model} with CacheRetention::Long, got {:?}",
                long_body.get("prompt_cache_options")
            ));
        }
    } else if long_body
        .get("prompt_cache_retention")
        .and_then(Value::as_str)
        != Some("24h")
    {
        return Err(format!(
            "pi_openai_retention_missing: expected prompt_cache_retention=24h for {model} with CacheRetention::Long, got {:?}",
            long_body.get("prompt_cache_retention")
        ));
    }
    if long_body.get("prompt_cache_key").and_then(Value::as_str) != Some(session_id.as_str()) {
        return Err(format!(
            "pi_openai_retention_missing: long prompt_cache_key mismatch: {:?}",
            long_body.get("prompt_cache_key")
        ));
    }
    let body = long_body;

    *digest = fnv(*digest, body.to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_openai_assistant_id_shifts(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0006, "pi");
    let session_id = sim_uuid(&mut rng);
    let u0 = format!("prepended-earlier-{:016x}", rng.draw());
    let u1 = format!("first-user-{:016x}", rng.draw());
    let u2 = format!("follow-up-{:016x}", rng.draw());
    let assistant_text = format!("assistant-stable-body-{:016x}", rng.draw());
    let alt_text = format!("assistant-different-body-{:016x}", rng.draw());

    let assistant_msg = PiMessage::Assistant {
        content: vec![PiContent::Text {
            text: assistant_text,
        }],
        model: Some("gpt-6.2-astra".to_owned()),
        provider: Some(ProviderKind::OpenAi),
    };
    let alt_msg = PiMessage::Assistant {
        content: vec![PiContent::Text { text: alt_text }],
        model: Some("gpt-6.2-astra".to_owned()),
        provider: Some(ProviderKind::OpenAi),
    };

    let history_a = vec![
        PiMessage::user_text(u1.clone()),
        assistant_msg.clone(),
        PiMessage::user_text(u2.clone()),
    ];
    let history_b = vec![
        PiMessage::user_text(u0),
        PiMessage::user_text(u1.clone()),
        assistant_msg,
        PiMessage::user_text(u2.clone()),
    ];
    let history_alt = vec![PiMessage::user_text(u1), alt_msg, PiMessage::user_text(u2)];

    let endpoint = openai_endpoint();
    let opts = openai::OpenAiRequestOptions {
        model: "gpt-6.2-astra",
        session_id: &session_id,
        thinking: Thinking::Medium,
        max_output_tokens: Some(16_384),
    };

    let body_a = openai::build_request_body(&endpoint, opts, "sys", &history_a, &[]);
    let body_b = openai::build_request_body(&endpoint, opts, "sys", &history_b, &[]);
    let body_alt = openai::build_request_body(&endpoint, opts, "sys", &history_alt, &[]);

    let extract_assistant_id = |body: &Value| -> Result<String, String> {
        body["input"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["role"].as_str() == Some("assistant"))
            })
            .and_then(|item| item["id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| "pi_openai_assistant_id_shifts: missing assistant item id".to_owned())
    };

    let id_a = extract_assistant_id(&body_a)?;
    let id_b = extract_assistant_id(&body_b)?;
    let id_alt = extract_assistant_id(&body_alt)?;

    if !id_a.starts_with("msg_") || id_a != id_b {
        return Err(format!(
            "pi_openai_assistant_id_shifts: assistant item id shifted when prepending an earlier message ({id_a:?} vs {id_b:?})"
        ));
    }
    if id_a == id_alt {
        return Err(format!(
            "pi_openai_assistant_id_shifts: distinct assistant texts collided on id {id_a:?}"
        ));
    }

    *digest = fnv(*digest, id_a.as_bytes());
    *digest = fnv(*digest, body_b["input"].to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn build_pi_tool_schema(rng: &mut Rng, idx: usize) -> Value {
    let mut keys = vec!["zebra", "alpha", "mango", "delta"];
    shuffle(rng, &mut keys);
    let mut props = Map::new();
    for key in keys {
        props.insert(
            format!("{key}_{idx}"),
            json!({
                "type": "string",
                "description": format!("arg {key} for pi tool {idx}")
            }),
        );
    }
    let mut root = Map::new();
    root.insert("type".to_owned(), Value::String("object".to_owned()));
    root.insert("properties".to_owned(), Value::Object(props));
    Value::Object(root)
}

fn check_tool_order_shuffled(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0007, "pi");
    let base_names = [
        "AAA_pi", "zebra_pi", "alpha_pi", "mango_pi", "delta_pi", "omega_pi", "kappa_pi",
    ];
    let mut specs_a: Vec<(String, String, Value)> = base_names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            (
                format!("{name}_{:04x}", rng.draw() as u16),
                format!("Custom pi tool {name} #{i}"),
                build_pi_tool_schema(&mut rng, i),
            )
        })
        .collect();
    let mut specs_b = specs_a.clone();
    shuffle(&mut rng, &mut specs_a);
    shuffle(&mut rng, &mut specs_b);
    if specs_a.iter().zip(specs_b.iter()).all(|(a, b)| a.0 == b.0) {
        specs_b.swap(0, 1);
    }

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0007, &clock);
    let workspace = PathBuf::from(format!("/workspace/pi-tools-{seed}"));

    let run_order = |label: &str, specs: Vec<(String, String, Value)>| -> Result<Value, String> {
        let workspace = workspace.clone();
        let clock_inner = Arc::clone(&clock);
        run_sim(seed, &clock, label, async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "ok",
            )]));
            let mut tb = Tools::builder()
                .without_defaults()
                .exposure(nanocode_tool_host::ToolExposure::DirectOnly)
                .tool(FunctionTool::new(
                    "read",
                    "Read file",
                    json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
                    Arc::new(DummyHandler),
                ))
                .tool(FunctionTool::new(
                    "bash",
                    "Run shell command",
                    json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
                    Arc::new(DummyHandler),
                ));
            for (name, desc, schema) in specs {
                tb = tb.tool(FunctionTool::new(
                    name,
                    desc,
                    schema,
                    Arc::new(DummyHandler),
                ));
            }
            let tools = tb.build().map_err(|e| format!("pi tools build: {e}"))?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let kv = SimSql::open(seed, &clock_inner);
            let store = nanocode::session_store(kv.store()).map_err(|e| e.to_string())?;
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .durability(store)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi tool order runtime: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .build()
                .await
                .map_err(|e| format!("pi tool order spawn: {e}"))?;
            agent
                .prompt(PromptRequest::new("hello").request_id("pi-tool-order"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi tool order captured no request".to_owned())
        })
    };

    let body_a = run_order("pi_tool_order_a", specs_a)?;
    let body_b = run_order("pi_tool_order_b", specs_b)?;

    let tools_a = serde_json::to_string(&body_a["tools"]).map_err(|e| e.to_string())?;
    let tools_b = serde_json::to_string(&body_b["tools"]).map_err(|e| e.to_string())?;
    let names_a: Vec<&str> = body_a["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str())
        .collect();
    let read_pos = names_a.iter().position(|n| *n == "read");
    let bash_pos = names_a.iter().position(|n| *n == "bash");
    let aaa_pos = names_a.iter().position(|n| n.starts_with("AAA_pi"));
    if let (Some(r), Some(b), Some(a)) = (read_pos, bash_pos, aaa_pos)
        && !(r < b && b < a)
    {
        return Err(format!(
            "pi_tool_order_shuffled: canonical hand-tool + sorted extra ordering violated: {names_a:?}"
        ));
    }
    if tools_a != tools_b {
        return Err(
            "pi_tool_order_shuffled: tools[] differed when registering 6 non-hand tools in two orders"
                .to_owned(),
        );
    }
    let sys_a = serde_json::to_string(&body_a["system"]).map_err(|e| e.to_string())?;
    let sys_b = serde_json::to_string(&body_b["system"]).map_err(|e| e.to_string())?;
    if sys_a != sys_b {
        return Err(
            "pi_tool_order_shuffled: system_prompt differed when registering 6 non-hand tools in two orders"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, tools_a.as_bytes());
    *digest = fnv(*digest, sys_a.as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_resume_drops_thinking(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0008, "pi");
    let session_id = sim_uuid(&mut rng);
    let p1 = format!("think-t1-{:08x}", rng.draw() as u32);
    let p2 = format!("think-t2-{:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0008, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = PathBuf::from(format!("/workspace/pi-think-{seed}"));

    let body1 = run_sim(seed, &clock, "pi_thinking_turn1", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "t1-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi think runtime1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi think spawn1: {e}"))?;
            agent
                .set_thinking(Thinking::High)
                .await
                .map_err(|e| format!("pi set_thinking: {e}"))?;
            agent
                .prompt(PromptRequest::new(p1).request_id("pi-think-t1"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi think turn1 captured no request".to_owned())
        }
    })?;

    if body1
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        != Some("high")
    {
        return Err(format!(
            "pi_resume_drops_thinking: Turn 1 did not apply set_thinking(High): {:?}",
            body1.get("output_config")
        ));
    }

    let body2 = run_sim(seed, &clock, "pi_thinking_turn2", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "t2-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi think runtime2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi think spawn2: {e}"))?;
            agent
                .prompt(PromptRequest::new(p2).request_id("pi-think-t2"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi think turn2 captured no request".to_owned())
        }
    })?;

    if body2
        .pointer("/output_config/effort")
        .and_then(Value::as_str)
        != Some("high")
    {
        return Err(format!(
            "pi_resume_drops_thinking: Turn 2 dropped Thinking::High after cold GateLog resume: {:?}",
            body2.get("output_config")
        ));
    }

    *digest = fnv(*digest, body1["output_config"].to_string().as_bytes());
    *digest = fnv(*digest, body2["output_config"].to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_resume_drops_developer_message(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_0009, "pi");
    let session_id = sim_uuid(&mut rng);
    let dev_marker = format!("PI_DEV_MSG_{:016x}", rng.draw());
    let p1 = format!("dev-t1-{:08x}", rng.draw() as u32);
    let p2 = format!("dev-t2-{:08x}", rng.draw() as u32);

    let clock = Clock::new();
    host::enter(seed ^ 0x7069_0009, &clock);
    let gates = Arc::new(MemoryGates::new());
    let workspace = PathBuf::from(format!("/workspace/pi-dev-{seed}"));

    run_sim(seed, &clock, "pi_devmsg_turn1", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let dev_marker = dev_marker.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "t1-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi devmsg runtime1: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi devmsg spawn1: {e}"))?;
            agent
                .prompt(PromptRequest::new(p1).request_id("pi-dev-t1"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent
                .append_developer_message(dev_marker)
                .await
                .map_err(|e| format!("pi append_developer_message: {e}"))?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            Ok(())
        }
    })?;

    let body2 = run_sim(seed, &clock, "pi_devmsg_turn2", {
        let gates = Arc::clone(&gates);
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            let sender = Arc::new(ScriptedSseSender::new(vec![anthropic_sse(
                CLAUDE_MODEL,
                "t2-ok",
            )]));
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|e| e.to_string())?;
            let harness = PiHarness::new()
                .anthropic(anthropic_endpoint())
                .anthropic_sender(Arc::clone(&sender) as Arc<dyn Sender>)
                .workspace(workspace.clone())
                .tools(tools);
            let facts = open_pi_gatelog(&gates);
            let runtime = Nanocode::builder()
                .runner_management(false)
                .thinking(Thinking::Low)
                .workspace(workspace)
                .gates(facts)
                .pi(harness)
                .for_backend::<Pi>()
                .model(CLAUDE_MODEL.to_owned())
                .build()
                .map_err(|e| format!("pi devmsg runtime2: {e}"))?;
            let (agent, _events) = runtime
                .spawn()
                .session_id(session_id)
                .build()
                .await
                .map_err(|e| format!("pi devmsg spawn2: {e}"))?;
            agent
                .prompt(PromptRequest::new(p2).request_id("pi-dev-t2"))
                .await
                .map_err(|e| e.to_string())?
                .result()
                .await
                .map_err(|e| e.to_string())?;
            agent.shutdown().await.map_err(|e| e.to_string())?;
            sender
                .captured()
                .into_iter()
                .next()
                .ok_or_else(|| "pi devmsg turn2 captured no request".to_owned())
        }
    })?;

    let msgs2 = serde_json::to_string(&body2["messages"]).map_err(|e| e.to_string())?;
    if !msgs2.contains(&dev_marker) {
        return Err(
            "pi_resume_drops_developer_message: developer message missing from Turn 2 wire request after cold GateLog resume"
                .to_owned(),
        );
    }

    *digest = fnv(*digest, msgs2.as_bytes());
    stats.pi_checks += 1;
    stats.cold_resumes += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_upstream_pi_defaults_and_wire(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x7069_000a, "pi");
    let session_id = sim_uuid(&mut rng);
    let sys = format!("upstream-pi-sys-{:016x}", rng.draw());

    let anth_msgs = vec![
        PiMessage::user_text("u1"),
        PiMessage::Assistant {
            content: vec![PiContent::Text {
                text: "a1".to_owned(),
            }],
            model: Some(CLAUDE_MODEL.to_owned()),
            provider: Some(ProviderKind::Anthropic),
        },
        PiMessage::user_text("u2"),
    ];
    let anth_short = anthropic::build_request(
        CLAUDE_MODEL,
        &sys,
        &anth_msgs,
        &[],
        Thinking::Low,
        4096,
        false,
    );
    if has_one_hour_ttl(&anth_short) {
        return Err(
            "pi_short_retention_emits_long_cache: Pi Anthropic default Short emitted ttl=1h"
                .to_owned(),
        );
    }
    if anth_short
        .pointer("/messages/0/content/0/cache_control")
        .is_some()
        || anth_short
            .pointer("/messages/2/content/0/cache_control/type")
            .and_then(Value::as_str)
            != Some("ephemeral")
    {
        return Err(format!(
            "pi_short_retention_emits_long_cache: Pi Anthropic breakpoints must tag only last user message: {anth_short}"
        ));
    }

    let sub_ep = OpenAiEndpoint {
        base_url: "https://chatgpt.com/backend-api/codex".to_owned(),
        api_key: Some("tok".to_owned()),
        subscription: true,
        model_prefix: None,
    };
    let tool_msgs = vec![
        PiMessage::user_text("run tool"),
        PiMessage::Assistant {
            content: vec![PiContent::ToolCall {
                id: "call_1|fc_1".to_owned(),
                name: "read".to_owned(),
                arguments: json!({"path": "a.rs"}),
            }],
            model: Some("gpt-6.2-astra".to_owned()),
            provider: Some(ProviderKind::OpenAi),
        },
        PiMessage::ToolResult {
            tool_call_id: "call_1|fc_1".to_owned(),
            tool_name: "read".to_owned(),
            content: vec![PiContent::Text {
                text: "ok".to_owned(),
            }],
            is_error: false,
        },
    ];
    let sub_body = openai::build_request_body(
        &sub_ep,
        openai::OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: &session_id,
            thinking: Thinking::High,
            max_output_tokens: Some(4096),
        },
        &sys,
        &tool_msgs,
        &[],
    );
    if sub_body.get("instructions").is_some() {
        return Err(
            "pi_subscription_uses_top_level_instructions: Pi OpenAI subscription emitted top-level instructions instead of leading developer item"
                .to_owned(),
        );
    }
    if sub_body.pointer("/input/0/role").and_then(Value::as_str) != Some("developer")
        || sub_body.pointer("/input/0/content").and_then(Value::as_str) != Some(sys.as_str())
    {
        return Err(
            "pi_subscription_uses_top_level_instructions: Pi OpenAI subscription missing leading developer item"
                .to_owned(),
        );
    }
    let fn_call_status = sub_body
        .get("input")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        })
        .and_then(|item| item.get("status").and_then(Value::as_str));
    if fn_call_status != Some("completed") {
        return Err(format!(
            "pi_openai_function_call_omits_status: replayed function_call missing status=completed, got {fn_call_status:?}"
        ));
    }

    let none_body = openai::build_request_body_with_retention(
        &openai_endpoint(),
        openai::OpenAiRequestOptions {
            model: "gpt-6.2-astra",
            session_id: &session_id,
            thinking: Thinking::Low,
            max_output_tokens: Some(4096),
        },
        &sys,
        &tool_msgs,
        &[],
        CacheRetention::None,
    );
    if none_body.get("prompt_cache_key").is_some()
        || none_body
            .pointer("/prompt_cache_options/mode")
            .and_then(Value::as_str)
            != Some("explicit")
    {
        return Err(format!(
            "pi CacheRetention::None on gpt-6.2 must omit prompt_cache_key and emit prompt_cache_options.mode=explicit: {none_body}"
        ));
    }

    *digest = fnv(*digest, anth_short.to_string().as_bytes());
    *digest = fnv(*digest, sub_body.to_string().as_bytes());
    *digest = fnv(*digest, none_body.to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 1;
    Ok(())
}

fn check_pi_google_upstream_alignment(
    seed: u64,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    let mut rng = Rng::derive(seed ^ 0x5110_0010, "pi_google_upstream");
    let session_id = sim_uuid(&mut rng);
    let expected_hash = nanocode_backend_pi::google::hash_session_id(&session_id);

    // 1. Raw unsigned thought on a tool-call turn must be dropped (upstream agy 1.5.30 parity),
    // while signed thoughts remain preserved.
    let messages = vec![
        PiMessage::user_text("run tool"),
        PiMessage::Assistant {
            content: vec![
                PiContent::Thinking {
                    thinking: "unsigned raw thought".to_owned(),
                    signature: None,
                },
                PiContent::ToolCall {
                    id: "call_u1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: json!({"x": 1}),
                },
                PiContent::GoogleThoughtSignature {
                    signature: "QUJDRA==".to_owned(),
                    tool_call_id: Some("call_u1".to_owned()),
                },
            ],
            model: Some(GEMINI_ALIAS_MODEL.to_owned()),
            provider: Some(ProviderKind::Google),
        },
        PiMessage::ToolResult {
            tool_call_id: "call_u1".to_owned(),
            tool_name: "echo".to_owned(),
            content: vec![PiContent::Text {
                text: "ok".to_owned(),
            }],
            is_error: false,
        },
    ];
    let mut body = google::build_request_body(
        google::GoogleRequestOptions {
            model: GEMINI_ALIAS_MODEL,
            thinking: Thinking::High,
            max_output_tokens: 8192,
        },
        "sys",
        &messages,
        &[],
    );
    let model_parts = body
        .pointer("/contents/1/parts")
        .and_then(Value::as_array)
        .ok_or("pi_google_upstream: missing model parts")?;
    if model_parts
        .iter()
        .any(|p| p.get("thought").and_then(Value::as_bool) == Some(true))
    {
        return Err(format!(
            "pi_google_raw_thoughts_echoed: unsigned thought echoed on tool-call turn: {model_parts:?}"
        ));
    }
    if model_parts
        .first()
        .and_then(|p| p.get("thoughtSignature"))
        .and_then(Value::as_str)
        != Some("QUJDRA==")
    {
        return Err(format!(
            "pi_google_upstream: functionCall lost thoughtSignature: {model_parts:?}"
        ));
    }

    // 2. Default Google endpoint attaches FNV-1a-64 i64 sessionId; custom base URL omits it!
    let default_ep = GoogleEndpoint {
        base_url: nanocode_backend_pi::DEFAULT_GOOGLE_BASE_URL.to_owned(),
        api_key: Some("sim-key".to_owned()),
    };
    google::attach_session_id(&mut body, &default_ep, &session_id);
    if body.get("sessionId").and_then(Value::as_str) != Some(expected_hash.as_str()) {
        return Err(format!(
            "pi_google_session_id_omitted: default Google endpoint missing sessionId {expected_hash:?}, got {:?}",
            body.get("sessionId")
        ));
    }

    let mut custom_body = google::build_request_body(
        google::GoogleRequestOptions {
            model: GEMINI_ALIAS_MODEL,
            thinking: Thinking::High,
            max_output_tokens: 8192,
        },
        "sys",
        &messages,
        &[],
    );
    let custom_ep = GoogleEndpoint {
        base_url: "https://custom-gemini.example.test/v1beta".to_owned(),
        api_key: Some("sim-key".to_owned()),
    };
    google::attach_session_id(&mut custom_body, &custom_ep, &session_id);
    if custom_body.get("sessionId").is_some() {
        return Err(format!(
            "pi_google_upstream: custom Google base URL must omit sessionId, got {:?}",
            custom_body.get("sessionId")
        ));
    }

    *digest = fnv(*digest, body.to_string().as_bytes());
    stats.pi_checks += 1;
    stats.cache_hits += 2;
    Ok(())
}

pub fn run(
    seed: u64,
    _mutation: PromptCacheMutation,
    stats: &mut PromptCacheStats,
    digest: &mut u64,
) -> Result<(), String> {
    check_resume_rebuilds_prefix(seed, stats, digest)?;
    check_google_alias_strips_thought_signature(seed, stats, digest)?;
    check_resume_drops_one_hour_cache(seed, stats, digest)?;
    check_subagent_promotes_one_hour_cache(seed, stats, digest)?;
    check_openai_retention_missing(seed, stats, digest)?;
    check_openai_assistant_id_shifts(seed, stats, digest)?;
    check_tool_order_shuffled(seed, stats, digest)?;
    check_resume_drops_thinking(seed, stats, digest)?;
    check_resume_drops_developer_message(seed, stats, digest)?;
    check_upstream_pi_defaults_and_wire(seed, stats, digest)?;
    check_pi_google_upstream_alignment(seed, stats, digest)?;
    Ok(())
}
