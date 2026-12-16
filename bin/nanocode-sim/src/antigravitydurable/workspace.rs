use super::*;
use nanocode::{Agent, ModelSelection, agent::SpawnOptions};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, ProcessFuture, ShellExecutor, WriteStdin,
};
use std::path::{Path, PathBuf};

const RUNTIME: &str = "/";
const OVERRIDE: &str = "/nanocode-sim/antigravity-workspace";
const FIXTURE: &str = "workspace.txt";
const COMMAND: &str = "cat workspace.txt";
const FALLBACK_TEXT: &str = "runtime fixture contents";
const OVERRIDE_TEXT: &str = "antigravity fixture contents";
const READ: &str = "Read workspace.txt";
const ROUTED_ANTIGRAVITY_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d02";
const ROUTED_CODEX_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d03";
const ROUTED_CLAUDE_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d04";
const ROUTED_GATELOG_CODEX_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d05";
const ROUTED_GATELOG_CLAUDE_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d06";
const ROUTED_GATELOG_ANTIGRAVITY_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d07";
const ROUTED_EPHEMERAL_CODEX_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d08";
const ROUTED_EPHEMERAL_CLAUDE_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d09";
const ROUTED_EPHEMERAL_ANTIGRAVITY_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d0a";
const CONNECT_TIMEOUT_SECS: u64 = 10;
const IDLE_TIMEOUT_SECS: u64 = 600;

struct ProbeShell;

impl ShellExecutor for ProbeShell {
    fn execute<'a>(
        &'a self,
        command: ExecCommand,
        workspace: &'a Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async move {
            if command.script != COMMAND || command.workdir.as_deref() != workspace.to_str() {
                return refused();
            }
            let target = workspace.join(FIXTURE);
            let runtime = Path::new(RUNTIME).join(FIXTURE);
            let antigravity = Path::new(OVERRIDE).join(FIXTURE);
            let output = match target {
                path if path == runtime => FALLBACK_TEXT,
                path if path == antigravity => OVERRIDE_TEXT,
                _ => return refused(),
            };
            ExecCommandResult {
                error: None,
                exit_code: Some(0),
                output: output.to_owned(),
                chunk_id: None,
                wall_time_seconds: 0.0,
                session_id: None,
                original_token_count: None,
                time_left_seconds: None,
            }
        })
    }

    fn write_stdin(&self, request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        NoShell.write_stdin(request)
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        NoShell.terminate_all()
    }
}

#[derive(Default)]
struct ProbeModel(AtomicU64);

impl nanocode_http::layer::Sender for ProbeModel {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::AcqRel);
            let body: Value = serde_json::from_slice(&request.body.collect().await?)
                .map_err(|error| nanocode_http::layer::Error::new(error.to_string()))?;
            let last = body["contents"].as_array().and_then(|parts| parts.last());
            let last = last.ok_or_else(|| nanocode_http::layer::Error::new("no content"))?;
            let content = last.to_string();
            let advertised = body["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .and_then(|text| {
                    text.lines()
                        .find_map(|line| line.strip_prefix("Command Working Directory: "))
                });
            let parts = if content.contains(READ) {
                vec![json!({"functionCall": {"name": "run_command", "args": {
                    "CommandLine": COMMAND,
                    "toolSummary": "Read workspace fixture",
                    "WaitMsBeforeAsync": 500,
                }}})]
            } else {
                let text = [(RUNTIME, FALLBACK_TEXT), (OVERRIDE, OVERRIDE_TEXT)]
                    .into_iter()
                    .find(|(path, text)| advertised == Some(*path) && content.contains(text))
                    .map(|(_, text)| text)
                    .ok_or_else(|| {
                        nanocode_http::layer::Error::new(
                            "command fixture output does not match the advertised directory",
                        )
                    })?;
                vec![json!({"text": text})]
            };
            Ok(model_response(parts, true))
        })
    }
}

struct NoCodexInference;

impl nanocode::http::Layer for NoCodexInference {
    fn send<'a>(
        &'a self,
        _request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async { Err(nanocode::http::Error::new("unexpected Codex model request")) })
    }
}

struct Ephemeral<B>(B);

impl<B: nanocode::RuntimeBackend> nanocode::RuntimeBackend for Ephemeral<B> {
    fn is_harness(&self) -> bool {
        self.0.is_harness()
    }

    fn id(&self) -> nanocode::BackendId {
        self.0.id()
    }

