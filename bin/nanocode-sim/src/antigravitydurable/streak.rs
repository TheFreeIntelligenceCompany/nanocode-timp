use super::notices::{exec, running};
use super::*;
use nanocode::process::{ExecCommand, ExecCommandResult, ProcessFuture, ShellExecutor, WriteStdin};
use nanocode_backend_antigravity_tools::{REMINDER, system_message};

const ROUNDS: u64 = 4;
const SHORT: &str = "short";
const LONG: &str = "long";
const SHORT_POLLS: u64 = 8;
const LONG_POLLS: u64 = 40;
const IDLE_REQUESTS: u64 = 4;
const RESUMED_IDLE_REQUESTS: u64 = 3;
const RESUMED_TURN: &str = "streak-resumed";
const WAITING: &str = "waiting for the commands";
const SLICE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
enum Shape {
    Rounds,
    Idle,
    Resumed,
    Direct,
}

#[derive(Default)]
struct StreakWire {
    calls: AtomicU64,
    script: Atom<VecDeque<Vec<Value>>>,
    bodies: Atom<Vec<String>>,
}

struct StreakSender(Arc<StreakWire>);

impl nanocode_http::layer::Sender for StreakSender {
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
            let parts = wire
                .script
                .update(VecDeque::pop_front)
                .unwrap_or_else(|| vec![json!({"text": DONE})]);
            Ok(model_response(parts, true))
        })
    }
}

#[derive(Default)]
struct StagedShell {
    scripts: Atom<BTreeMap<i64, String>>,
    polls: Atom<BTreeMap<i64, u64>>,
}

impl ShellExecutor for StagedShell {
    fn execute<'a>(
        &'a self,
        command: ExecCommand,
        _workspace: &'a std::path::Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async move {
            let session = self.scripts.update(|scripts| {
                let session = scripts.last_key_value().map_or(1, |(last, _)| last + 1);
                scripts.insert(session, command.script.clone());
                session
            });
            running(session)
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
            let polls = self.polls.update(|polls| {
                let count = polls.entry(session).or_default();
                *count += 1;
                *count
            });
            let short = self
                .scripts
                .read(|scripts| scripts.get(&session).is_some_and(|script| script == SHORT));
            let limit = if short { SHORT_POLLS } else { LONG_POLLS };
            let mut result = running(session);
            if polls >= limit {
                result.exit_code = Some(0);
                result.session_id = None;
                result.output = "finished".to_owned();
            }
            result
        })
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(async {})
    }
}

fn reminded(body: &str) -> Result<bool, String> {
    let body: Value =
        serde_json::from_str(body).map_err(|error| format!("parse request body: {error}"))?;
    Ok(body.to_string().contains(REMINDER))
}

fn quiet(wire: &StreakWire, label: &str) -> Result<(), String> {
    for body in wire.bodies.get().iter() {
        if reminded(body)? {
            return Err(format!(
                "antigravity_code_mode_reminded: a Code Mode session sent the batching reminder \
                 after {label}"
            ));
        }
    }
    Ok(())
}

fn last_result(body: &str) -> Option<String> {
    let body: Value = serde_json::from_str(body).ok()?;
    let part = body["contents"].as_array()?.last()?["parts"]
        .as_array()?
        .last()?;
    let response = part["functionResponse"]["response"].as_object()?;
    response.values().next()?.as_str().map(str::to_owned)
}

fn staged_tools() -> Result<Tools, String> {
    nanocode::antigravity::host_tools(
        std::env::temp_dir(),
        std::env::temp_dir().join("nanocode-sim-antigravity"),
        Arc::new(NoFiles),
        Arc::new(StagedShell::default()),
    )
    .map_err(|error| error.to_string())
}

async fn turn(
    wire: &Arc<StreakWire>,
    media: &Media,
    tools: Tools,
    direct: bool,
    resumed: bool,
    request_id: &str,
) -> Result<u64, String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let sender = Arc::new(StreakSender(Arc::clone(wire)));
    let runtime = runtime(sender, store, None, tools, direct)?;
    let (agent, events) = match resumed {
        false => runtime.spawn().session_id(SESSION).build().await,
        true => runtime.open_session(SESSION).await,
    }
    .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let done = agent
        .prompt(PromptRequest::new(PROMPT).request_id(request_id))
        .await
        .map_err(|error| format!("admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("the turn ended with {:?}", done.final_message));
    }
    let checkpoint = agent
        .checkpoint()
        .await
        .map_err(|error| format!("checkpoint: {error}"))?;
    let payload: Value = checkpoint
        .payload()
        .decode()
        .map_err(|error| format!("decode checkpoint: {error}"))?;
    let streak = payload["streak"]
        .as_u64()
        .ok_or("the checkpoint lacks a streak count")?;
    agent
        .disconnect()
        .await
        .map_err(|error| format!("disconnect: {error}"))?;
    Ok(streak)
}

