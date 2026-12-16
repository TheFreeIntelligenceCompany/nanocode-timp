use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nanocode::{
    Agent, Claude, ClaudeClient, ForkRequest, Nanocode, PromptRequest, Thinking,
    antigravity::{AntigravityHarness, Auth, Endpoint, GoogleBuilder, Profile, Route},
    backend::{Prompt, SpawnOptions},
    claude::{
        ContentBlock, ContentDelta, MessageAccumulator, MessageChange, MessageResponse, Role,
        StopReason, StreamEvent as ClaudeStreamEvent, Usage as ClaudeUsage, UsageDelta,
        check_missing_blob_for_sim, sim as claude_sim,
        tools::{
            BashExecutor, BashRequest, BashResult, ClaudeBash, SessionEnvironment,
            bash::MAX_BACKGROUND_TIMEOUT_MS,
        },
        transport::{
            HttpError as ClaudeHttpError, HttpFuture as ClaudeHttpFuture,
            HttpRequest as ClaudeHttpRequest, HttpResponse as ClaudeHttpResponse,
            HttpTransport as ClaudeHttpTransport,
        },
    },
    oai::{CustomModel, ImageDetail, PromptInput, UserInput},
};
use nanocode_agent::{GateHolds, GateWakes};
use nanocode_agent_core::{ClaudeModel, ModelSelection};
use nanocode_backend_antigravity::{AntigravityExtract, InlineData, Part};
use nanocode_backend_codex::client::{Model as CodexModel, transport::translate_for_sim};
use nanocode_durability::StoreError;
use nanocode_gatelog::{Codec, GateStore, MemoryGates, Session, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFactLog, Policy, SharedGates, Window};
use nanocode_http::layer::{BoxFuture, Error as HttpError, Request, Response, Sender};
use nanocode_http::types::StatusCode;
use nanocode_sync::Atom;
use nanocode_tool_host::{
    ToolContext, ToolDefinition, ToolInput, ToolOutput,
    contract::{Tool, ToolOutputBody, ToolOutputContent, ToolResult},
};
use serde_json::{Value, json};

use crate::{
    antigravitydurable::{Gemini, agy_tools},
    executor::{Clock, Ended},
    rng::fnv,
    sqlstore::SimSql,
    steercarry::{epoch, event_stream},
    wire_parity::{WireParityMutation, WireParityStats},
};

struct ScriptedSender {
    bodies: Atom<Vec<Value>>,
    chunks: Atom<VecDeque<Value>>,
}

impl ScriptedSender {
    fn new(chunks: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            bodies: Atom::new(Vec::new()),
            chunks: Atom::new(chunks.into()),
        })
    }
}

impl Sender for ScriptedSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, HttpError>> {
        Box::pin(async move {
            let bytes = request.body.collect().await?;
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            self.bodies.update(|bodies| bodies.push(value.clone()));
            let next = self
                .chunks
                .update(VecDeque::pop_front)
                .unwrap_or_else(|| stop_chunk("fallback"));
            Ok(sse_response(next))
        })
    }
}

fn sse_response(chunk: Value) -> Response {
    let body = format!("data: {chunk}\n\n");
    Response::new(
        StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(body.into_bytes()) },
        )),
    )
}

fn stop_chunk(text: &str) -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": text}]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
        "modelVersion": "gemini-4-neon"
    })
}

fn finish_chunk(parts: Vec<Value>, finish_reason: Option<&str>) -> Value {
    let mut candidate = json!({"content": {"role": "model", "parts": parts}});
    if let Some(reason) = finish_reason {
        candidate["finishReason"] = json!(reason);
    }
    json!({
        "candidates": [candidate],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
        "modelVersion": "gemini-4-neon"
    })
}

fn agy_harness(sender: Arc<dyn Sender>) -> AntigravityHarness {
    AntigravityHarness::new()
        .direct_tools_for(|_| true)
        .endpoint(Endpoint {
            base_url: "http://silent.sim".to_owned(),
            auth: Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route: Route::GeminiApi,
            notice: None,
        })
        .sender(sender)
        .app_data(std::env::temp_dir().join("nanocode-sim-silent"))
}

struct MultimodalTool;

impl Tool for MultimodalTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            "inspect_media",
            "Return multimodal output",
            json!({"type": "object", "properties": {}}),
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
        Box::pin(async move {
            let mut output = ToolOutput::text("");
            output.output = ToolOutputBody::Content(vec![
                ToolOutputContent::InputText {
                    text: "tool caption".to_owned(),
                },
                ToolOutputContent::InputImage {
                    image_url: "DATA:IMAGE/PNG;BASE64,iVBORw0KGgo=".to_owned(),
                    detail: ImageDetail::Auto,
                },
                ToolOutputContent::InputImageFile {
                    file_id: "file_123".to_owned(),
                    detail: ImageDetail::Auto,
                },
                ToolOutputContent::InputAudio {
                    audio_url: "data:audio/wav;base64,UklGRg==".to_owned(),
                },
                ToolOutputContent::EncryptedContent {
                    encrypted_content: "enc".to_owned(),
                },
            ]);
            Ok(output)
        })
    }
}

