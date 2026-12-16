use std::path::PathBuf;

use nanocode_http::layer::{self, Response};

use super::*;

const INSTRUCTIONS: &str = "SHARED_PREFIX_INSTRUCTIONS_MARKER";
const SESSION_A: &str = "0190f5a2-7c1e-7000-8000-00000000a101";
const SESSION_B: &str = "0190f5a2-7c1e-7000-8000-00000000b202";
const LOCAL_SESSION: &str = "0190f5a2-7c1e-7000-8000-00000000c303";

#[derive(Default)]
struct CaptureSender {
    systems: Atom<Vec<String>>,
}

impl layer::Sender for CaptureSender {
    fn send(
        &self,
        request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<Response, layer::Error>> {
        Box::pin(async move {
            let body: Value = serde_json::from_slice(&request.body.collect().await?)
                .map_err(|error| layer::Error::new(error.to_string()))?;
            let system = body["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .ok_or_else(|| layer::Error::new("missing systemInstruction text"))?
                .to_owned();
            self.systems.update(|seen| seen.push(system.clone()));
            Ok(model_response(vec![json!({"text": DONE})], true))
        })
    }
}

async fn prompt_once(
    sender: Arc<CaptureSender>,
    store: SessionStore,
    app_data: PathBuf,
    session: &str,
    custom_tools: bool,
) -> Result<String, String> {
    let mut builder = Nanocode::builder()
        .instructions(INSTRUCTIONS)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store);
    if custom_tools {
        let tools = Tools::builder()
            .without_defaults()
            .build()
            .map_err(|error| error.to_string())?;
        builder = builder.tools(tools);
    }
    let harness = AntigravityHarness::new()
        .endpoint(Endpoint {
            base_url: "http://model.sim".to_owned(),
            auth: Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route: Route::GeminiApi,
            notice: None,
        })
        .sender(Arc::clone(&sender) as Arc<dyn layer::Sender>)
        .app_data(app_data);
    let runtime = builder
        .google(harness)
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .session_id(session)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let done = agent
        .prompt(PromptRequest::new(PROMPT).request_id(format!("prefix-{session}")))
        .await
        .map_err(|error| format!("admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("result: {error}"))?;
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("expected {DONE:?}, got {:?}", done.final_message));
    }
    sender
        .systems
        .read(|seen| seen.last().cloned())
        .ok_or_else(|| "no model request recorded".to_owned())
}

async fn run(media: &Media) -> Result<u64, String> {
    let sender = Arc::new(CaptureSender::default());
    let (store_a, _) = media.open(Store::Kv).await?;
    let (store_b, _) = media.open(Store::Kv).await?;
    let (store_local, _) = media.open(Store::Kv).await?;
    let app_a = std::env::temp_dir().join("nanocode-sim-prefix-a");
    let app_b = std::env::temp_dir().join("nanocode-sim-prefix-b");
    let sys_a = prompt_once(Arc::clone(&sender), store_a, app_a.clone(), SESSION_A, true).await?;
    let sys_b = prompt_once(Arc::clone(&sender), store_b, app_b.clone(), SESSION_B, true).await?;
    if sys_a != sys_b {
        return Err(
            "antigravity_session_prefix_unique: durable custom-tool sessions produced different systemInstruction".to_owned(),
        );
    }
    for forbidden in [
        SESSION_A,
        SESSION_B,
        &app_a.display().to_string(),
        &app_b.display().to_string(),
    ] {
        if sys_a.contains(forbidden) {
            return Err(format!(
                "antigravity_session_prefix_unique: systemInstruction contains session-specific {forbidden}"
            ));
        }
    }
    if !sys_a.contains(INSTRUCTIONS) || !sys_a.contains("Command Working Directory: ") {
        return Err(
            "durable systemInstruction dropped instructions or working directory".to_owned(),
        );
    }
    let local_app = std::env::temp_dir().join("nanocode-sim-prefix-local");
    let local = prompt_once(
        Arc::clone(&sender),
        store_local,
        local_app.clone(),
        LOCAL_SESSION,
        false,
    )
    .await?;
    let inst_at = local
        .find(INSTRUCTIONS)
        .ok_or_else(|| "local systemInstruction dropped instructions".to_owned())?;
    let app_at = local
        .find(&format!("App Data Directory: {}", local_app.display()))
        .ok_or_else(|| "local systemInstruction dropped App Data Directory".to_owned())?;
    let conv_at = local
        .find(&format!("Conversation ID: {LOCAL_SESSION}"))
        .ok_or_else(|| "local systemInstruction dropped Conversation ID".to_owned())?;
    if app_at < inst_at || conv_at < inst_at {
        return Err(
            "antigravity_session_paths_before_instructions: local session paths appeared before shared instructions".to_owned(),
        );
    }
    Ok(u64::try_from(sender.systems.read(Vec::len)).unwrap_or(0))
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Arc::new(Clock::new());
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let mut wrong = Vec::new();
    let calls = match epoch(seed, &clock, "antigravity prefix", run(&media)) {
        (_, Some(Ok(calls))) => calls,
        (_, Some(Err(error))) => {
            wrong.push(error);
            0
        }
        (ended, None) => {
            wrong.push(format!(
                "antigravity prefix ended {ended:?} without a result"
            ));
            0
        }
    };
    (calls, wrong)
}