    fn default_model(&self) -> ModelSelection {
        self.0.default_model()
    }

    fn validate_model(&self, model: &str) -> Result<(), nanocode::NanocodeError> {
        self.0.validate_model(model)
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn nanocode::durability::CheckpointFormat>> {
        None
    }

    fn build(
        &self,
        request: nanocode_agent::configuration::RuntimeRequest,
    ) -> nanocode::backend::BackendFuture<
        Result<(Agent, nanocode::AgentEvents), nanocode::NanocodeError>,
    > {
        self.0.build(request)
    }
}

fn runtime_for(
    model: Arc<ProbeModel>,
    store: SessionStore,
    override_path: bool,
    ephemeral: bool,
) -> Result<Nanocode, String> {
    let claude = nanocode::claude::ClaudeClient::messages_api(
        "http://model.sim",
        "sk-sim",
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        Duration::from_secs(IDLE_TIMEOUT_SECS),
    )
    .map_err(|error| error.to_string())?;
    let codex = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url("http://model.sim")
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(NoCodexInference)
        .build()
        .map_err(|error| error.to_string())?;
    let antigravity = harness(model, true);
    let (antigravity, workspace) = match override_path {
        true => (antigravity.workspace(OVERRIDE), OVERRIDE),
        false => (antigravity, RUNTIME),
    };
    let codex_harness = nanocode::CodexHarness::new(codex)
        .headless(true)
        .direct_tools_for(|_| true);
    let claude_harness = nanocode::ClaudeHarness::new(claude)
        .headless(true)
        .direct_tools_for(|_| true);
    let builder = Nanocode::builder()
        .tools(
            nanocode::antigravity::host_tools(
                PathBuf::from(workspace),
                std::env::temp_dir().join("nanocode-sim-antigravity"),
                Arc::new(NoFiles),
                Arc::new(ProbeShell),
            )
            .map_err(|error| error.to_string())?,
        )
        .runner_management(false)
        .workspace(RUNTIME)
        .durability(store);
    let builder = match ephemeral {
        true => builder
            .harness(Ephemeral(codex_harness))
            .harness(Ephemeral(claude_harness))
            .harness(Ephemeral(antigravity)),
        false => builder
            .openai(codex_harness)
            .claude(claude_harness)
            .google(antigravity),
    };
    builder
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| error.to_string())
}

fn check_session_id(agent: &Agent, path: &str, expected: &str) -> Result<(), String> {
    if agent.session_id() != expected {
        return Err(format!(
            "{path} opened session {:?}, expected {expected:?}",
            agent.session_id()
        ));
    }
    Ok(())
}

async fn check_routed_sessions(
    runtime: &Nanocode,
    label: &str,
    codex_id: &str,
    claude_id: &str,
    antigravity_id: &str,
) -> Result<Agent, String> {
    let (antigravity, _) = runtime
        .spawn()
        .build()
        .await
        .map_err(|error| format!("{label} antigravity root: {error}"))?;
    let (codex_child, _) = antigravity
        .spawn_with(
            SpawnOptions::new()
                .harness_model(ModelSelection::Codex(nanocode::codex::Model::Luna))
                .session_id(codex_id),
        )
        .await
        .map_err(|error| format!("{label} routed codex child: {error}"))?;
    check_session_id(
        &codex_child,
        &format!("{label} routed codex child"),
        codex_id,
    )?;

    let (claude_child, _) = antigravity
        .spawn_with(
            SpawnOptions::new()
                .harness_model(ModelSelection::Claude(nanocode::ClaudeModel::Haiku55))
                .session_id(claude_id),
        )
        .await
        .map_err(|error| format!("{label} routed claude child: {error}"))?;
    check_session_id(
        &claude_child,
        &format!("{label} routed claude child"),
        claude_id,
    )?;

    let (codex, _) = runtime
        .spawn()
        .harness_model(ModelSelection::Codex(nanocode::codex::Model::Luna))
        .build()
        .await
        .map_err(|error| format!("{label} codex root: {error}"))?;
    let (antigravity_child, _) = codex
        .spawn_with(
            SpawnOptions::new()
                .harness_model(AntigravityHarness::selection(MODEL))
                .session_id(antigravity_id),
        )
        .await
        .map_err(|error| format!("{label} routed antigravity child: {error}"))?;
    check_session_id(
        &antigravity_child,
        &format!("{label} routed antigravity child"),
        antigravity_id,
    )?;
    Ok(antigravity_child)
}

