use super::*;
use nanocode_agent_core::events::AgentEventKind;

const FIRST_ROUND: &str = "antigravity-first-round";
const STEER_ID: &str = "antigravity-first-round-steer";
const STEER_TEXT: &str = "FIRSTMARK use the second ledger";
const STEER_MARK: &str = "FIRSTMARK";
const NOTED: &str = "noted";
const TOOL_PREEMPT_ID: &str = "antigravity-tool-preempt";
const TOOL_PREEMPT_MARK: &str = "TOOLPREEMPTMARK";
const MODEL_PREEMPT_ID: &str = "antigravity-model-preempt";
const MODEL_PREEMPT_MARK: &str = "MODELPREEMPTMARK";
const HELD_MARK: &str = "HELDMARK";
const RACE_TURN: &str = "antigravity-boundary-race";
const RACE_STEER_ID: &str = "antigravity-boundary-race-steer";
const RACE_MARK: &str = "RACEMARK";
const PREEMPT_RESUME_TURN: &str = "antigravity-preempt-resume";
const PREEMPT_RESUME_STEER_ID: &str = "antigravity-preempt-resume-steer";
const PREEMPT_RESUME_MARK: &str = "PREEMPTRESUMEMARK";
const CONC_TURN: &str = "antigravity-concurrent-steers";
const CONC_FIRST_ID: &str = "antigravity-concurrent-steer-1";
const CONC_SECOND_ID: &str = "antigravity-concurrent-steer-2";
const CONC_FIRST_MARK: &str = "CONCFIRSTMARK";
const CONC_SECOND_MARK: &str = "CONCSECONDMARK";
const PREEMPT_YIELD: Duration = Duration::from_secs(10);
const PREEMPT_HOLD: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    Fresh,
    Recovered,
}

#[derive(Default)]
struct SteerWire {
    calls: AtomicU64,
    holding: Signal,
    steered: Signal,
    bodies: Atom<Vec<String>>,
    hang: AtomicBool,
}

struct SteerSender {
    wire: Arc<SteerWire>,
    start: Start,
}

impl nanocode_http::layer::Sender for SteerSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let wire = &self.wire;
            let call = wire.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            wire.bodies.update(|bodies| bodies.push(body.clone()));
            let held = match self.start {
                Start::Fresh => 0,
                Start::Recovered => 1,
            };
            let parts = match call {
                0 if self.start == Start::Recovered => {
                    vec![json!({"functionCall": {"name": HOLD, "args": {}}})]
                }
                call if call == held => {
                    wire.holding.fire();
                    wire.steered.wait().await;
                    vec![json!({"text": NOTED})]
                }
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

struct SteerHold(Arc<SteerWire>);

impl nanocode::FunctionHandler for SteerHold {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            if self.0.hang.swap(false, Ordering::AcqRel) {
                loop {
                    nanocode_platform::sleep(POLL).await;
                }
            }
            Ok(Value::String(format!("{HOLD} output")))
        })
    }
}

struct Unknown;

impl nanocode::ToolRecovery for Unknown {
    fn recover<'a>(
        &'a self,
        _name: &'a str,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Option<nanocode_tool_runtime::ToolOutput>> {
        Box::pin(async { None })
    }
}

fn steer_tools(
    wire: &Arc<SteerWire>,
) -> Result<Tools, String> {
    Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(SteerHold(Arc::clone(wire))),
        ))
        .tool_recovery(Arc::new(Unknown))
        .build()
        .map_err(|error| error.to_string())
}

