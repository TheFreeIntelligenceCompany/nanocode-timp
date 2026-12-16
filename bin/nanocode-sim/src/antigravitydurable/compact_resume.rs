use super::*;
use nanocode_agent_core::events::AgentEventKind;
use nanocode_http::layer::{self, Response};
use nanocode_http::types::StatusCode;

const COMPACT_TURN: &str = "antigravity-compact-resume";
const STEP_TOOL: &str = "compact_resume_step";
const SUMMARY: &str = "Compacted summary before resuming";
const HIGH_TOKENS: u64 = 200;
const LOW_LIMIT: u64 = 100;

#[derive(Default)]
struct CompactWire {
    calls: AtomicU64,
    fail_model: AtomicBool,
    compacted: AtomicBool,
    saw_summary: AtomicBool,
}

struct CompactSender(Arc<CompactWire>);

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

impl layer::Sender for CompactSender {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<Response, layer::Error>> {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            if call == 0 {
                let parts = vec![json!({"functionCall": {"name": STEP_TOOL, "args": {}}})];
                return Ok(response_with_tokens(parts, HIGH_TOKENS));
            }
            if self.0.fail_model.load(Ordering::Acquire) {
                return Err(layer::Error::new("connection reset"));
            }
            let body = request
                .body
                .as_bytes()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default();
            if !self.0.compacted.swap(true, Ordering::AcqRel) {
                return Ok(model_response(vec![json!({"text": SUMMARY})], true));
            }
            if body.contains(SUMMARY) {
                self.0.saw_summary.store(true, Ordering::Release);
            }
            Ok(model_response(vec![json!({"text": DONE})], true))
        })
    }
}

struct StepHandler;

impl nanocode::FunctionHandler for StepHandler {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async { Ok(json!({"ok": true})) })
    }
}

fn step_tools() -> Result<Tools, String> {
    Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            STEP_TOOL,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(StepHandler),
        ))
        .build()
        .map_err(|error| error.to_string())
}

async fn run_first(wire: Arc<CompactWire>, media: &Media, store: Store) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let rt = runtime(
        Arc::new(CompactSender(Arc::clone(&wire))),
        session,
        facts,
        step_tools()?,
        true,
    )?;
    let (agent, events) = rt
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open first: {error}"))?;
    drop(events);
    let ended = agent
        .prompt(PromptRequest::new(PROMPT).request_id(COMPACT_TURN))
        .await
        .map_err(|error| format!("admit first: {error}"))?
        .result()
        .await;
    if ended.is_ok() {
        return Err("first epoch unexpectedly succeeded instead of failing on model-2".to_owned());
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown first: {error}"))
}

async fn run_second(wire: Arc<CompactWire>, media: &Media, store: Store) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let rt = runtime(
        Arc::new(CompactSender(Arc::clone(&wire))),
        session,
        facts,
        step_tools()?,
        true,
    )?;
    let (agent, mut events) = rt
        .open_session(SESSION)
        .await
        .map_err(|error| format!("open second: {error}"))?;
    agent
        .set_auto_compact_token_limit(Some(LOW_LIMIT))
        .await
        .map_err(|error| format!("set compact limit: {error}"))?;
    let prompt = rt
        .durable_prompt(&agent, COMPACT_TURN)
        .await
        .map_err(|error| format!("durable prompt: {error}"))?
        .ok_or("resumed turn prompt missing")?;
    let done = agent
        .prompt(PromptRequest::new(prompt).request_id(COMPACT_TURN))
        .await
        .map_err(|error| format!("admit second: {error}"))?
        .result()
        .await
        .map_err(|error| format!("antigravity_compaction_advances_on_resume: {error}"))?;
    let mut saw_completed = false;
    while let Some(event) = events.try_recv() {
        if event.kind == AgentEventKind::ModelCompactionCompleted {
            saw_completed = true;
        }
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown second: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("expected {DONE:?}, got {:?}", done.final_message));
    }
    if !saw_completed || !wire.compacted.load(Ordering::Acquire) {
        return Err("expected compaction to run during recovery".to_owned());
    }
    if !wire.saw_summary.load(Ordering::Acquire) {
        return Err("rerun model call did not receive compacted summary".to_owned());
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let store = Store::Kv;
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let wire = Arc::new(CompactWire::default());
    let mut wrong = Vec::new();
    wire.fail_model.store(true, Ordering::Release);
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity compact resume first",
        run_first(Arc::clone(&wire), &media, store),
    );
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(error);
            return (wire.calls.load(Ordering::Acquire), wrong);
        }
        (ended, _) => {
            wrong.push(format!("first epoch ended {ended:?}"));
            return (wire.calls.load(Ordering::Acquire), wrong);
        }
    }
    wire.fail_model.store(false, Ordering::Release);
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity compact resume second",
        run_second(Arc::clone(&wire), &media, store),
    );
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => wrong.push(error),
        (ended, _) => wrong.push(format!("second epoch ended {ended:?}")),
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}
