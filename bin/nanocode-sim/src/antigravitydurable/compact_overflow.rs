use super::*;
use nanocode_agent_core::events::AgentEventKind;
use nanocode_http::layer::{self, Response};
use nanocode_http::types::StatusCode;

const OVERFLOW_TURN: &str = "antigravity-compact-overflow";
const DIRECT_COMPACT_TURN: &str = "antigravity-direct-compact-overflow";
const TOOL: &str = "big_step";
const SUMMARY: &str = "Compacted summary after overflow recovery";
const CLEARED: &str = "[Old tool result content cleared]";
const ROUNDS: u64 = 5;
const LOW_LIMIT: u64 = 100;
const HIGH_TOKENS: u64 = 200;

fn overflow_response() -> Response {
    let body = json!({
        "error": {
            "code": 400,
            "message": "The input token count exceeds the maximum number of tokens allowed (1048576); input token count: 1148539."
        }
    })
    .to_string();
    Response::new(
        StatusCode::BAD_REQUEST,
        nanocode_http::types::HeaderMap::new(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(body.into_bytes()) },
        )),
    )
}

fn response_with_tokens(parts: Vec<Value>, prompt_tokens: u64) -> Response {
    let chunk = json!({
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        "usageMetadata": {
            "promptTokenCount": prompt_tokens,
            "candidatesTokenCount": 10,
            "totalTokenCount": prompt_tokens + 10
        },
        "modelVersion": MODEL,
    });
    let body = format!("data: {chunk}\n\n");
    Response::new(
        StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(body.into_bytes()) },
        )),
    )
}

struct BigTool;

impl nanocode::FunctionHandler for BigTool {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let n = input["n"].as_u64().unwrap_or(0);
            let pad = "x".repeat(600);
            Ok(Value::String(format!("OVERFLOW_BLOB_{n:02}_{pad}")))
        })
    }
}

fn big_tools() -> Result<Tools, String> {
    Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Return a large simulated tool output",
            json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            Arc::new(BigTool),
        ))
        .build()
        .map_err(|error| error.to_string())
}

#[derive(Default)]
struct OverflowWire {
    calls: AtomicU64,
    tool_calls: AtomicU64,
    rejected_overflow: AtomicU64,
    saw_cleared_compact: AtomicBool,
    saw_dropped_compact: AtomicBool,
    saw_summary: AtomicBool,
    require_drop: AtomicBool,
    report_tokens: AtomicU64,
}

struct OverflowSender(Arc<OverflowWire>);

impl layer::Sender for OverflowSender {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<Response, layer::Error>> {
        Box::pin(async move {
            let wire = &self.0;
            wire.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            if body.contains(SUMMARY) {
                wire.saw_summary.store(true, Ordering::Release);
                return Ok(model_response(vec![json!({"text": DONE})], true));
            }
            let is_compaction = body.contains("Write a continuation summary");
            if is_compaction {
                let has_raw_blob = body.contains("OVERFLOW_BLOB_");
                let has_early_arg = body.contains("LONG_CALL_MARKER_00_");
                if has_raw_blob {
                    wire.rejected_overflow.fetch_add(1, Ordering::AcqRel);
                    return Ok(overflow_response());
                }
                if body.contains(CLEARED) {
                    wire.saw_cleared_compact.store(true, Ordering::Release);
                }
                if wire.require_drop.load(Ordering::Acquire) && has_early_arg {
                    wire.rejected_overflow.fetch_add(1, Ordering::AcqRel);
                    return Ok(overflow_response());
                }
                if !has_early_arg {
                    wire.saw_dropped_compact.store(true, Ordering::Release);
                }
                return Ok(model_response(vec![json!({"text": SUMMARY})], true));
            }
            let step = wire.tool_calls.fetch_add(1, Ordering::AcqRel);
            if step < ROUNDS {
                let note = format!("LONG_CALL_MARKER_{step:02}_{}", "a".repeat(200));
                let parts = vec![
                    json!({"text": note}),
                    json!({"functionCall": {"name": TOOL, "args": {"n": step}}}),
                ];
                let tokens = match step + 1 == ROUNDS {
                    true => wire.report_tokens.load(Ordering::Acquire),
                    false => 50,
                };
                return Ok(response_with_tokens(parts, tokens));
            }
            wire.rejected_overflow.fetch_add(1, Ordering::AcqRel);
            Ok(overflow_response())
        })
    }
}