async fn run(
    wire: Arc<SteerWire>,
    media: &Media,
    store: Store,
    start: Start,
    resumed: bool,
) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let sender = SteerSender {
        wire: Arc::clone(&wire),
        start,
    };
    let tools = steer_tools(&wire)?;
    let runtime = runtime(Arc::new(sender), session, facts, tools, true)?;
    let (agent, mut events) = match resumed {
        false => runtime.spawn().session_id(SESSION).build().await,
        true => runtime.open_session(SESSION).await,
    }
    .map_err(|error| format!("open: {error}"))?;
    let request = match resumed {
        false => PromptRequest::new(PROMPT),
        true => PromptRequest::new(
            runtime
                .durable_prompt(&agent, FIRST_ROUND)
                .await
                .map_err(|error| format!("durable prompt: {error}"))?
                .ok_or("the moved turn's prompt is not stored")?,
        ),
    };
    let turn = agent
        .prompt(request.request_id(FIRST_ROUND))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    if start == Start::Fresh || resumed {
        wire.holding.wait().await;
        let steered = turn
            .control()
            .steer_with_id(STEER_ID.to_owned(), Prompt::new(STEER_TEXT))
            .await;
        wire.steered.fire();
        steered.map_err(|error| {
            format!(
                "antigravity_steer_boundary_per_process: a steer in the first model round of a {start:?} process was refused: {error}"
            )
        })?;
    }
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!(
            "the steered turn ended with {:?}",
            done.final_message
        ));
    }
    let mut steered = 0;
    while let Some(event) = events.try_recv() {
        let payload: Value = serde_json::from_str(event.payload.get()).unwrap_or(Value::Null);
        if event.kind == AgentEventKind::RunSteered
            && payload["message_id"].as_str() == Some(STEER_ID)
        {
            steered += 1;
        }
    }
    if steered != 1 {
        return Err(format!(
            "antigravity_run_steered_missing: the steer was reported read {steered} times, not once"
        ));
    }
    Ok(())
}

fn simulate_start(seed: u64, store: Store, start: Start) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let wire = Arc::new(SteerWire::default());
    wire.hang
        .store(start == Start::Recovered, Ordering::Release);
    let label = format!("antigravity steers {store:?} {start:?}");
    let mut wrong = Vec::new();
    let mut resumed = false;
    for number in 0..EPOCHS_MAX {
        let work = run(Arc::clone(&wire), &media, store, start, resumed);
        match epoch(seed, &clock, &format!("{label} {number}"), work) {
            (_, Some(Ok(()))) => break,
            (Ended::Crashed | Ended::Stuck, None) if !resumed => resumed = true,
            (_, Some(Err(error))) => {
                wrong.push(format!("{label}: {error}"));
                break;
            }
            (ended, None) => {
                wrong.push(format!(
                    "{label}: epoch {number} ended {ended:?} without a result"
                ));
                break;
            }
        }
    }
    let bodies = wire.bodies.get();
    let marked = bodies
        .last()
        .map_or(0, |body| body.matches(STEER_MARK).count());
    if wrong.is_empty() && marked != 1 {
        wrong.push(format!(
            "{label}: the last model request held the steer {marked} times, not once"
        ));
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

struct PreemptWire {
    clock: Arc<Clock>,
    calls: AtomicU64,
    holding: Signal,
    entered: Atom<Option<u64>>,
    stale_ran: AtomicBool,
    bodies: Atom<Vec<(u64, String)>>,
}

struct PreemptHold(Arc<PreemptWire>, bool);

impl nanocode::FunctionHandler for PreemptHold {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            if self.1 {
                self.0.stale_ran.store(true, Ordering::Release);
                return Ok(Value::String(HELD_MARK.to_owned()));
            }
            let now = self.0.clock.now_ns();
            self.0.entered.update(|entered| *entered = Some(now));
            nanocode_platform::sleep(PREEMPT_HOLD).await;
            Ok(Value::String(HELD_MARK.to_owned()))
        })
    }
}

struct ToolPreemptSender(Arc<PreemptWire>);