fn build_agy_runtime(
    kv: &SimSql,
    sender: Arc<dyn Sender>,
    with_tool: bool,
) -> Result<Nanocode, String> {
    let mut tools_builder = agy_tools().into_builder();
    if with_tool {
        tools_builder = tools_builder.tool(MultimodalTool);
    }
    let tools = tools_builder
        .build()
        .map_err(|error| format!("tools build: {error}"))?;
    let store =
        nanocode::session_store(kv.store()).map_err(|error| format!("session store: {error}"))?;
    Nanocode::builder()
        .tools(tools)
        .durability(store)
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .google(agy_harness(sender).model("gemini-4-neon"))
        .for_backend::<Gemini>()
        .model("gemini-4-neon")
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

async fn check_antigravity_resume_session_id(kv: SimSql) -> Result<(), String> {
    let sender = ScriptedSender::new(vec![stop_chunk("turn one"), stop_chunk("turn two")]);
    let runtime = build_agy_runtime(&kv, Arc::clone(&sender) as Arc<dyn Sender>, false)?;
    let (agent, events) = runtime
        .spawn()
        .build()
        .await
        .map_err(|error| format!("spawn: {error}"))?;
    drop(events);
    let original_id = agent.session_id().to_owned();
    agent
        .prompt(PromptRequest::new("hello"))
        .await
        .map_err(|error| format!("prompt 1: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn 1: {error}"))?;
    let checkpoint = agent
        .checkpoint()
        .await
        .map_err(|error| format!("checkpoint: {error}"))?;
    let (resumed, events2) = runtime
        .resume(checkpoint)
        .await
        .map_err(|error| format!("resume: {error}"))?;
    drop(events2);
    if resumed.session_id() != original_id {
        return Err(format!(
            "NC-C3-01: resume minted session {} instead of {original_id}",
            resumed.session_id()
        ));
    }
    resumed
        .prompt(PromptRequest::new("again"))
        .await
        .map_err(|error| format!("prompt 2: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn 2: {error}"))?;
    let bodies = sender.bodies.get();
    if bodies.len() != 2 || bodies[0]["systemInstruction"] != bodies[1]["systemInstruction"] {
        return Err("NC-C3-01: systemInstruction drifted across resume".to_owned());
    }
    Ok(())
}

async fn check_antigravity_eof_and_blocks(kv: SimSql) -> Result<(), String> {
    let eof_sender = ScriptedSender::new(vec![finish_chunk(
        vec![json!({"text": "partial before drop"})],
        None,
    )]);
    let eof_rt = build_agy_runtime(&kv, Arc::clone(&eof_sender) as Arc<dyn Sender>, false)?;
    let (agent, _events) = eof_rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("eof spawn: {error}"))?;
    let outcome = agent
        .prompt(PromptRequest::new("eof test"))
        .await
        .map_err(|error| format!("eof admit: {error}"))?
        .result()
        .await;
    if outcome.is_ok() {
        return Err("NC-S2: mid-stream EOF without finishReason succeeded".to_owned());
    }
    if eof_sender.bodies.get().len() != 1 {
        return Err("NC-S2: delivered partial stream should not retry".to_owned());
    }

    let blocked_sender = ScriptedSender::new(vec![json!({
        "promptFeedback": {"blockReason": "SAFETY", "blockReasonMessage": "blocked"},
        "candidates": []
    })]);
    let blocked_rt = build_agy_runtime(&kv, Arc::clone(&blocked_sender) as Arc<dyn Sender>, false)?;
    let (blocked_agent, _events) = blocked_rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("blocked spawn: {error}"))?;
    let blocked_outcome = blocked_agent
        .prompt(PromptRequest::new("blocked test"))
        .await
        .map_err(|error| format!("blocked admit: {error}"))?
        .result()
        .await;
    if blocked_outcome.is_ok() || blocked_sender.bodies.get().len() != 1 {
        return Err("NC-S1: promptFeedback blockReason must fail immediately".to_owned());
    }
    Ok(())
}

