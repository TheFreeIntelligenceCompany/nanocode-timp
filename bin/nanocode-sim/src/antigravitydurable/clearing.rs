use super::*;

const TOOL: &str = "blob";
const KEEP: u32 = 2;
const BATCH_TOKENS: u64 = 400;
const ROUNDS: usize = 7;
const CLEARED: &str = "[Old tool result content cleared]";
const CLAUDE_MODEL: &str = "claude-opus-5-5";

#[derive(Default)]
struct ClearingWire {
    calls: AtomicU64,
    bodies: Atom<Vec<String>>,
}

struct ClearingSender(Arc<ClearingWire>);

impl nanocode_http::layer::Sender for ClearingSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let index = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            self.0.bodies.update(|bodies| bodies.push(body.clone()));
            let parts = match usize::try_from(index).ok().filter(|&n| n < ROUNDS) {
                Some(n) => vec![json!({"functionCall": {"name": TOOL, "args": {"n": n}}})],
                None => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

struct BlobTool;

impl nanocode::FunctionHandler for BlobTool {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let n = input["n"].as_u64().unwrap_or(0);
            let pad = "x".repeat(400);
            Ok(Value::String(format!("BLOB_MARKER_{n:03}_{pad}")))
        })
    }
}

fn marker(n: usize) -> String {
    format!("BLOB_MARKER_{n:03}_")
}

fn clearing_runtime(
    sender: Arc<dyn nanocode_http::layer::Sender>,
    store: SessionStore,
    model: &'static str,
    route: Route,
) -> Result<Nanocode, String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Return a sized blob",
            json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            Arc::new(BlobTool),
        ))
        .build()
        .map_err(|error| error.to_string())?;
    let harness = AntigravityHarness::new()
        .direct_tools_for(|_| true)
        .tool_result_clearing(KEEP, BATCH_TOKENS)
        .endpoint(Endpoint {
            base_url: "http://model.sim".to_owned(),
            auth: Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route,
            notice: None,
        })
        .sender(sender)
        .app_data(std::env::temp_dir().join("nanocode-sim-antigravity"));
    Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store)
        .google(harness)
        .for_backend::<Gemini>()
        .model(model)
        .build()
        .map_err(|error| format!("clearing runtime build: {error}"))
}

async fn run_model(
    wire: Arc<ClearingWire>,
    media: &Media,
    model: &'static str,
    route: Route,
    session: &str,
) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let runtime = clearing_runtime(Arc::new(ClearingSender(wire)), store, model, route)?;
    let (agent, _events) = runtime
        .spawn()
        .session_id(session)
        .build()
        .await
        .map_err(|error| error.to_string())?;
    let result = agent
        .prompt(PromptRequest::new("Run blob rounds").request_id("antigravity-clearing"))
        .await
        .map_err(|error| error.to_string())?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    if result.final_message != DONE {
        return Err(format!("clearing ended with {:?}", result.final_message));
    }
    Ok(())
}

fn check_gemini_bodies(bodies: &[String]) -> Vec<String> {
    let mut errors = Vec::new();
    if bodies.len() != ROUNDS + 1 {
        errors.push(format!(
            "expected {} calls, got {}",
            ROUNDS + 1,
            bodies.len()
        ));
        return errors;
    }
    if let Some(before) = bodies.get(4)
        && before.contains(CLEARED)
    {
        errors.push("cleared tool results before the batch threshold".to_owned());
    }
    if let Some(at_threshold) = bodies.get(5) {
        if at_threshold.matches(CLEARED).count() != 3 {
            errors.push(format!(
                "antigravity_clearing_skipped: expected 3 cleared results at round 5, got {}",
                at_threshold.matches(CLEARED).count()
            ));
        }
        for kept in [3, 4] {
            if !at_threshold.contains(&marker(kept)) {
                errors.push(format!("round 5 dropped recent tool result {kept}"));
            }
        }
    }
    if let Some(after) = bodies.get(6) {
        if after.matches(CLEARED).count() != 3 {
            errors.push(format!(
                "round 6 shifted clearing boundary early: {} cleared",
                after.matches(CLEARED).count()
            ));
        }
        if !after.contains(&marker(3)) {
            errors.push("round 6 cleared result 3 before the next batch threshold".to_owned());
        }
    }
    errors
}

fn check_non_gemini_bodies(bodies: &[String]) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(last) = bodies.last() {
        if last.contains(CLEARED) {
            errors.push("cleared tool results for a non-Gemini model".to_owned());
        }
        if !last.contains(&marker(0)) {
            errors.push("non-Gemini model lost its first tool result".to_owned());
        }
    } else {
        errors.push("non-Gemini model made no calls".to_owned());
    }
    errors
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let mut errors = Vec::new();
    let mut calls = 0;
    let gemini_wire = Arc::new(ClearingWire::default());
    let gemini_media = media(seed, &clock);
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity clearing gemini",
        run_model(
            Arc::clone(&gemini_wire),
            &gemini_media,
            MODEL,
            Route::GeminiApi,
            "0190f5a2-7c1e-7000-8000-0000000a6d20",
        ),
    );
    calls += gemini_wire.calls.load(Ordering::Acquire);
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {
            errors.extend(check_gemini_bodies(&gemini_wire.bodies.get()));
        }
        (Ended::Finished, Some(Err(error))) => errors.push(error),
        (ended, _) => errors.push(format!("gemini clearing ended {ended:?}")),
    }
    let claude_wire = Arc::new(ClearingWire::default());
    let claude_media = media(seed, &clock);
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity clearing non-gemini",
        run_model(
            Arc::clone(&claude_wire),
            &claude_media,
            CLAUDE_MODEL,
            Route::Gateway,
            "0190f5a2-7c1e-7000-8000-0000000a6d21",
        ),
    );
    calls += claude_wire.calls.load(Ordering::Acquire);
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {
            errors.extend(check_non_gemini_bodies(&claude_wire.bodies.get()));
        }
        (Ended::Finished, Some(Err(error))) => errors.push(error),
        (ended, _) => errors.push(format!("non-gemini clearing ended {ended:?}")),
    }
    (calls, errors)
}