impl nanocode_http::layer::Sender for ToolPreemptSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let now = self.0.clock.now_ns();
            self.0
                .bodies
                .update(|bodies| bodies.push((now, body.clone())));
            let parts = match call {
                0 => vec![json!({
                    "functionCall": {
                        "name": "exec",
                        "args": {
                            "code": format!("const held = await tools.{HOLD}({{}}); text(JSON.stringify(held));"),
                            "yield_time_ms": PREEMPT_YIELD.as_millis()
                        }
                    }
                })],
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

struct ModelPreemptSender(Arc<PreemptWire>);

impl nanocode_http::layer::Sender for ModelPreemptSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let now = self.0.clock.now_ns();
            self.0
                .bodies
                .update(|bodies| bodies.push((now, body.clone())));
            let parts = match call {
                0 => {
                    self.0.holding.fire();
                    nanocode_platform::sleep(PREEMPT_HOLD).await;
                    vec![json!({"functionCall": {"name": HOLD, "args": {}}})]
                }
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

async fn run_tool_preempt(wire: Arc<PreemptWire>, kv: SimSql) -> Result<(), String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Wait until the hold ends",
            json!({"type": "object", "properties": {}}),
            Arc::new(PreemptHold(Arc::clone(&wire), false)),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = runtime(
        Arc::new(ToolPreemptSender(Arc::clone(&wire))),
        store,
        None,
        tools,
        false,
    )?;
    let (agent, _events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id("ag-tool-preempt-turn"))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    while wire.entered.get().is_none() {
        nanocode_platform::sleep(POLL).await;
    }
    nanocode_platform::sleep(Duration::from_millis(100)).await;
    turn.control()
        .steer_with_id(
            TOOL_PREEMPT_ID.to_owned(),
            Prompt::new(format!("{TOOL_PREEMPT_MARK} switch now")),
        )
        .await
        .map_err(|error| format!("steer: {error}"))?;
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("tool preempt ended with {:?}", done.final_message));
    }
    Ok(())
}

async fn run_model_preempt(wire: Arc<PreemptWire>, kv: SimSql) -> Result<(), String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Stale tool that must not run",
            json!({"type": "object", "properties": {}}),
            Arc::new(PreemptHold(Arc::clone(&wire), true)),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store)
        .google(
            harness(Arc::new(ModelPreemptSender(Arc::clone(&wire))), true)
                .steer_preempts_model(true),
        )
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, _events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id("ag-model-preempt-turn"))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    wire.holding.wait().await;
    nanocode_platform::sleep(Duration::from_millis(100)).await;
    turn.control()
        .steer_with_id(
            MODEL_PREEMPT_ID.to_owned(),
            Prompt::new(format!("{MODEL_PREEMPT_MARK} stop and pivot")),
        )
        .await
        .map_err(|error| format!("steer: {error}"))?;
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("model preempt ended with {:?}", done.final_message));
    }
    Ok(())
}

