use super::*;
use nanocode::claude::transport::{
    HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport,
};
use nanocode::{Agent, ModelSelection, agent::SpawnOptions};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, ProcessFuture, ShellExecutor, WriteStdin,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const RUNTIME: &str = "/";
const OVERRIDE: &str = "/nanocode-sim/placement/destination";
const CHILD: &str = "/nanocode-sim/placement/child";
const CHILD_TEXT: &str = "child fixture contents";
const FIXTURE: &str = "workspace.txt";
const COMMAND: &str = "printf placed > placement.txt; cat workspace.txt";
const FALLBACK_TEXT: &str = "runtime fixture contents";
const OVERRIDE_TEXT: &str = "antigravity fixture contents";
const READ: &str = "Read workspace.txt";

struct Placement {
    next: Atom<PathBuf>,
    sessions: Atom<BTreeMap<String, PathBuf>>,
}

impl Placement {
    fn new(path: &str) -> Self {
        Self {
            next: Atom::new(PathBuf::from(path)),
            sessions: Atom::new(BTreeMap::new()),
        }
    }

    fn directory(&self, session: &str) -> PathBuf {
        self.sessions.update(|sessions| {
            sessions
                .entry(session.to_owned())
                .or_insert_with(|| self.next.get().as_ref().clone())
                .clone()
        })
    }
}

struct ProbeShell(Arc<Atom<Vec<PathBuf>>>);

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
            let child = Path::new(CHILD).join(FIXTURE);
            let output = match target {
                path if path == runtime => FALLBACK_TEXT,
                path if path == antigravity => OVERRIDE_TEXT,
                path if path == child => CHILD_TEXT,
                _ => return refused(),
            };
            self.0
                .update(|writes| writes.push(workspace.join("placement.txt")));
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
struct ProbeModel {
    calls: AtomicU64,
    writes: Arc<Atom<Vec<PathBuf>>>,
}

impl nanocode_http::layer::Sender for ProbeModel {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::AcqRel);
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
                let text = [
                    (RUNTIME, FALLBACK_TEXT),
                    (OVERRIDE, OVERRIDE_TEXT),
                    (CHILD, CHILD_TEXT),
                ]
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

struct CodexModel(Arc<ProbeModel>);
struct ClaudeModel(Arc<ProbeModel>);

fn answer(body: &Value, key: &str) -> Result<Option<&'static str>, String> {
    let last = body[key]
        .as_array()
        .and_then(|items| items.iter().rev().find(|item| item["role"] != "system"))
        .ok_or("placement: no provider content")?
        .to_string();
    if last.contains("Prepare placement checkpoint") {
        return Ok(Some(DONE));
    }
    let encoded = body.to_string();
    let expected = [CHILD, OVERRIDE]
        .into_iter()
        .find(|path| {
            if key == "messages" {
                encoded.contains(&format!(" - Primary working directory: {path}"))
            } else {
                encoded.contains(path)
            }
        })
        .ok_or_else(|| format!("placement: provider {key} did not advertise a placed cwd"))?;
    if last.contains(READ) {
        return Ok(None);
    }
    let text = if expected == CHILD {
        CHILD_TEXT
    } else {
        OVERRIDE_TEXT
    };
    if !last.contains(text) {
        return Err(format!(
            "placement: provider {key} did not receive {text:?}: {last}"
        ));
    }
    Ok(Some(text))
}

impl HttpTransport for ClaudeModel {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body: Value = serde_json::from_slice(request.body.as_bytes()).map_err(|error| {
                HttpError::Transport {
                    detail: error.to_string(),
                    unsent: true,
                    retryable: false,
                    timeout: false,
                }
            })?;
            let reply = answer(&body, "messages").map_err(|message| HttpError::Transport {
                detail: message,
                unsent: true,
                retryable: false,
                timeout: false,
            })?;
            let (block, delta, stop) = match reply {
                Some(text) => (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": text}),
                    "end_turn",
                ),
                None => (
                    json!({"type": "tool_use", "id": format!("toolu_placement_{call}"),
                    "name": "run_command", "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": json!({
                        "CommandLine": COMMAND, "toolSummary": "Placement probe",
                        "WaitMsBeforeAsync": 500}).to_string()}),
                    "tool_use",
                ),
            };
            let body = crate::server::events(
                "claude-haiku-5-5",
                &format!("placement_{call}"),
                &block,
                Some(delta),
                stop,
            );
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(body.into_bytes()) },
                )),
            ))
        })
    }
}

impl nanocode::http::Layer for CodexModel {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body: Value = serde_json::from_slice(&request.body.collect().await?)
                .map_err(|error| nanocode::http::Error::new(error.to_string()))?;
            let reply = answer(&body, "input").map_err(nanocode::http::Error::new)?;
            let item = match reply {
                Some(text) => {
                    json!({"type": "message", "id": format!("msg_placement_{call}"), "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]})
                }
                None => {
                    json!({"type": "function_call", "id": format!("fc_placement_{call}"), "call_id": format!("call_placement_{call}"),
                    "name": "run_command", "arguments": json!({"CommandLine": COMMAND,
                    "toolSummary": "Placement probe", "WaitMsBeforeAsync": 500}).to_string()})
                }
            };
            let events = [
                json!({"type": "response.created", "response": {"id": format!("resp_placement_{call}")}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": format!("resp_placement_{call}"),
                    "status": "completed", "output": [], "usage": {"input_tokens": 1,
                    "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let body = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap_or_default()
                    )
                })
                .collect::<String>();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(body.into_bytes()) },
                )),
            ))
        })
    }
}