async fn check(agent: &Agent, path: &str, expected: &str) -> Result<(), String> {
    let result = agent
        .prompt(PromptRequest::new(READ))
        .await
        .map_err(|error| format!("{path} admission: {error}"))?
        .result()
        .await
        .map_err(|error| format!("{path} turn: {error}"))?;
    if result.final_message != expected {
        return Err(format!(
            "{path} read {:?}, expected {expected:?}",
            result.final_message
        ));
    }
    Ok(())
}

async fn run(model: Arc<ProbeModel>, media: &Media) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let original = runtime_for(Arc::clone(&model), store.clone(), false, false)?;
    let (original, _) = original
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| error.to_string())?;
    check(&original, "runtime fallback", FALLBACK_TEXT).await?;
    original
        .disconnect()
        .await
        .map_err(|error| error.to_string())?;

    let runtime = runtime_for(Arc::clone(&model), store, true, false)?;
    let (restored, _) = runtime
        .open_session(SESSION)
        .await
        .map_err(|error| error.to_string())?;
    check(&restored, "restored", OVERRIDE_TEXT).await?;
    let (fresh, _) = runtime
        .spawn()
        .build()
        .await
        .map_err(|error| error.to_string())?;
    check(&fresh, "fresh", OVERRIDE_TEXT).await?;
    let (native_child, _) = fresh.spawn().await.map_err(|error| error.to_string())?;
    check(&native_child, "same-harness child", OVERRIDE_TEXT).await?;

    let routed_child = check_routed_sessions(
        &runtime,
        "kv",
        ROUTED_CODEX_SESSION,
        ROUTED_CLAUDE_SESSION,
        ROUTED_ANTIGRAVITY_SESSION,
    )
    .await?;
    check(&routed_child, "cross-harness child", OVERRIDE_TEXT).await
}

async fn run_gatelog(model: Arc<ProbeModel>, media: &Media) -> Result<(), String> {
    let (gatelog_store, _facts) = media.open(Store::GateLog).await?;
    let gatelog = runtime_for(model, gatelog_store, true, false)?;
    let _ = check_routed_sessions(
        &gatelog,
        "gatelog",
        ROUTED_GATELOG_CODEX_SESSION,
        ROUTED_GATELOG_CLAUDE_SESSION,
        ROUTED_GATELOG_ANTIGRAVITY_SESSION,
    )
    .await?;
    Ok(())
}

async fn run_ephemeral(model: Arc<ProbeModel>, media: &Media) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let ephemeral = runtime_for(model, store, true, true)?;
    let _ = check_routed_sessions(
        &ephemeral,
        "ephemeral",
        ROUTED_EPHEMERAL_CODEX_SESSION,
        ROUTED_EPHEMERAL_CLAUDE_SESSION,
        ROUTED_EPHEMERAL_ANTIGRAVITY_SESSION,
    )
    .await?;
    let (antigravity, _) = ephemeral
        .spawn()
        .build()
        .await
        .map_err(|error| format!("ephemeral antigravity root for invalid id: {error}"))?;
    let invalid = antigravity
        .spawn_with(
            SpawnOptions::new()
                .harness_model(ModelSelection::Codex(nanocode::codex::Model::Luna))
                .session_id("not-a-uuid"),
        )
        .await;
    if !matches!(invalid, Err(nanocode::NanocodeError::InvalidRequest(_))) {
        return Err("ephemeral routed codex child accepted invalid non-UUID session id".to_owned());
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = Media {
        kv: SimSql::open(seed, &clock),
        gates: Arc::new(nanocode_gatelog::MemoryGates::new()),
    };
    let model = Arc::new(ProbeModel::default());
    let mut wrong = Vec::new();
    for (label, (ended, result)) in [
        (
            "workspace",
            epoch(
                seed,
                &clock,
                "antigravity workspace",
                run(Arc::clone(&model), &media),
            ),
        ),
        (
            "workspace gatelog",
            epoch(
                seed,
                &clock,
                "antigravity workspace gatelog",
                run_gatelog(Arc::clone(&model), &media),
            ),
        ),
        (
            "workspace ephemeral",
            epoch(
                seed,
                &clock,
                "antigravity workspace ephemeral",
                run_ephemeral(Arc::clone(&model), &media),
            ),
        ),
    ] {
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => wrong.push(error),
            (ended, _) => wrong.push(format!("{label} ended {ended:?} without a result")),
        }
    }
    (model.0.load(Ordering::Acquire), wrong)
}