fn simulate_tool_preempt(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let kv = SimSql::open(seed, &clock);
    let wire = Arc::new(PreemptWire {
        clock: Arc::clone(&clock),
        calls: AtomicU64::new(0),
        holding: Signal::new(),
        entered: Atom::new(None),
        stale_ran: AtomicBool::new(false),
        bodies: Atom::new(Vec::new()),
    });
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity tool preempt",
        run_tool_preempt(Arc::clone(&wire), kv),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(format!("antigravity tool preempt: {error}"))
        }
        (ended, _) => wrong.push(format!("antigravity tool preempt: ended {ended:?}")),
    }
    let bodies = wire.bodies.get();
    if wrong.is_empty() {
        if bodies.len() != 2 {
            wrong.push(format!(
                "antigravity tool preempt: expected 2 calls, got {}",
                bodies.len()
            ));
        } else {
            let (at, body) = &bodies[1];
            if body.matches(TOOL_PREEMPT_MARK).count() != 1 {
                wrong.push(
                    "antigravity tool preempt: second model request missed the steer".to_owned(),
                );
            }
            if body.contains(HELD_MARK) {
                wrong.push(
                    "antigravity_tool_steer_waits: tool steer waited for the cell to finish"
                        .to_owned(),
                );
            }
            let entered = wire.entered.get().unwrap_or_default();
            let bound = u64::try_from(PREEMPT_YIELD.as_nanos()).unwrap_or(u64::MAX);
            if at.saturating_sub(entered) >= bound {
                wrong.push(format!(
                    "antigravity_tool_steer_waits: steer reached model {} ms after tool start, not before yield",
                    at.saturating_sub(entered) / 1_000_000
                ));
            }
        }
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

fn simulate_model_preempt(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let kv = SimSql::open(seed, &clock);
    let wire = Arc::new(PreemptWire {
        clock: Arc::clone(&clock),
        calls: AtomicU64::new(0),
        holding: Signal::new(),
        entered: Atom::new(None),
        stale_ran: AtomicBool::new(false),
        bodies: Atom::new(Vec::new()),
    });
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity model preempt",
        run_model_preempt(Arc::clone(&wire), kv),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(format!("antigravity model preempt: {error}"))
        }
        (ended, _) => wrong.push(format!("antigravity model preempt: ended {ended:?}")),
    }
    let bodies = wire.bodies.get();
    if wrong.is_empty() {
        if wire.stale_ran.load(Ordering::Acquire) {
            wrong.push("antigravity_model_steer_waits: stale tool call ran before steer preempted the model".to_owned());
        }
        if bodies.len() != 2 {
            wrong.push(format!(
                "antigravity model preempt: expected 2 calls, got {}",
                bodies.len()
            ));
        } else {
            let (first_at, _) = &bodies[0];
            let (second_at, body) = &bodies[1];
            if body.matches(MODEL_PREEMPT_MARK).count() != 1 {
                wrong.push(
                    "antigravity model preempt: second model request missed the steer".to_owned(),
                );
            }
            let bound = u64::try_from(PREEMPT_YIELD.as_nanos()).unwrap_or(u64::MAX);
            if second_at.saturating_sub(*first_at) >= bound {
                wrong.push(format!(
                    "antigravity_model_steer_waits: steer waited {} ms for the in-flight model call",
                    second_at.saturating_sub(*first_at) / 1_000_000
                ));
            }
        }
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

struct RaceSender {
    calls: AtomicU64,
    bodies: Atom<Vec<String>>,
}

impl nanocode_http::layer::Sender for RaceSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            self.bodies.update(|bodies| bodies.push(body.clone()));
            let parts = match call {
                0 => {
                    nanocode_platform::sleep(Duration::from_millis(50)).await;
                    vec![json!({"text": NOTED})]
                }
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

async fn run_boundary_race(wire: Arc<RaceSender>, kv: SimSql) -> Result<(), String> {
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = runtime(wire, store, None, tools, true)?;
    let (agent, mut events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id(RACE_TURN))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    loop {
        let event = events
            .recv()
            .await
            .ok_or_else(|| "event stream closed before RunStarted".to_owned())?;
        if event.kind == AgentEventKind::RunStarted {
            break;
        }
    }
    turn.control()
        .steer_with_id(
            RACE_STEER_ID.to_owned(),
            Prompt::new(format!("{RACE_MARK} accept at current boundary")),
        )
        .await
        .map_err(|error| format!("antigravity_steer_boundary_races: steer failed: {error}"))?;
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE && done.final_message != NOTED {
        return Err(format!("boundary race ended with {:?}", done.final_message));
    }
    Ok(())
}

fn simulate_boundary_race(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let kv = SimSql::open(seed, &clock);
    let wire = Arc::new(RaceSender {
        calls: AtomicU64::new(0),
        bodies: Atom::new(Vec::new()),
    });
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity boundary race",
        run_boundary_race(Arc::clone(&wire), kv),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(format!("antigravity boundary race: {error}"))
        }
        (ended, _) => wrong.push(format!("antigravity boundary race: ended {ended:?}")),
    }
    let bodies = wire.bodies.get();
    let marked = bodies
        .last()
        .map_or(0, |body| body.matches(RACE_MARK).count());
    if wrong.is_empty() && marked != 1 {
        wrong.push(format!(
            "antigravity boundary race: last request held steer {marked} times, not once"
        ));
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

#[derive(Default)]
struct PreemptResumeWire {
    calls: AtomicU64,
    holding: Signal,
    crash_model2: AtomicBool,
    hang_tool: AtomicBool,
    bodies: Atom<Vec<String>>,
}

struct PreemptResumeSender(Arc<PreemptResumeWire>);

impl nanocode_http::layer::Sender for PreemptResumeSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            self.0.bodies.update(|bodies| bodies.push(body.clone()));
            let parts = match call {
                0 => {
                    self.0.holding.fire();
                    nanocode_platform::sleep(PREEMPT_HOLD).await;
                    vec![json!({"text": NOTED})]
                }
                1 if self.0.crash_model2.swap(false, Ordering::AcqRel) => loop {
                    nanocode_platform::sleep(POLL).await;
                },
                1 | 2 if !body.contains(&format!("{HOLD} output")) => {
                    vec![json!({"functionCall": {"name": HOLD, "args": {}}})]
                }
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

struct PreemptResumeHold(Arc<PreemptResumeWire>);

impl nanocode::FunctionHandler for PreemptResumeHold {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            if self.0.hang_tool.swap(false, Ordering::AcqRel) {
                loop {
                    nanocode_platform::sleep(POLL).await;
                }
            }
            Ok(Value::String(format!("{HOLD} output")))
        })
    }
}

