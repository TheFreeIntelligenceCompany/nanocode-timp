use super::*;

const CANCELLED: &str = "antigravity-cancelled-turn";
const NEXT: &str = "antigravity-next-turn";

#[derive(Default)]
struct CancelWire {
    calls: AtomicU64,
    holding: Signal,
}

struct CancelSender(Arc<CancelWire>);

impl nanocode_http::layer::Sender for CancelSender {
    fn send(
        &self,
        _request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let parts = match self.0.calls.fetch_add(1, Ordering::AcqRel) {
                0 => vec![json!({"functionCall": {"name": HOLD, "args": {}}})],
                _ => vec![json!({"text": DONE})],
            };
            Ok(model_response(parts, true))
        })
    }
}

struct Hang(Arc<CancelWire>);

impl nanocode::FunctionHandler for Hang {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            self.0.holding.fire();
            loop {
                nanocode_platform::sleep(POLL).await;
            }
        })
    }
}

async fn run(wire: Arc<CancelWire>, media: &Media, store: Store) -> Result<(), String> {
    let (session, _facts) = media.open(store).await?;
    let builder = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(Hang(Arc::clone(&wire))),
        ));
    let tools = builder
        .build()
        .map_err(|error| error.to_string())?;
    let runtime = runtime(
        Arc::new(CancelSender(Arc::clone(&wire))),
        session,
        _facts,
        tools,
        true,
    )?;
    let (agent, events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id(CANCELLED))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    wire.holding.wait().await;
    turn.cancel()
        .await
        .map_err(|error| format!("cancel: {error}"))?;
    match turn.result().await {
        Err(nanocode::NanocodeError::TurnCancelled) => {}
        Err(error) => {
            return Err(format!(
                "antigravity_cancel_mid_tool: the turn ended with {error:?}, not cancelled"
            ));
        }
        Ok(done) => {
            return Err(format!(
                "antigravity_cancel_mid_tool: the cancelled turn finished with {:?}",
                done.final_message
            ));
        }
    }
    let next = agent
        .prompt(PromptRequest::new(PROMPT).request_id(NEXT))
        .await
        .map_err(|error| format!("antigravity_cancel_mid_tool: the next turn: {error}"))?
        .result()
        .await
        .map_err(|error| format!("antigravity_cancel_mid_tool: the next turn: {error}"))?;
    if next.final_message != DONE {
        return Err(format!(
            "antigravity_cancel_mid_tool: the next turn ended with {:?}",
            next.final_message
        ));
    }
    Ok(())
}

async fn run_resumed_first(
    wire: Arc<CancelWire>,
    media: &Media,
    store: Store,
) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(Hang(Arc::clone(&wire))),
        ))
        .build()
        .map_err(|error| error.to_string())?;
    let rt = runtime(
        Arc::new(CancelSender(Arc::clone(&wire))),
        session,
        facts,
        tools,
        true,
    )?;
    let (agent, events) = rt
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open first: {error}"))?;
    drop(events);
    let _turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id(CANCELLED))
        .await
        .map_err(|error| format!("admit first: {error}"))?;
    wire.holding.wait().await;
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown first: {error}"))
}