async fn check_antigravity_finish_reasons(kv: SimSql) -> Result<(), String> {
    for reason in [
        "SAFETY",
        "RECITATION",
        "PROHIBITED_CONTENT",
        "BLOCKLIST",
        "SPII",
        "MALFORMED_FUNCTION_CALL",
        "UNEXPECTED_TOOL_CALL",
        "MAX_TOKENS",
    ] {
        let sender = ScriptedSender::new(vec![
            stop_chunk("stale earlier text"),
            finish_chunk(vec![json!({"text": "cut"})], Some(reason)),
        ]);
        let rt = build_agy_runtime(&kv, sender as Arc<dyn Sender>, false)?;
        let (agent, _events) = rt
            .spawn()
            .build()
            .await
            .map_err(|error| format!("spawn {reason}: {error}"))?;
        agent
            .prompt(PromptRequest::new("turn 1"))
            .await
            .map_err(|error| format!("admit 1 {reason}: {error}"))?
            .result()
            .await
            .map_err(|error| format!("turn 1 {reason}: {error}"))?;
        let second = agent
            .prompt(PromptRequest::new("turn 2"))
            .await
            .map_err(|error| format!("admit 2 {reason}: {error}"))?
            .result()
            .await;
        if second.is_ok() {
            return Err(format!(
                "NC-S1: finishReason={reason} without tool calls silently succeeded"
            ));
        }
    }

    let sender = ScriptedSender::new(vec![
        finish_chunk(
            vec![json!({"functionCall": {"name": "inspect_media", "args": {}}})],
            Some("MAX_TOKENS"),
        ),
        stop_chunk("done after tool"),
    ]);
    let rt = build_agy_runtime(&kv, sender as Arc<dyn Sender>, true)?;
    let (agent, _events) = rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("max_tokens tool spawn: {error}"))?;
    let outcome = agent
        .prompt(PromptRequest::new("use tool"))
        .await
        .map_err(|error| format!("max_tokens tool admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("NC-S1: MAX_TOKENS with tool call failed: {error}"))?;
    if outcome.final_message != "done after tool" {
        return Err(format!(
            "NC-S1: unexpected output {:?}",
            outcome.final_message
        ));
    }
    Ok(())
}

fn check_antigravity_wire_parity() -> Result<(), String> {
    let sample = Part::inline_data("image/png", "iVBORw0KGgo=");
    let mut written = Vec::new();
    sample
        .write_json(&mut written)
        .map_err(|error| error.to_string())?;
    if String::from_utf8(written).map_err(|error| error.to_string())? != sample.to_json().encode() {
        return Err(
            "NC-M1: Part::write_json diverged from Part::to_json for inlineData".to_owned(),
        );
    }
    let resp_part = Part::response_with_parts("view", "output", "ok", vec![sample]);
    let mut written_resp = Vec::new();
    resp_part
        .write_json(&mut written_resp)
        .map_err(|error| error.to_string())?;
    if String::from_utf8(written_resp).map_err(|error| error.to_string())?
        != resp_part.to_json().encode()
    {
        return Err(
            "NC-M1: Part::write_json diverged from Part::to_json for functionResponse.parts"
                .to_owned(),
        );
    }
    if InlineData::from_data_url("DATA:IMAGE/PNG;BASE64,AAAA").is_none() {
        return Err("NC-M1: case-insensitive data URL failed".to_owned());
    }
    Ok(())
}

async fn check_antigravity_multimodal(kv: SimSql) -> Result<(), String> {
    check_antigravity_wire_parity()?;
    let sender = ScriptedSender::new(vec![
        finish_chunk(
            vec![json!({"functionCall": {"name": "inspect_media", "args": {}}})],
            Some("STOP"),
        ),
        stop_chunk("saw media"),
    ]);
    let rt = build_agy_runtime(&kv, Arc::clone(&sender) as Arc<dyn Sender>, true)?;
    let (agent, _events) = rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("mm spawn: {error}"))?;
    let input = PromptInput::Content(vec![
        UserInput::Text {
            text: "inspect this".to_owned(),
        },
        UserInput::Image {
            image_url: "DATA:IMAGE/PNG;BASE64,iVBORw0KGgo=".to_owned(),
            detail: None,
        },
        UserInput::ImageFile {
            file_id: "file_99".to_owned(),
            detail: None,
        },
        UserInput::Audio {
            audio_url: "https://example.invalid/a.wav".to_owned(),
        },
    ]);
    let mut prompt = Prompt::new("");
    prompt.instruction = input;
    agent
        .prompt(PromptRequest::new(prompt))
        .await
        .map_err(|error| format!("mm admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("mm turn: {error}"))?;

    let bodies = sender.bodies.get();
    if bodies.len() != 2 {
        return Err(format!("NC-M1: expected 2 requests, got {}", bodies.len()));
    }
    let user_parts = bodies[0]["contents"][0]["parts"]
        .as_array()
        .ok_or("NC-M1: missing user parts")?;
    let user_text = user_parts[0]["text"].as_str().unwrap_or_default();
    if !user_text.contains("inspect this")
        || !user_text.contains("image file references")
        || !user_text.contains("audio")
    {
        return Err(format!(
            "NC-M1: missing user text or omission notices: {user_text}"
        ));
    }
    if user_parts
        .get(1)
        .and_then(|part| part.get("inlineData"))
        .and_then(|data| data.get("mimeType"))
        .and_then(Value::as_str)
        != Some("image/png")
    {
        return Err(format!(
            "NC-M1: missing inlineData in user prompt: {user_parts:?}"
        ));
    }
    let resp_parts = bodies[1]["contents"][2]["parts"]
        .as_array()
        .ok_or("NC-M1: missing functionResponse parts")?;
    let fr = &resp_parts[0]["functionResponse"];
    let fr_text = fr["response"]["output"].as_str().unwrap_or_default();
    if !fr_text.contains("tool caption")
        || !fr_text.contains("image file references")
        || !fr_text.contains("audio")
        || !fr_text.contains("encrypted")
    {
        return Err(format!("NC-M1: missing tool omission notices: {fr_text}"));
    }
    if fr["parts"][0]["inlineData"]["mimeType"].as_str() != Some("image/png") {
        return Err(format!(
            "NC-M1: missing tool inlineData in functionResponse: {fr}"
        ));
    }
    Ok(())
}

async fn check_antigravity_blob_images(kv: SimSql) -> Result<(), String> {
    use nanocode_durability::{BlobUrl, MemoryBlobStore};
    use nanocode_gates::GateFacts;
    use nanocode_tool_host::image::ImageHistory;

    let blobs = Arc::new(MemoryBlobStore::new());
    let prompt_data_url = "data:image/png;base64,iVBORw0KGgo=";
    let prompt_blob = BlobUrl::store_data_url(blobs.as_ref(), prompt_data_url)
        .await
        .map_err(|error| format!("store prompt blob: {error}"))?
        .ok_or("store prompt blob returned None")?
        .to_string();
    let inline_prompt_b64 = "AQIDBA==";

    // 1. Durable store + BlobStore: offloads inline data URLs and hydrates both
    // pre-stored blob URLs and offloaded tool images across cold resume.
    let sender = ScriptedSender::new(vec![
        finish_chunk(
            vec![json!({"functionCall": {"name": "inspect_media", "args": {}}})],
            Some("STOP"),
        ),
        stop_chunk("saw blobs"),
        stop_chunk("resumed with blobs"),
    ]);
    let tools = agy_tools()
        .into_builder()
        .tool(MultimodalTool)
        .build()
        .map_err(|error| format!("blob tools build: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("blob session store: {error}"))?;
    let runtime = Nanocode::builder()
        .tools(tools)
        .durability(store)
        .images(ImageHistory::default().with_blob_store(Arc::clone(&blobs) as _))
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .google(agy_harness(Arc::clone(&sender) as Arc<dyn Sender>).model("gemini-4-neon"))
        .for_backend::<Gemini>()
        .model("gemini-4-neon")
        .build()
        .map_err(|error| format!("blob runtime build: {error}"))?;

    let (agent, _events) = runtime
        .spawn()
        .build()
        .await
        .map_err(|error| format!("blob spawn: {error}"))?;
    let mut prompt = Prompt::new("");
    prompt.instruction = PromptInput::Content(vec![
        UserInput::Text {
            text: "inspect blob".to_owned(),
        },
        UserInput::Image {
            image_url: prompt_blob.clone(),
            detail: None,
        },
        UserInput::Image {
            image_url: format!("DATA:IMAGE/PNG;BASE64,{inline_prompt_b64}"),
            detail: None,
        },
    ]);
    agent
        .prompt(PromptRequest::new(prompt))
        .await
        .map_err(|error| format!("blob admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("blob turn: {error}"))?;

    if blobs.len() < 2 {
        return Err(format!(
            "NC-M2: expected inline prompt image to be offloaded to blob store, blobs={}",
            blobs.len()
        ));
    }
    let checkpoint = agent
        .checkpoint()
        .await
        .map_err(|error| format!("blob checkpoint: {error}"))?;
    let checkpoint_json = serde_json::to_string(&checkpoint)
        .map_err(|error| format!("serialize checkpoint: {error}"))?;
    if !checkpoint_json.contains("nanocode-blob:") {
        return Err("NC-M2: checkpoint did not persist nanocode-blob reference".to_owned());
    }
    if checkpoint_json.contains("iVBORw0KGgo=") || checkpoint_json.contains(inline_prompt_b64) {
        return Err(
            "NC-M2: checkpoint inlined base64 image data instead of offloading to blob store"
                .to_owned(),
        );
    }

    let (resumed, _resumed_events) = runtime
        .resume(checkpoint)
        .await
        .map_err(|error| format!("blob resume: {error}"))?;
    resumed
        .prompt(PromptRequest::new("follow up"))
        .await
        .map_err(|error| format!("blob follow up admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("blob follow up turn: {error}"))?;

    let bodies = sender.bodies.get();
    if bodies.len() != 3 {
        return Err(format!("NC-M2: expected 3 requests, got {}", bodies.len()));
    }
    for (idx, body) in bodies.iter().enumerate() {
        let first_inline = &body["contents"][0]["parts"][1]["inlineData"];
        let second_inline = &body["contents"][0]["parts"][2]["inlineData"];
        if first_inline["mimeType"].as_str() != Some("image/png")
            || first_inline["data"].as_str() != Some("iVBORw0KGgo=")
            || second_inline["mimeType"].as_str() != Some("image/png")
            || second_inline["data"].as_str() != Some(inline_prompt_b64)
        {
            return Err(format!(
                "NC-M2: request {idx} did not hydrate prompt blob inlineData: {body}"
            ));
        }
    }
    for idx in [1usize, 2usize] {
        let fr_inline =
            &bodies[idx]["contents"][2]["parts"][0]["functionResponse"]["parts"][0]["inlineData"];
        if fr_inline["mimeType"].as_str() != Some("image/png")
            || fr_inline["data"].as_str() != Some("iVBORw0KGgo=")
        {
            return Err(format!(
                "NC-M2: request {idx} did not hydrate tool functionResponse blob inlineData: {}",
                bodies[idx]
            ));
        }
    }

    // 2. Facts-only session with a host BlobStore must keep images inline and never
    // write new blobs outside its gate log.
    let facts_blobs = Arc::new(MemoryBlobStore::new());
    let facts_blob_url = BlobUrl::store_data_url(facts_blobs.as_ref(), prompt_data_url)
        .await
        .map_err(|error| format!("store facts blob: {error}"))?
        .ok_or("store facts blob returned None")?
        .to_string();
    let stored_before = facts_blobs.len();
    let gates = Arc::new(MemoryGates::new());
    let facts = Arc::new(GateFacts::new(GateConfig {
        store: Arc::clone(&gates) as SharedGates,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: Default::default(),
            seen: Window::Turns(4),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(AntigravityExtract::new(vec!["inspect_media".to_owned()])),
        tools: Arc::new(NoGateTools),
        workspace: None,
    }));
    let facts_sender = ScriptedSender::new(vec![
        finish_chunk(
            vec![json!({"functionCall": {"name": "inspect_media", "args": {}}})],
            Some("STOP"),
        ),
        stop_chunk("facts inline ok"),
    ]);
    let facts_tools = agy_tools()
        .into_builder()
        .tool(MultimodalTool)
        .build()
        .map_err(|error| format!("facts tools build: {error}"))?;
    let facts_rt = Nanocode::builder()
        .tools(facts_tools)
        .gates(facts)
        .images(ImageHistory::default().with_blob_store(Arc::clone(&facts_blobs) as _))
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .google(agy_harness(Arc::clone(&facts_sender) as Arc<dyn Sender>).model("gemini-4-neon"))
        .for_backend::<Gemini>()
        .model("gemini-4-neon")
        .build()
        .map_err(|error| format!("facts runtime build: {error}"))?;
    let (facts_agent, _events) = facts_rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("facts spawn: {error}"))?;
    let mut facts_prompt = Prompt::new("");
    facts_prompt.instruction = PromptInput::Content(vec![
        UserInput::Text {
            text: "facts inline".to_owned(),
        },
        UserInput::Image {
            image_url: facts_blob_url,
            detail: None,
        },
        UserInput::Image {
            image_url: format!("data:image/png;base64,{inline_prompt_b64}"),
            detail: None,
        },
    ]);
    facts_agent
        .prompt(PromptRequest::new(facts_prompt))
        .await
        .map_err(|error| format!("facts admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("facts turn: {error}"))?;
    if facts_blobs.len() != stored_before {
        return Err(format!(
            "NC-M2: facts-only session wrote {} blobs outside its gate log",
            facts_blobs.len() - stored_before
        ));
    }
    let facts_checkpoint = facts_agent
        .checkpoint()
        .await
        .map_err(|error| format!("facts checkpoint: {error}"))?;
    let facts_checkpoint_json = serde_json::to_string(&facts_checkpoint)
        .map_err(|error| format!("serialize facts checkpoint: {error}"))?;
    if facts_checkpoint_json.contains("nanocode-blob:")
        || !facts_checkpoint_json.contains("iVBORw0KGgo=")
        || !facts_checkpoint_json.contains(inline_prompt_b64)
    {
        return Err(
            "NC-M2: facts-only checkpoint referenced a host blob URL instead of holding inline base64"
                .to_owned(),
        );
    }

    // 3. Without a blob store, a nanocode-blob URL is omitted rather than sent as raw data.
    let no_blob_sender = ScriptedSender::new(vec![stop_chunk("no blob store")]);
    let no_blob_rt = build_agy_runtime(&kv, Arc::clone(&no_blob_sender) as Arc<dyn Sender>, false)?;
    let (no_blob_agent, _events) = no_blob_rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("no blob spawn: {error}"))?;
    let mut no_blob_prompt = Prompt::new("");
    no_blob_prompt.instruction = PromptInput::Content(vec![
        UserInput::Text {
            text: "inspect missing store".to_owned(),
        },
        UserInput::Image {
            image_url: prompt_blob,
            detail: None,
        },
    ]);
    no_blob_agent
        .prompt(PromptRequest::new(no_blob_prompt))
        .await
        .map_err(|error| format!("no blob admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("no blob turn: {error}"))?;
    let no_blob_bodies = no_blob_sender.bodies.get();
    let no_blob_parts = no_blob_bodies[0]["contents"][0]["parts"]
        .as_array()
        .ok_or("NC-M2: missing parts without blob store")?;
    if no_blob_parts
        .iter()
        .any(|part| part.get("inlineData").is_some())
    {
        return Err(format!(
            "NC-M2: sent inlineData when no blob store was configured: {no_blob_parts:?}"
        ));
    }
    let combined_text = no_blob_parts
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if !combined_text.contains("no blob store is configured") {
        return Err(format!(
            "NC-M2: missing omission notice without blob store: {combined_text}"
        ));
    }

    // 4. With a configured blob store that does not contain the referenced blob,
    // the request fails with a store error rather than sending a raw blob URL.
    let empty_blobs = Arc::new(MemoryBlobStore::new());
    let missing_sender = ScriptedSender::new(vec![stop_chunk("should not send")]);
    let missing_store = nanocode::session_store(kv.store())
        .map_err(|error| format!("missing blob session store: {error}"))?;
    let missing_rt = Nanocode::builder()
        .tools(agy_tools())
        .durability(missing_store)
        .images(ImageHistory::default().with_blob_store(empty_blobs))
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .google(agy_harness(Arc::clone(&missing_sender) as Arc<dyn Sender>).model("gemini-4-neon"))
        .for_backend::<Gemini>()
        .model("gemini-4-neon")
        .build()
        .map_err(|error| format!("missing blob runtime build: {error}"))?;
    let (missing_agent, _events) = missing_rt
        .spawn()
        .build()
        .await
        .map_err(|error| format!("missing blob spawn: {error}"))?;
    let mut missing_prompt = Prompt::new("");
    missing_prompt.instruction = PromptInput::Content(vec![
        UserInput::Text {
            text: "missing blob".to_owned(),
        },
        UserInput::Image {
            image_url: format!("nanocode-blob:image/png;b3:{}", "0".repeat(64)),
            detail: None,
        },
    ]);
    let missing_outcome = missing_agent
        .prompt(PromptRequest::new(missing_prompt))
        .await
        .map_err(|error| format!("missing blob admit: {error}"))?
        .result()
        .await;
    if missing_outcome.is_ok() || !missing_sender.bodies.get().is_empty() {
        return Err(
            "NC-M2: missing blob in configured store did not fail before sending".to_owned(),
        );
    }
    Ok(())
}

async fn check_antigravity_fast_mode_and_routed_spawn(kv: SimSql) -> Result<(), String> {
    let low = Profile::for_model("claude-sonnet-4-6")
        .with_level(Some("LOW"))
        .generation(8_192)
        .encode();
    let xhigh = Profile::for_model("claude-sonnet-4-6")
        .with_level(Some("XHIGH"))
        .generation(8_192)
        .encode();
    let minimal = Profile::for_model("claude-sonnet-4-6")
        .with_level(Some("MINIMAL"))
        .generation(8_192)
        .encode();
    if !low.contains("\"thinkingBudget\":1024")
        || !xhigh.contains("\"thinkingBudget\":6144")
        || !minimal.contains("\"includeThoughts\":false")
    {
        return Err(format!(
            "NC-C1-05: budget override failed: {low} / {xhigh} / {minimal}"
        ));
    }

    let sender = ScriptedSender::new(Vec::new());
    let runtime = build_agy_runtime(&kv, sender as Arc<dyn Sender>, false)?;
    let (parent, _events) = runtime
        .spawn()
        .build()
        .await
        .map_err(|error| format!("parent spawn: {error}"))?;
    if parent.set_fast_mode(true).await.is_ok() {
        return Err("NC-C1-05: Antigravity set_fast_mode(true) must be rejected".to_owned());
    }
    parent
        .set_thinking(Thinking::Low)
        .await
        .map_err(|error| format!("set_thinking: {error}"))?;
    let (child, _child_events) = parent
        .spawn_with(SpawnOptions::new().provider("antigravity"))
        .await
        .map_err(|error| format!("NC-C1-04 spawn_subagent: {error}"))?;
    let (_, child_thinking, _) = child
        .settings()
        .await
        .map_err(|error| format!("child settings: {error}"))?;
    if child_thinking != Thinking::Low {
        return Err(format!(
            "NC-C1-04: child inherited {child_thinking:?} instead of parent's live Thinking::Low"
        ));
    }
    parent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    if !matches!(
        parent.set_fast_mode(false).await,
        Err(nanocode::NanocodeError::AgentStopped)
    ) {
        return Err("NC-C1-05: set_fast_mode on stopped agent must return AgentStopped".to_owned());
    }
    Ok(())
}

fn check_claude_truncated_thinking() -> Result<(), String> {
    let mut acc = MessageAccumulator::new(ClaudeStreamEvent::MessageStart {
        message: MessageResponse {
            id: "msg_sim".to_owned(),
            role: Role::Assistant,
            model: "claude-sonnet-4-6".to_owned(),
            content: Vec::new(),
            stop_reason: None,
            stop_details: None,
            usage: ClaudeUsage::default(),
            container: None,
        },
    })
    .map_err(|error| format!("NC-S3 start: {error}"))?;
    acc.push(ClaudeStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::Thinking {
            thinking: String::new(),
            signature: String::new(),
            extra: Default::default(),
        },
    })
    .map_err(|error| format!("NC-S3 block start: {error}"))?;
    acc.push(ClaudeStreamEvent::ContentBlockDelta {
        index: 0,
        delta: ContentDelta::ThinkingDelta {
            thinking: "reasoning cut off".to_owned(),
        },
    })
    .map_err(|error| format!("NC-S3 delta: {error}"))?;
    acc.push(ClaudeStreamEvent::MessageDelta {
        delta: MessageChange {
            stop_reason: Some(StopReason::MaxTokens),
            stop_details: None,
            container: None,
        },
        usage: UsageDelta::default(),
    })
    .map_err(|error| format!("NC-S3 message delta: {error}"))?;
    acc.push(ClaudeStreamEvent::MessageStop)
        .map_err(|error| format!("NC-S3 message stop: {error}"))?;
    let message = acc
        .finish()
        .map_err(|error| format!("NC-S3: truncated thinking failed finish(): {error}"))?;
    if !matches!(
        message.content.first(),
        Some(ContentBlock::Thinking { thinking, .. }) if thinking == "reasoning cut off"
    ) {
        return Err("NC-S3: finished message missing truncated thinking block".to_owned());
    }
    Ok(())
}

struct NoGateTools;

impl nanocode_gates::Tools for NoGateTools {
    fn effect(&self, _name: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::None
    }
}

async fn check_corrupt_gate_records() -> Result<(), String> {
    let gates = Arc::new(MemoryGates::new());
    let shared: SharedGates = Arc::clone(&gates) as SharedGates;
    let config = Arc::new(GateConfig {
        store: Arc::clone(&shared),
        policy: Policy {
            codec: Codec::Plain,
            at_risk: Default::default(),
            seen: Window::Turns(4),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(AntigravityExtract::new(Vec::new())),
        tools: Arc::new(NoGateTools),
        workspace: None,
    });
    let facts = Arc::new(GateFactLog::new(config, Session::new("sess-corrupt")));

    GateHolds::open(Arc::clone(&facts), Arc::clone(&shared), "sess-missing")
        .await
        .map_err(|error| format!("NC-S4: missing hold record should default: {error}"))?;
    GateWakes::open(
        Arc::clone(&facts),
        Arc::clone(&shared),
        "sess-missing",
        None,
    )
    .await
    .map_err(|error| format!("NC-S4: missing wake record should default: {error}"))?;

    gates
        .put_record(&Session::new("nanocode-holds:sess-corrupt"), b"{not-json")
        .await
        .map_err(|error| format!("put corrupt hold: {error}"))?;
    gates
        .put_record(&Session::new("nanocode-wakes:sess-corrupt"), b"{not-json")
        .await
        .map_err(|error| format!("put corrupt wake: {error}"))?;

    if !matches!(
        GateHolds::open(Arc::clone(&facts), Arc::clone(&shared), "sess-corrupt").await,
        Err(StoreError::Backend(_))
    ) {
        return Err("NC-S4: corrupt hold record must return StoreError::Backend".to_owned());
    }
    if !matches!(
        GateWakes::open(facts, shared, "sess-corrupt", None).await,
        Err(StoreError::Backend(_))
    ) {
        return Err("NC-S4: corrupt wake record must return StoreError::Backend".to_owned());
    }
    Ok(())
}

fn check_codex_chat_multimodal() -> Result<(), String> {
    let tool_output = json!([
        {"type": "input_text", "text": "caption"},
        {"type": "input_image", "image_url": "DATA:IMAGE/PNG;BASE64,iVBORw0KGgo="},
        {"type": "input_image", "file_id": "file_abc"},
        {"type": "input_image", "image_url": "http://insecure.invalid/x.png"},
        {"type": "encrypted_content", "encrypted_content": "secret"}
    ]);
    let request = json!({
        "model": CodexModel::Kimi.as_str(),
        "instructions": "system",
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "view", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": tool_output}
        ]
    });
    let vision_body = translate_for_sim(&request, CodexModel::Kimi)
        .map_err(|error| format!("NC-M2 vision translate failed: {error}"))?;
    let vision_text = serde_json::to_string(&vision_body).map_err(|error| error.to_string())?;
    if !vision_text.contains("data:image/png;base64,iVBORw0KGgo=")
        || !vision_text.contains(CodexModel::Kimi.as_str())
        || !vision_text.contains("image file references")
        || !vision_text.contains("encrypted")
        || vision_text.contains("GLM-5.3")
    {
        return Err(format!("NC-M2 vision output unexpected: {vision_text}"));
    }

    let text_body = translate_for_sim(&request, CodexModel::Glm53)
        .map_err(|error| format!("NC-M2 text translate failed: {error}"))?;
    let text_json = serde_json::to_string(&text_body).map_err(|error| error.to_string())?;
    if !text_json.contains(CodexModel::Glm53.as_str())
        || !text_json.contains("encrypted")
        || text_json.contains("GLM-5.3")
    {
        return Err(format!("NC-M2 text-only output unexpected: {text_json}"));
    }
    let custom = CodexModel::Custom(CustomModel::new("custom-chat-v1"));
    let custom_body = translate_for_sim(&request, custom)
        .map_err(|error| format!("NC-M2 custom translate failed: {error}"))?;
    let custom_json = serde_json::to_string(&custom_body).map_err(|error| error.to_string())?;
    if !custom_json.contains("custom-chat-v1") || custom_json.contains("GLM-5.3") {
        return Err(format!("NC-M2 custom output unexpected: {custom_json}"));
    }
    Ok(())
}

fn run_async<F>(seed: u64, label: &str, build: impl FnOnce(SimSql) -> F) -> Result<(), String>
where
    F: Future<Output = Result<(), String>>,
{
    let clock = Clock::new();
    let kv = SimSql::open(seed, &clock);
    let future = build(kv);
    match crate::host::entered(seed, &clock, || epoch(seed, &clock, label, future)) {
        (Ended::Finished, Some(Ok(()))) => Ok(()),
        (Ended::Finished, Some(Err(error))) => Err(error),
        (ended, _) => Err(format!("{label}: ended {ended:?} without a result")),
    }
}

struct MockSleepExecutor {
    busy: bool,
}

impl BashExecutor for MockSleepExecutor {
    fn has_background_jobs(&self, _session: Option<&SessionEnvironment>) -> bool {
        self.busy
    }

    async fn execute(&self, _request: BashRequest) -> Result<BashResult, String> {
        Ok(BashResult {
            stdout: "ok".to_owned(),
            stderr: String::new(),
            exit_code: 0,
            truncated: false,
        })
    }
}

fn check_eval_drilldown_3_sync(mutation: WireParityMutation) -> Result<(), String> {
    let multimodal_ok = if mutation == WireParityMutation::StringifyMultimodalFact {
        Err("mutated: stringified multimodal fact".to_owned())
    } else {
        claude_sim::check_multimodal_tool_output_for_sim()
    };
    multimodal_ok?;

    let mut single_img = nanocode::claude::Message::text(Role::User, "inspect");
    single_img.content.push(ContentBlock::Image {
        source: json!({"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}),
        extra: Default::default(),
    });
    let (_, total, evicted) = claude_sim::evict_images_counts_for_sim(vec![single_img]);
    let evicted = if mutation == WireParityMutation::DirtyWireOnEveryImage {
        total
    } else {
        evicted
    };
    if total != 1 || evicted != 0 {
        return Err(format!(
            "evict_images_cached expected total=1 evicted=0 for <=window images, got total={total} evicted={evicted}"
        ));
    }

    let rendered_exec = if mutation == WireParityMutation::StripHeadlessImagePathDoc {
        String::from("Run JS")
    } else {
        claude_sim::headless_exec_description_for_sim()
    };
    if rendered_exec.contains("missing from `ALL_TOOLS`")
        || rendered_exec.contains("`audio(")
        || rendered_exec.contains("`yield_control()")
        || !rendered_exec.contains("`image` takes an image file's path")
    {
        return Err(format!(
            "headless exec description failed to retain image(path) guidance: {rendered_exec}"
        ));
    }

    let bg_max = MAX_BACKGROUND_TIMEOUT_MS;
    if bg_max < 8 * 3_600_000 {
        return Err(format!(
            "MAX_BACKGROUND_TIMEOUT_MS must be >= 8h (28800000 ms), got {bg_max}"
        ));
    }

    let image_item = json!({
        "type": "input_image",
        "image_url": "data:image/png;base64,iVBORw0KGgo=",
        "detail": "auto"
    });
    let execution = json!({
        "cell": null,
        "output": [
            {"type": "input_text", "text": "x".repeat(8000)},
            image_item.clone()
        ],
        "success": true,
        "nested_calls": [],
        "notifications": []
    });
    let cut = if mutation == WireParityMutation::DropImagesOnFrameCut {
        Some(json!({"output": "cut string"}))
    } else {
        nanocode_code_mode::remote::cut_output_for_sim(execution, 2000)
    };
    let Some(cut_exec) = cut else {
        return Err("cut_output_for_sim failed to fit oversized text + small image".to_owned());
    };
    let preserved = cut_exec
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("input_image")
                    && item.get("image_url").and_then(Value::as_str)
                        == Some("data:image/png;base64,iVBORw0KGgo=")
            }) && items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("input_text")
                    && item
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains("were cut here"))
            })
        });
    if !preserved {
        return Err(format!(
            "remote/hand cut_output failed to preserve InputImage when trimming text: {cut_exec}"
        ));
    }
    Ok(())
}

async fn check_leading_sleep_gating(mutation: WireParityMutation) -> Result<(), String> {
    let idle_bash = ClaudeBash::new(MockSleepExecutor {
        busy: mutation == WireParityMutation::BlockSleepWithoutBgJobs,
    });
    let idle_res = idle_bash
        .execute_call(
            "Bash",
            json!({"command": "sleep 90 && echo ok"}),
            None,
            Some("call_1/code-1"),
        )
        .await;
    if idle_res.is_err() {
        return Err(format!(
            "leading_sleep must succeed when no background job is active, got {idle_res:?}"
        ));
    }
    let busy_bash = ClaudeBash::new(MockSleepExecutor { busy: true });
    let busy_res = busy_bash
        .execute_call(
            "Bash",
            json!({"command": "sleep 90 && echo ok"}),
            None,
            Some("call_2/code-2"),
        )
        .await;
    if !matches!(busy_res, Err(ref msg) if msg.starts_with("Blocked:")) {
        return Err(format!(
            "leading_sleep must remain blocked when a background job is active, got {busy_res:?}"
        ));
    }
    Ok(())
}

struct RecordingClaudeTransport {
    bodies: Arc<Atom<Vec<String>>>,
}

impl ClaudeHttpTransport for RecordingClaudeTransport {
    fn post(
        &self,
        request: ClaudeHttpRequest,
    ) -> ClaudeHttpFuture<'_, Result<ClaudeHttpResponse, ClaudeHttpError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(request.body.as_bytes()).into_owned();
            let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
            let model = parsed["model"]
                .as_str()
                .unwrap_or("claude-opus-5-5")
                .to_owned();
            let index = self.bodies.update(|bodies| {
                let index = bodies.len();
                bodies.push(text.clone());
                index
            });
            let sse = crate::server::events(
                &model,
                &format!("subagent_policy_{index}"),
                &json!({"type": "text", "text": ""}),
                Some(json!({"type": "text_delta", "text": "ok"})),
                "end_turn",
            );
            Ok(ClaudeHttpResponse::new(
                StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(async { Ok(sse.into_bytes()) })),
            ))
        })
    }
}

