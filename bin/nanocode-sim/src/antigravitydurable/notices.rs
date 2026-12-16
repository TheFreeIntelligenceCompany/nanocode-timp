use super::*;
use nanocode::process::{ExecCommand, ExecCommandResult, ProcessFuture, ShellExecutor, WriteStdin};

const BUILD: &str = "build";
const SERVE: &str = "serve";
const WAITING: &str = "waiting for the build";
const FINISHED: &str = "finished with result";
const POLLS: u64 = 20;
const SLICE: Duration = Duration::from_millis(250);
const CELL_YIELD: u64 = 10_000;

#[derive(Default)]
struct TaskShell {
    scripts: Atom<Vec<String>>,
    polls: AtomicU64,
    terminated: Atom<Vec<String>>,
}

impl TaskShell {
    fn script(&self, session: i64) -> Option<String> {
        let index = usize::try_from(session).ok()?.checked_sub(1)?;
        self.scripts.read(|scripts| scripts.get(index).cloned())
    }
}

pub(super) const fn running(session: i64) -> ExecCommandResult {
    ExecCommandResult {
        error: None,
        chunk_id: None,
        wall_time_seconds: 0.0,
        exit_code: None,
        session_id: Some(session),
        original_token_count: None,
        output: String::new(),
        time_left_seconds: None,
    }
}

impl ShellExecutor for TaskShell {
    fn execute<'a>(
        &'a self,
        command: ExecCommand,
        _workspace: &'a std::path::Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async move {
            let session = self.scripts.update(|scripts| {
                scripts.push(command.script.clone());
                scripts.len()
            });
            running(i64::try_from(session).expect("a session id fits i64"))
        })
    }

    fn write_stdin(&self, request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        Box::pin(async move {
            let session = i64::from(request.session_id);
            let wait = request
                .yield_time_ms
                .map_or(SLICE, Duration::from_millis)
                .min(SLICE);
            nanocode_platform::sleep(wait).await;
            let terminated = self
                .script(session)
                .is_some_and(|script| self.terminated.read(|ended| ended.contains(&script)));
            if terminated {
                return ExecCommandResult::failed(
                    Duration::ZERO,
                    format!("unknown session {session}"),
                );
            }
            if self.script(session).as_deref() == Some(BUILD)
                && self.polls.fetch_add(1, Ordering::AcqRel) + 1 >= POLLS
            {
                let mut done = running(session);
                done.exit_code = Some(0);
                done.session_id = None;
                done.output = "built".to_owned();
                return done;
            }
            running(session)
        })
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(async {})
    }

    fn terminate(&self, session_id: i64, _caller: Option<String>) -> ProcessFuture<'_, ()> {
        Box::pin(async move {
            if let Some(script) = self.script(session_id) {
                self.terminated.update(|ended| ended.push(script.clone()));
            }
        })
    }
}

#[derive(Default)]
struct NoticeWire {
    calls: AtomicU64,
    phase: AtomicU64,
    bodies: Atom<Vec<String>>,
}

struct NoticeSender(Arc<NoticeWire>);

pub(super) fn exec(code: &str) -> Vec<Value> {
    vec![
        json!({"functionCall": {"name": "exec", "args": {"code": code, "yield_time_ms": CELL_YIELD}}}),
    ]
}

impl nanocode_http::layer::Sender for NoticeSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let wire = &self.0;
            wire.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            wire.bodies.update(|bodies| bodies.push(body.clone()));
            let last = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|body| body["contents"].as_array()?.last().map(Value::to_string))
                .unwrap_or_default();
            if let Some((_, rest)) = last.split_once("Script running with cell ID ") {
                let cell = rest
                    .split(|ch: char| !ch.is_ascii_alphanumeric())
                    .next()
                    .unwrap_or_default();
                return Ok(model_response(
                    vec![
                        json!({"functionCall": {"name": "wait", "args": {"cell_id": cell, "yield_time_ms": CELL_YIELD}}}),
                    ],
                    true,
                ));
            }
            let parts = match wire.phase.fetch_add(1, Ordering::AcqRel) {
                0 => exec(&format!(
                    "await tools.run_command({{CommandLine: '{BUILD}', toolSummary: 'Build', WaitMsBeforeAsync: 500}}); text('started');"
                )),
                1 => vec![json!({"text": WAITING})],
                3 => exec(&format!(
                    "await tools.run_command({{CommandLine: '{SERVE}', toolSummary: 'Serve', WaitMsBeforeAsync: 500, IsDaemon: true}}); text('serving');"
                )),
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

async fn run(wire: Arc<NoticeWire>, shell: Arc<TaskShell>, media: &Media) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let tools = nanocode::antigravity::host_tools(
        std::env::temp_dir(),
        std::env::temp_dir().join("nanocode-sim-antigravity"),
        Arc::new(NoFiles),
        Arc::clone(&shell) as Arc<dyn ShellExecutor>,
    )
    .map_err(|error| error.to_string())?;
    let runtime = runtime(
        Arc::new(NoticeSender(Arc::clone(&wire))),
        store,
        None,
        tools,
        false,
    )?;
    let (agent, events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    drop(events);
    for request in ["antigravity-build", "antigravity-serve"] {
        let done = agent
            .prompt(PromptRequest::new(PROMPT).request_id(request))
            .await
            .map_err(|error| format!("admit: {error}"))?
            .result()
            .await
            .map_err(|error| format!("{request}: {error}"))?;
        if done.final_message != DONE {
            return Err(format!(
                "antigravity_busy_ignored: the {request} turn ended with {:?} while its command ran",
                done.final_message
            ));
        }
    }
    let bodies = wire.bodies.get();
    let noticed = bodies
        .iter()
        .any(|body| body.contains(FINISHED) && body.contains("SYSTEM_MESSAGE"));
    if !noticed {
        return Err(
            "antigravity_notices_dropped: the request after the build did not carry its finish notice"
                .to_owned(),
        );
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    if !shell
        .terminated
        .read(|ended| ended.iter().any(|script| script == SERVE))
    {
        return Err("antigravity_close_skipped: the agent's daemon outlived the agent".to_owned());
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let wire = Arc::new(NoticeWire::default());
    let shell = Arc::new(TaskShell::default());
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity notices",
        run(Arc::clone(&wire), Arc::clone(&shell), &media),
    ) {
        (_, Some(Ok(()))) => {}
        (_, Some(Err(error))) => wrong.push(error),
        (ended, None) => wrong.push(format!(
            "antigravity notices ended {ended:?} without a result"
        )),
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}