async fn run_reply_overflow(
    wire: Arc<OverflowWire>,
    media: &Media,
    store: Store,
    session: &str,
) -> Result<(), String> {
    let (session_store, facts) = media.open(store).await?;
    let rt = runtime(
        Arc::new(OverflowSender(Arc::clone(&wire))),
        session_store,
        facts,
        big_tools()?,
        true,
    )?;
    let (agent, mut events) = rt
        .spawn()
        .session_id(session)
        .build()
        .await
        .map_err(|error| format!("spawn overflow: {error}"))?;
    let done = agent
        .prompt(PromptRequest::new("Run overflow recovery").request_id(OVERFLOW_TURN))
        .await
        .map_err(|error| format!("admit overflow: {error}"))?
        .result()
        .await
        .map_err(|error| format!("antigravity_overflow_compaction_skipped: {error}"))?;
    let mut compacted = false;
    while let Some(event) = events.try_recv() {
        if event.kind == AgentEventKind::ModelCompactionCompleted {
            compacted = true;
        }
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown overflow: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("expected {DONE:?}, got {:?}", done.final_message));
    }
    if !compacted || !wire.saw_summary.load(Ordering::Acquire) {
        return Err("reply overflow did not compact and retry with summary".to_owned());
    }
    if !wire.saw_cleared_compact.load(Ordering::Acquire) {
        return Err("compaction overflow did not clear tool results before retrying".to_owned());
    }
    Ok(())
}

async fn run_direct_compact_overflow(
    wire: Arc<OverflowWire>,
    media: &Media,
    store: Store,
    session: &str,
) -> Result<(), String> {
    let (session_store, facts) = media.open(store).await?;
    let rt = runtime(
        Arc::new(OverflowSender(Arc::clone(&wire))),
        session_store,
        facts,
        big_tools()?,
        true,
    )?;
    let (agent, mut events) = rt
        .spawn()
        .session_id(session)
        .build()
        .await
        .map_err(|error| format!("spawn direct compact: {error}"))?;
    agent
        .set_auto_compact_token_limit(Some(LOW_LIMIT))
        .await
        .map_err(|error| format!("set compact limit: {error}"))?;
    let done = agent
        .prompt(PromptRequest::new("Run direct compact overflow").request_id(DIRECT_COMPACT_TURN))
        .await
        .map_err(|error| format!("admit direct compact: {error}"))?
        .result()
        .await
        .map_err(|error| format!("antigravity_compaction_overflow_not_recovered: {error}"))?;
    let mut compacted = false;
    while let Some(event) = events.try_recv() {
        if event.kind == AgentEventKind::ModelCompactionCompleted {
            compacted = true;
        }
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown direct compact: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("expected {DONE:?}, got {:?}", done.final_message));
    }
    if !compacted || !wire.saw_summary.load(Ordering::Acquire) {
        return Err("direct compaction overflow did not complete with summary".to_owned());
    }
    if !wire.saw_dropped_compact.load(Ordering::Acquire) {
        return Err(
            "direct compaction overflow did not drop older rounds after clearing".to_owned(),
        );
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let mut wrong = Vec::new();
    let mut calls = 0;

    for (store, session) in [
        (Store::Kv, "0190f5a2-7c1e-7000-8000-0000000a6d40"),
        (Store::GateLog, "0190f5a2-7c1e-7000-8000-0000000a6d41"),
    ] {
        let wire = Arc::new(OverflowWire::default());
        wire.report_tokens.store(50, Ordering::Release);
        wire.require_drop.store(true, Ordering::Release);
        let media = media(seed, &clock);
        let (ended, result) = epoch(
            seed,
            &clock,
            "antigravity reply overflow recovery",
            run_reply_overflow(Arc::clone(&wire), &media, store, session),
        );
        calls += wire.calls.load(Ordering::Acquire);
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => wrong.push(error),
            (ended, _) => wrong.push(format!("reply overflow ({store:?}) ended {ended:?}")),
        }
    }

    let wire = Arc::new(OverflowWire::default());
    wire.report_tokens.store(HIGH_TOKENS, Ordering::Release);
    wire.require_drop.store(true, Ordering::Release);
    let media = media(seed, &clock);
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity direct compaction overflow recovery",
        run_direct_compact_overflow(
            Arc::clone(&wire),
            &media,
            Store::GateLog,
            "0190f5a2-7c1e-7000-8000-0000000a6d42",
        ),
    );
    calls += wire.calls.load(Ordering::Acquire);
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => wrong.push(error),
        (ended, _) => wrong.push(format!("direct compaction overflow ended {ended:?}")),
    }

    (calls, wrong)
}