async fn run_preempt_resume(
    wire: Arc<PreemptResumeWire>,
    media: &Media,
    store: Store,
    resumed: bool,
) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(PreemptResumeHold(Arc::clone(&wire))),
        ))
        .tool_recovery(Arc::new(Unknown))
        .build()
        .map_err(|error| error.to_string())?;
    let builder = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir());
    let builder = match facts {
        Some(facts) => builder.gates(facts),
        None => builder.durability(session),
    };
    let runtime = builder
        .google(
            harness(Arc::new(PreemptResumeSender(Arc::clone(&wire))), true)
                .steer_preempts_model(true),
        )
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, _events) = match resumed {
        false => runtime.spawn().session_id(SESSION).build().await,
        true => runtime.open_session(SESSION).await,
    }
    .map_err(|error| format!("open: {error}"))?;
    let request = match resumed {
        false => PromptRequest::new(PROMPT),
        true => PromptRequest::new(
            runtime
                .durable_prompt(&agent, PREEMPT_RESUME_TURN)
                .await
                .map_err(|error| format!("durable prompt: {error}"))?
                .unwrap_or_else(|| Prompt::new(PROMPT)),
        )
        .carry_steer(
            PREEMPT_RESUME_STEER_ID.to_owned(),
            Prompt::new(format!("{PREEMPT_RESUME_MARK} pivot after preempt")),
        ),
    };
    let turn = agent
        .prompt(request.request_id(PREEMPT_RESUME_TURN))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    if !resumed {
        wire.holding.wait().await;
        nanocode_platform::sleep(Duration::from_millis(100)).await;
        turn.control()
            .steer_with_id(
                PREEMPT_RESUME_STEER_ID.to_owned(),
                Prompt::new(format!("{PREEMPT_RESUME_MARK} pivot after preempt")),
            )
            .await
            .map_err(|error| format!("steer: {error}"))?;
    }
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!(
            "preempt resume ended with {:?}",
            done.final_message
        ));
    }
    Ok(())
}