async fn rounds(wire: &Arc<StreakWire>, media: &Media) -> Result<(), String> {
    wire.script
        .set((0..ROUNDS).map(|_| exec("text('ok');")).collect());
    let streak = turn(wire, media, agy_tools(), false, false, TURN).await?;
    quiet(wire, "single-call exec rounds")?;
    if streak != 0 {
        return Err(format!(
            "antigravity_code_mode_reminded: single-call exec rounds left streak={streak}, not 0"
        ));
    }
    Ok(())
}

fn command(script: &str) -> String {
    format!(
        "await tools.run_command({{CommandLine: '{script}', toolSummary: 'Run', \
         WaitMsBeforeAsync: 500}});"
    )
}

async fn idle(wire: &Arc<StreakWire>, media: &Media) -> Result<(), String> {
    let code = format!("{} {} text('started');", command(SHORT), command(LONG));
    let waiting = vec![json!({"text": WAITING})];
    wire.script
        .set(VecDeque::from([exec(&code), waiting.clone(), waiting]));
    let streak = turn(wire, media, staged_tools()?, false, false, TURN).await?;
    let requests = wire.calls.load(Ordering::Acquire);
    if requests != IDLE_REQUESTS {
        return Err(format!(
            "the idle turn made {requests} requests, not {IDLE_REQUESTS} with two idle notices"
        ));
    }
    quiet(wire, "two text replies and two idle notices")?;
    if streak != 0 {
        return Err(format!(
            "antigravity_code_mode_reminded: idle replies left streak={streak}, not 0"
        ));
    }
    Ok(())
}

async fn resumed(wire: &Arc<StreakWire>, media: &Media) -> Result<(), String> {
    let list = vec![json!({"functionCall": {"name": "manage_task", "args": {"Action": "list"}}})];
    wire.script.set(VecDeque::from([list]));
    let seeded = turn(wire, media, agy_tools(), true, false, TURN).await?;
    if seeded != 2 {
        return Err(format!(
            "the direct seed turn left streak={seeded}, not 2 before resuming in Code Mode"
        ));
    }
    wire.bodies.update(Vec::clear);
    let before = wire.calls.load(Ordering::Acquire);
    let code = format!("{} text('started');", command(SHORT));
    let waiting = vec![json!({"text": WAITING})];
    wire.script.set(VecDeque::from([exec(&code), waiting]));
    let streak = turn(wire, media, staged_tools()?, false, true, RESUMED_TURN).await?;
    let requests = wire.calls.load(Ordering::Acquire) - before;
    if requests != RESUMED_IDLE_REQUESTS {
        return Err(format!(
            "the resumed idle turn made {requests} requests, not {RESUMED_IDLE_REQUESTS}"
        ));
    }
    quiet(wire, "an idle notice on a resumed session")?;
    if streak != 2 {
        return Err(format!(
            "antigravity_code_mode_reminded: resumed idle turn changed streak from 2 to {streak}"
        ));
    }
    Ok(())
}

async fn direct(wire: &Arc<StreakWire>, media: &Media) -> Result<(), String> {
    let list = vec![json!({"functionCall": {"name": "manage_task", "args": {"Action": "list"}}})];
    wire.script.set(VecDeque::from([list.clone(), list]));
    turn(wire, media, agy_tools(), true, false, TURN).await?;
    let bodies = wire.bodies.get();
    let first = bodies
        .get(1)
        .ok_or("a direct session sent no request after one round")?;
    if reminded(first)? {
        return Err("a direct session sent the batching reminder after one round".to_owned());
    }
    let second = bodies
        .get(2)
        .ok_or("a direct session sent no request after two rounds")?;
    let expected = system_message(REMINDER);
    match last_result(second).is_some_and(|result| result.ends_with(&expected)) {
        true => Ok(()),
        false => Err("a direct session's second single-call round lacks the reminder".to_owned()),
    }
}

async fn run(shape: Shape, wire: Arc<StreakWire>, media: &Media) -> Result<(), String> {
    match shape {
        Shape::Rounds => rounds(&wire, media).await,
        Shape::Idle => idle(&wire, media).await,
        Shape::Resumed => resumed(&wire, media).await,
        Shape::Direct => direct(&wire, media).await,
    }
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let mut calls = 0;
    let mut wrong = Vec::new();
    for shape in [Shape::Rounds, Shape::Idle, Shape::Resumed, Shape::Direct] {
        let clock = Clock::new();
        crate::host::enter(seed, &clock);
        let media = media(seed, &clock);
        let wire = Arc::new(StreakWire::default());
        let label = format!("antigravity streak {shape:?}");
        match epoch(seed, &clock, &label, run(shape, Arc::clone(&wire), &media)) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => wrong.push(format!("{shape:?}: {error}")),
            (ended, _) => wrong.push(format!("{shape:?}: ended {ended:?} without a result")),
        }
        calls += wire.calls.load(Ordering::Acquire);
    }
    (calls, wrong)
}