async fn check_claude_subagent_policy(mutation: WireParityMutation) -> Result<(), String> {
    let sim_mutation = match mutation {
        WireParityMutation::SubagentInheritsFastMode => {
            claude_sim::Mutation::SubagentInheritsFastMode
        }
        WireParityMutation::SubagentInheritsOneHourCache => {
            claude_sim::Mutation::SubagentInheritsOneHourCache
        }
        _ => claude_sim::Mutation::None,
    };
    claude_sim::mutate(sim_mutation);
    let result = check_claude_subagent_policy_inner().await;
    claude_sim::mutate(claude_sim::Mutation::None);
    result
}

async fn check_claude_subagent_policy_inner() -> Result<(), String> {
    let bodies = Arc::new(Atom::new(Vec::new()));
    let client = ClaudeClient::messages_api(
        "http://claude-subagent-policy.sim/v1",
        "sk-sim",
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(30),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(RecordingClaudeTransport {
        bodies: Arc::clone(&bodies),
    });
    let (parent, _events): (Agent, _) = Claude::builder(client, "claude-opus-5-5")
        .fast_mode(true)
        .cache_one_hour()
        .build()
        .map_err(|error| format!("parent build: {error}"))?;
    parent
        .prompt(PromptRequest::new("parent turn"))
        .await
        .map_err(|error| format!("parent prompt: {error}"))?
        .result()
        .await
        .map_err(|error| format!("parent result: {error}"))?;

    let (default_child, _default_events) = parent
        .spawn_with(SpawnOptions::new())
        .await
        .map_err(|error| format!("default subagent spawn: {error}"))?;
    default_child
        .prompt(PromptRequest::new("default child turn"))
        .await
        .map_err(|error| format!("default child prompt: {error}"))?
        .result()
        .await
        .map_err(|error| format!("default child result: {error}"))?;

    let (explicit_child, _explicit_events) = parent
        .spawn_with(SpawnOptions::new().harness_model(ModelSelection::Claude(ClaudeModel::Opus55)))
        .await
        .map_err(|error| format!("explicit subagent spawn: {error}"))?;
    explicit_child
        .prompt(PromptRequest::new("explicit child turn"))
        .await
        .map_err(|error| format!("explicit child prompt: {error}"))?
        .result()
        .await
        .map_err(|error| format!("explicit child result: {error}"))?;

    let (forked, _fork_events) = parent
        .fork(ForkRequest::latest())
        .await
        .map_err(|error| format!("fork: {error}"))?;
    forked
        .prompt(PromptRequest::new("fork turn"))
        .await
        .map_err(|error| format!("fork prompt: {error}"))?
        .result()
        .await
        .map_err(|error| format!("fork result: {error}"))?;

    let recorded = bodies.read(Clone::clone);
    if recorded.len() != 4 {
        return Err(format!(
            "expected 4 Claude requests, got {}",
            recorded.len()
        ));
    }
    let has_fast = |body: &str| {
        serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|v| v.get("speed").and_then(Value::as_str).map(str::to_owned))
            .as_deref()
            == Some("fast")
    };
    let has_1h_ttl = |body: &str| body.contains(r#""ttl":"1h""#);
    if !has_fast(&recorded[0]) || !has_1h_ttl(&recorded[0]) {
        return Err(format!(
            "parent request must send fast speed and 1h cache TTL: fast={} ttl1h={}",
            has_fast(&recorded[0]),
            has_1h_ttl(&recorded[0])
        ));
    }
    for (label, body) in [
        ("default subagent", &recorded[1]),
        ("explicit subagent", &recorded[2]),
    ] {
        if has_fast(body) {
            return Err(format!("{label} must not inherit parent fast_mode"));
        }
        if has_1h_ttl(body) {
            return Err(format!("{label} must not inherit parent 1h cache TTL"));
        }
    }
    if !has_fast(&recorded[3]) || !has_1h_ttl(&recorded[3]) {
        return Err(format!(
            "fork must preserve parent fast_mode and 1h cache TTL: fast={} ttl1h={}",
            has_fast(&recorded[3]),
            has_1h_ttl(&recorded[3])
        ));
    }
    Ok(())
}

pub fn verify(
    seed: u64,
    mutation: WireParityMutation,
    stats: &mut WireParityStats,
    digest: &mut u64,
) -> Result<(), String> {
    check_claude_truncated_thinking()?;
    check_codex_chat_multimodal()?;
    check_eval_drilldown_3_sync(mutation)?;
    run_async(seed, "silent_failures leading_sleep", |_| {
        check_leading_sleep_gating(mutation)
    })?;
    run_async(
        seed,
        "silent_failures resume",
        check_antigravity_resume_session_id,
    )?;
    run_async(
        seed,
        "silent_failures eof",
        check_antigravity_eof_and_blocks,
    )?;
    run_async(
        seed,
        "silent_failures finish",
        check_antigravity_finish_reasons,
    )?;
    run_async(
        seed,
        "silent_failures multimodal",
        check_antigravity_multimodal,
    )?;
    run_async(
        seed,
        "silent_failures antigravity_blobs",
        check_antigravity_blob_images,
    )?;
    run_async(
        seed,
        "silent_failures routed",
        check_antigravity_fast_mode_and_routed_spawn,
    )?;
    run_async(seed, "silent_failures blobs", |_| {
        check_missing_blob_for_sim()
    })?;
    run_async(seed, "silent_failures gates", |_| {
        check_corrupt_gate_records()
    })?;
    run_async(seed, "silent_failures claude_subagent_policy", |_| {
        check_claude_subagent_policy(mutation)
    })?;
    run_async(seed, "silent_failures code_mode_image_and_wait", |_| {
        check_code_mode_image_paths_and_wait_guidance()
    })?;
    stats.prefix_checks += 18;
    *digest = fnv(*digest, b"silent_failures_v3");
    Ok(())
}

struct MockViewImageToolset;

impl nanocode_code_mode::CodeModeToolset for MockViewImageToolset {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![json!({
            "kind": "function",
            "name": "view_image",
            "tool_name": "view_image",
            "image_reader": "path"
        })]
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        _context: ToolContext<'a>,
    ) -> nanocode_code_mode::embedded::HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            if name != "view_image" {
                return ToolOutput::error(format!("unexpected tool {name}"));
            }
            let path = input
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if path.is_empty() {
                return ToolOutput::error("missing path");
            }
            let image_url = "data:image/png;base64,iVBORw0KGgo=".to_owned();
            ToolOutput::content(vec![ToolOutputContent::InputImage {
                image_url: image_url.clone(),
                detail: ImageDetail::High,
            }])
            .with_structured_result(json!({
                "image_url": image_url,
                "detail": "high"
            }))
        })
    }
}