fn simulate_preempt_resume(seed: u64, store: Store) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    let wire = Arc::new(PreemptResumeWire::default());
    wire.crash_model2.store(true, Ordering::Release);
    wire.hang_tool.store(true, Ordering::Release);
    let label = format!("antigravity preempt resume {store:?}");
    let mut wrong = Vec::new();
    let mut resumed = false;
    for number in 0..EPOCHS_MAX {
        let work = run_preempt_resume(Arc::clone(&wire), &media, store, resumed);
        match epoch(seed, &clock, &format!("{label} {number}"), work) {
            (_, Some(Ok(()))) => break,
            (Ended::Crashed | Ended::Stuck, None) => resumed = true,
            (_, Some(Err(error))) => {
                wrong.push(format!("{label}: {error}"));
                break;
            }
            (ended, None) => {
                wrong.push(format!(
                    "{label}: epoch {number} ended {ended:?} without a result"
                ));
                break;
            }
        }
    }
    let bodies = wire.bodies.get();
    let marked = bodies
        .last()
        .map_or(0, |body| body.matches(PREEMPT_RESUME_MARK).count());
    if wrong.is_empty() && marked != 1 {
        let counts: Vec<usize> = bodies
            .iter()
            .map(|body| body.matches(PREEMPT_RESUME_MARK).count())
            .collect();
        wrong.push(format!(
            "{label}: the last model request held the steer {marked} times, not once (calls={} counts={counts:?})",
            bodies.len()
        ));
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

#[derive(Default)]
struct ConcurrentWire {
    calls: AtomicU64,
    holding: Signal,
    steered: Signal,
    bodies: Atom<Vec<String>>,
}

struct ConcurrentSender(Arc<ConcurrentWire>);

impl nanocode_http::layer::Sender for ConcurrentSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            self.0.bodies.update(|bodies| bodies.push(body.clone()));
            let parts = match call {
                0 => {
                    self.0.holding.fire();
                    self.0.steered.wait().await;
                    vec![json!({"text": NOTED})]
                }
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

async fn run_concurrent_steers(wire: Arc<ConcurrentWire>, kv: SimSql) -> Result<(), String> {
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = runtime(Arc::new(ConcurrentSender(Arc::clone(&wire))), store, None, tools, true)?;
    let (agent, _events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id(CONC_TURN))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    wire.holding.wait().await;
    let first_control = turn.control();
    let second_control = turn.control();
    let first = first_control.steer_with_id(
        CONC_FIRST_ID.to_owned(),
        Prompt::new(format!("{CONC_FIRST_MARK} first steer")),
    );
    let second = second_control.steer_with_id(
        CONC_SECOND_ID.to_owned(),
        Prompt::new(format!("{CONC_SECOND_MARK} second steer")),
    );
    let (first, second) = nanocode_sync::future::join(first, second).await;
    wire.steered.fire();
    first.map_err(|error| format!("first steer: {error}"))?;
    second.map_err(|error| format!("second steer: {error}"))?;
    let done = turn
        .result()
        .await
        .map_err(|error| format!("turn: {error}"))?;
    if done.final_message != DONE {
        return Err(format!(
            "concurrent steers ended with {:?}",
            done.final_message
        ));
    }
    Ok(())
}

fn simulate_concurrent_steers(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let kv = SimSql::open(seed, &clock);
    let wire = Arc::new(ConcurrentWire::default());
    let mut wrong = Vec::new();
    match epoch(
        seed,
        &clock,
        "antigravity concurrent steers",
        run_concurrent_steers(Arc::clone(&wire), kv),
    ) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(format!("antigravity concurrent steers: {error}"))
        }
        (ended, _) => wrong.push(format!("antigravity concurrent steers: ended {ended:?}")),
    }
    let bodies = wire.bodies.get();
    if wrong.is_empty() {
        let last = bodies.last().map_or("", String::as_str);
        let first = last.find(CONC_FIRST_MARK);
        let second = last.find(CONC_SECOND_MARK);
        match (first, second) {
            (Some(first), Some(second)) if first < second => {}
            _ => wrong.push(
                "antigravity_steer_order_broken: concurrent steers did not arrive in order"
                    .to_owned(),
            ),
        }
    }
    (wire.calls.load(Ordering::Acquire), wrong)
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let mut calls = 0;
    let mut wrong = Vec::new();
    for store in [Store::Kv, Store::GateLog] {
        for start in [Start::Fresh, Start::Recovered] {
            let (made, errors) = simulate_start(seed, store, start);
            calls += made;
            wrong.extend(errors);
        }
        let (made, errors) = simulate_preempt_resume(seed, store);
        calls += made;
        wrong.extend(errors);
    }
    let (made, errors) = simulate_tool_preempt(seed);
    calls += made;
    wrong.extend(errors);
    let (made, errors) = simulate_model_preempt(seed);
    calls += made;
    wrong.extend(errors);
    let (made, errors) = simulate_boundary_race(seed);
    calls += made;
    wrong.extend(errors);
    let (made, errors) = simulate_concurrent_steers(seed);
    calls += made;
    wrong.extend(errors);
    (calls, wrong)
}