fn runtime_for(
    model: Arc<ProbeModel>,
    store: SessionStore,
    placement: Option<Arc<Placement>>,
    mutation: AntigravityMutation,
) -> Result<Nanocode, String> {
    let placed = placement.is_some();
    let placement = placement.unwrap_or_else(|| Arc::new(Placement::new(RUNTIME)));
    let tools_placement = Arc::clone(&placement);
    let writes = Arc::clone(&model.writes);
    let claude = nanocode::ClaudeClient::messages_api(
        "http://model.sim/v1",
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| error.to_string())?
    .with_transport(ClaudeModel(Arc::clone(&model)));
    let codex = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url("http://model.sim")
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexModel(Arc::clone(&model)))
        .build()
        .map_err(|error| error.to_string())?;
    let builder = Nanocode::builder()
        .tools_factory(move |handle| {
            nanocode::antigravity::host_tools(
                tools_placement.directory(handle.session_id()),
                PathBuf::from("/nanocode-sim/placement/log"),
                Arc::new(NoFiles),
                Arc::new(ProbeShell(Arc::clone(&writes))),
            )
        })
        .runner_management(false)
        .workspace(RUNTIME)
        .durability(store)
        .openai(
            nanocode::CodexHarness::new(codex)
                .headless(true)
                .direct_tools_for(|_| true),
        )
        .claude(nanocode::ClaudeHarness::new(claude).direct_tools_for(|_| true))
        .google(harness(model, true))
        .for_backend::<Gemini>()
        .model(MODEL);
    let builder = if placed && mutation != AntigravityMutation::IgnorePlacementResolver {
        builder.working_directory_resolver(move |session_id: &str| {
            Ok(Some(placement.directory(session_id)))
        })
    } else if placed {
        builder
    } else {
        builder.working_directory_resolver(|_session_id: &str| Ok(None))
    };
    builder.build().map_err(|error| error.to_string())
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

async fn context(agent: &Agent, expected: &str) -> Result<(), String> {
    if agent.harness_family() != nanocode::HarnessFamily::Codex {
        return Ok(());
    }
    let context = agent.context().await.map_err(|error| error.to_string())?;
    if context.workspace() != expected {
        return Err(format!(
            "placement: session {} uses {:?}, expected {expected:?}",
            agent.session_id(),
            context.workspace()
        ));
    }
    Ok(())
}

async fn children(fork: &Agent, placement: &Placement) -> Result<(), String> {
    let (same, _) = fork.spawn().await.map_err(|error| error.to_string())?;
    context(&same, OVERRIDE).await?;
    check(&same, "same-harness child", OVERRIDE_TEXT).await?;
    let (child, _) = fork
        .spawn_with(SpawnOptions::new().harness_model(AntigravityHarness::selection(MODEL)))
        .await
        .map_err(|error| error.to_string())?;
    check(&child, "placed cross-harness child", OVERRIDE_TEXT).await?;
    let (claude, _) = fork
        .spawn_with(
            SpawnOptions::new()
                .harness_model(ModelSelection::Claude(nanocode::ClaudeModel::Haiku55)),
        )
        .await
        .map_err(|error| error.to_string())?;
    context(&claude, OVERRIDE).await?;
    check(&claude, "cross-harness Claude child", OVERRIDE_TEXT).await?;
    let (codex, _) = fork
        .spawn_with(
            SpawnOptions::new().harness_model(ModelSelection::Codex(nanocode::codex::Model::Luna)),
        )
        .await
        .map_err(|error| error.to_string())?;
    context(&codex, OVERRIDE).await?;
    check(&codex, "explicit Codex child", OVERRIDE_TEXT).await?;
    placement.next.set(PathBuf::from(CHILD));
    let (own, _) = child.spawn().await.map_err(|error| error.to_string())?;
    check(&own, "child with its own placement", CHILD_TEXT).await?;
    Ok(())
}

async fn source(
    model: Arc<ProbeModel>,
    media: &Media,
    mutation: AntigravityMutation,
    source_model: ModelSelection,
) -> Result<(SessionStore, nanocode::SessionCheckpoint), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let original = runtime_for(Arc::clone(&model), store.clone(), None, mutation)?;
    let (source, _) = original
        .spawn()
        .harness_model(source_model)
        .build()
        .await
        .map_err(|error| error.to_string())?;
    context(&source, RUNTIME).await?;
    source
        .prompt(PromptRequest::new("Prepare placement checkpoint"))
        .await
        .map_err(|error| error.to_string())?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    let checkpoint = source
        .checkpoint()
        .await
        .map_err(|error| error.to_string())?;
    source
        .disconnect()
        .await
        .map_err(|error| error.to_string())?;
    Ok((store, checkpoint))
}