async fn check_code_mode_image_paths_and_wait_guidance() -> Result<(), String> {
    use nanocode_code_mode::code_mode::CodeModeRuntime;
    use nanocode_code_mode::embedded::OwnedToolContext;

    let tools = Arc::new(MockViewImageToolset);
    let runtime = CodeModeRuntime::new_with_turn(Arc::new(std::sync::atomic::AtomicU64::new(1)));
    let context = OwnedToolContext::new("sim", "sess", "img-call", Arc::default(), 1000)
        .with_turn_id(Some(Arc::from("turn-1")));
    let source = r#"
image(["/tmp/a.png", "/tmp/b.png"]);
image({ path: "/tmp/c.png", detail: "high" });
image({ image_url: "/tmp/d.png" });
"#;
    let exec_result = runtime.execute(source, tools, context).await;
    if !exec_result.success {
        return Err(format!(
            "image() failed on path array or path object inputs: {:?}",
            exec_result.output
        ));
    }
    let image_count = match &exec_result.output {
        ToolOutputBody::Content(items) => items
            .iter()
            .filter(|item| matches!(item, ToolOutputContent::InputImage { .. }))
            .count(),
        ToolOutputBody::Text(_) => 0,
    };
    if image_count != 4 {
        return Err(format!(
            "expected 4 InputImage items from image() path array + path objects, got {image_count}: {:?}",
            exec_result.output
        ));
    }

    let wait_context =
        ToolContext::new("sim", "sess", "wait-call", &[], 1000).with_turn_id(Some("turn-1"));
    let wait_result = runtime
        .wait(r#"{"cell_id":42,"yield_time_ms":50}"#, wait_context)
        .await;
    if wait_result.success {
        return Err("wait on nonexistent cell_id 42 unexpectedly succeeded".to_owned());
    }
    let wait_text = match &wait_result.output {
        ToolOutputBody::Text(text) => text.clone(),
        ToolOutputBody::Content(items) => items
            .iter()
            .filter_map(|item| match item {
                ToolOutputContent::InputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    if !wait_text.contains("exec cell 42 not found")
        || !wait_text.contains("tools.write_stdin")
        || !wait_text.contains("tools.job_wait")
    {
        return Err(format!(
            "wait missing cell error lacked actionable write_stdin/job_wait guidance: {wait_text}"
        ));
    }
    Ok(())
}