async fn run_resumed_second(
    wire: Arc<CancelWire>,
    media: &Media,
    store: Store,
) -> Result<(), String> {
    let (session, facts) = media.open(store).await?;
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            HOLD,
            "Run a simulated step",
            json!({"type": "object", "properties": {}}),
            Arc::new(Hang(Arc::clone(&wire))),
        ))
        .build()
        .map_err(|error| error.to_string())?;
    let rt = runtime(
        Arc::new(CancelSender(Arc::clone(&wire))),
        session,
        facts,
        tools,
        true,
    )?;
    let (agent, events) = rt
        .open_session(SESSION)
        .await
        .map_err(|error| format!("open second: {error}"))?;
    drop(events);
    agent.leave_interrupted_turns_to_host();
    let calls_before = wire.calls.load(Ordering::Acquire);
    let prompt = rt
        .durable_prompt(&agent, CANCELLED)
        .await
        .map_err(|error| format!("durable prompt: {error}"))?
        .ok_or("resumed cancelled prompt missing")?;
    let turn = agent
        .prompt(
            PromptRequest::new(prompt)
                .request_id(CANCELLED)
                .cancel_on_admission(),
        )
        .await
        .map_err(|error| format!("admit cancelled resume: {error}"))?;
    match turn.result().await {
        Err(nanocode::NanocodeError::TurnCancelled) => {}
        Err(error) => {
            return Err(format!(
                "antigravity_cancel_admission_skips_attempt: resumed cancel ended with {error:?}"
            ));
        }
        Ok(done) => {
            return Err(format!(
                "antigravity_cancel_admission_skips_attempt: resumed cancel finished with {:?}",
                done.final_message
            ));
        }
    }
    let calls_after = wire.calls.load(Ordering::Acquire);
    if calls_after != calls_before {
        return Err(format!(
            "antigravity_cancel_admission_skips_attempt: cancelled resume made {} model calls",
            calls_after - calls_before
        ));
    }
    let pending = rt
        .pending_turns(SESSION)
        .await
        .map_err(|error| format!("pending_turns: {error}"))?;
    if !pending.is_empty() {
        return Err(format!(
            "antigravity_cancel_admission_skips_attempt: cancelled turn remained pending: {pending:?}"
        ));
    }
    let next = agent
        .prompt(PromptRequest::new(PROMPT).request_id(NEXT))
        .await
        .map_err(|error| format!("next turn after resumed cancel: {error}"))?
        .result()
        .await
        .map_err(|error| format!("next turn after resumed cancel: {error}"))?;
    if next.final_message != DONE {
        return Err(format!(
            "antigravity_cancel_admission_skips_attempt: next turn ended with {:?}",
            next.final_message
        ));
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown second: {error}"))
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let mut calls = 0;
    let mut wrong = Vec::new();
    for store in [Store::Kv, Store::GateLog] {
        let clock = Clock::new();
        crate::host::enter(seed, &clock);
        let media = media(seed, &clock);
        let wire = Arc::new(CancelWire::default());
        let (ended, result) = epoch(
            seed,
            &clock,
            &format!("antigravity cancel {store:?}"),
            run(Arc::clone(&wire), &media, store),
        );
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => wrong.push(format!("{store:?}: {error}")),
            (ended, _) => wrong.push(format!(
                "{store:?}: the cancel ended {ended:?} without a result"
            )),
        }
        calls += wire.calls.load(Ordering::Acquire);
    }
    for store in [Store::Kv, Store::GateLog] {
        let clock = Clock::new();
        crate::host::enter(seed, &clock);
        let media = media(seed, &clock);
        let wire = Arc::new(CancelWire::default());
        let (ended, result) = epoch(
            seed,
            &clock,
            &format!("antigravity resumed cancel first {store:?}"),
            run_resumed_first(Arc::clone(&wire), &media, store),
        );
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => {
                wrong.push(format!("{store:?} resumed cancel first: {error}"));
                calls += wire.calls.load(Ordering::Acquire);
                continue;
            }
            (ended, _) => {
                wrong.push(format!(
                    "{store:?} resumed cancel first ended {ended:?} without a result"
                ));
                calls += wire.calls.load(Ordering::Acquire);
                continue;
            }
        }
        let (ended, result) = epoch(
            seed,
            &clock,
            &format!("antigravity resumed cancel second {store:?}"),
            run_resumed_second(Arc::clone(&wire), &media, store),
        );
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {}
            (Ended::Finished, Some(Err(error))) => wrong.push(format!("{store:?}: {error}")),
            (ended, _) => wrong.push(format!(
                "{store:?}: the resumed cancel ended {ended:?} without a result"
            )),
        }
        calls += wire.calls.load(Ordering::Acquire);
    }
    (calls, wrong)
}