async fn ordinary_resume(
    model: Arc<ProbeModel>,
    media: &Media,
    mutation: AntigravityMutation,
    source_model: ModelSelection,
) -> Result<(), String> {
    let (store, checkpoint) = source(Arc::clone(&model), media, mutation, source_model).await?;
    let ordinary = runtime_for(Arc::clone(&model), store.clone(), None, mutation)?;
    let (resumed, _) = ordinary
        .resume(checkpoint.clone())
        .await
        .map_err(|error| format!("ordinary resume: {error}"))?;
    context(&resumed, RUNTIME).await?;
    resumed
        .disconnect()
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn reopen(runtime: &Nanocode, store: &SessionStore, agent: Agent) -> Result<Agent, String> {
    context(&agent, OVERRIDE).await?;
    check(&agent, "placed resume", OVERRIDE_TEXT).await?;
    agent
        .disconnect()
        .await
        .map_err(|error| error.to_string())?;
    let (opened, _) = runtime
        .open_session(agent.session_id())
        .await
        .map_err(|error| error.to_string())?;
    context(&opened, OVERRIDE).await?;
    check(&opened, "placed durable open", OVERRIDE_TEXT).await?;
    opened
        .disconnect()
        .await
        .map_err(|error| error.to_string())?;
    let stored = store
        .load(agent.session_id())
        .await
        .map_err(|error| error.to_string())?;
    if stored.summary.record.workspace.as_deref() != Some(Path::new(RUNTIME)) {
        return Err("placement: durable open rewrote the recorded workspace".to_owned());
    }
    let (loaded, _) = runtime
        .open_loaded(store, &stored)
        .await
        .map_err(|error| error.to_string())?;
    context(&loaded, OVERRIDE).await?;
    check(&loaded, "placed loaded open", OVERRIDE_TEXT).await?;
    Ok(loaded)
}

async fn run_case(
    model: Arc<ProbeModel>,
    media: &Media,
    mutation: AntigravityMutation,
    source_model: ModelSelection,
) -> Result<(), String> {
    let codex = source_model.as_codex().is_some();
    let writes_before = model.writes.get().len();
    let (store, checkpoint) = source(Arc::clone(&model), media, mutation, source_model).await?;
    let placement = Arc::new(Placement::new(OVERRIDE));
    let placed = runtime_for(
        Arc::clone(&model),
        store.clone(),
        Some(Arc::clone(&placement)),
        mutation,
    )?;
    let (moved, _) = placed
        .resume(checkpoint)
        .await
        .map_err(|error| format!("placed resume: {error}"))?;
    let moved = reopen(&placed, &store, moved).await?;
    let (fork, _) = moved
        .fork(nanocode::ForkRequest::latest())
        .await
        .map_err(|error| error.to_string())?;
    context(&fork, OVERRIDE).await?;
    let saved = fork.checkpoint().await.map_err(|error| error.to_string())?;
    let payload: Value = saved
        .payload()
        .decode()
        .map_err(|error| error.to_string())?;
    if codex && payload["conversation"]["workspace"].as_str() != Some(RUNTIME) {
        return Err("placement: the fork rewrote the checkpoint workspace label".to_owned());
    }
    check(&fork, "placed checkpoint fork", OVERRIDE_TEXT).await?;
    children(&fork, &placement).await?;
    let writes = model.writes.get();
    if writes.len() != writes_before + 9
        || writes
            .iter()
            .any(|path| path.parent() == Some(Path::new(RUNTIME)))
    {
        return Err(format!("placement: unexpected shell writes {writes:?}"));
    }
    Ok(())
}

async fn run(
    model: Arc<ProbeModel>,
    media: &Media,
    mutation: AntigravityMutation,
) -> Result<(), String> {
    for source_model in [
        ModelSelection::Codex(nanocode::codex::Model::Luna),
        ModelSelection::Claude(nanocode::ClaudeModel::Haiku55),
    ] {
        let label = source_model.to_string();
        ordinary_resume(Arc::clone(&model), media, mutation, source_model.clone())
            .await
            .map_err(|error| format!("{label} fallback: {error}"))?;
        run_case(Arc::clone(&model), media, mutation, source_model)
            .await
            .map_err(|error| format!("{label} placement: {error}"))?;
    }
    Ok(())
}

pub(super) fn simulate(seed: u64, mutation: AntigravityMutation) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = Media {
        kv: SimSql::open(seed, &clock),
        gates: Arc::new(nanocode_gatelog::MemoryGates::new()),
    };
    let model = Arc::new(ProbeModel::default());
    let (ended, result) = epoch(
        seed,
        &clock,
        "session placement",
        run(Arc::clone(&model), &media, mutation),
    );
    let wrong = match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => Vec::new(),
        (Ended::Finished, Some(Err(error))) => vec![error],
        (ended, _) => vec![format!("workspace ended {ended:?} without a result")],
    };
    (model.calls.load(Ordering::Acquire), wrong)
}
