use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    claude::transport::SenderTransport,
    http::{BoxFuture, Error, Request, Response, Sender},
};
use nanocode_gatelog::{Codec, MemoryGates};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_turnlog::EffectClass;

use super::{ANSWER, BASE_URL, Reply, claude_events};
use crate::{
    executor::{Clock, Ended},
    steercarry::{epoch, event_stream},
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000057a4";
const PROMPT: &str = "FENCED answer once";

#[derive(Clone)]
struct Wire(Arc<AtomicU64>);

impl Sender for Wire {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>> {
        Box::pin(async move {
            nanocode_platform::sleep(Duration::from_millis(10)).await;
            request.body.collect().await?;
            let number = self.0.fetch_add(1, Ordering::AcqRel) + 1;
            let number = usize::try_from(number).unwrap_or(usize::MAX);
            let body = claude_events(number, &Reply::Text(ANSWER));
            Ok(Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(body.into_bytes()) },
                )),
            ))
        })
    }
}

struct NoEffects;

impl nanocode_gates::Tools for NoEffects {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::External
    }
}

fn process(gates: &Arc<MemoryGates>, wire: &Wire) -> Result<Nanocode, String> {
    let facts = Arc::new(GateFacts::new(GateConfig {
        store: Arc::clone(gates) as SharedGates,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: Default::default(),
            seen: Window::Turns(8),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(NoEffects),
        workspace: None,
    }));
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let client = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(SenderTransport(wire.clone()));
    Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .gates(facts)
        .claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| false))
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

async fn answered(agent: &nanocode::Agent, request: &str) -> Result<(), String> {
    let turn = agent
        .prompt(PromptRequest::new(PROMPT).request_id(request))
        .await
        .map_err(|error| format!("{request}: {error}"))?;
    let result = turn
        .result()
        .await
        .map_err(|error| format!("{request} ended with: {error}"))?;
    if result.final_message != ANSWER {
        return Err(format!(
            "{request} answered {:?} instead of {ANSWER:?}",
            result.final_message
        ));
    }
    Ok(())
}

async fn reopened(gates: &Arc<MemoryGates>, wire: &Wire) -> Result<(), String> {
    let first = process(gates, wire)?;
    let (owner, _events) = first
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("spawn: {error}"))?;
    answered(&owner, "fenced-first").await?;
    let second = process(gates, wire)?;
    let (taker, _taken) = second
        .open_session(SESSION)
        .await
        .map_err(|error| format!("open on the second process: {error}"))?;
    answered(&taker, "fenced-taken").await?;
    taker
        .shutdown()
        .await
        .map_err(|error| format!("second shutdown: {error}"))?;
    second
        .shutdown()
        .await
        .map_err(|error| format!("second runtime shutdown: {error}"))?;
    drop(answered(&owner, "fenced-stale").await);
    drop(owner.shutdown().await);
    let (again, _events) = first
        .open_session(SESSION)
        .await
        .map_err(|error| format!("reopen after the other process left: {error}"))?;
    answered(&again, "fenced-reopened")
        .await
        .map_err(|error| format!("the session reopened after the other process left: {error}"))?;
    again
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    first
        .shutdown()
        .await
        .map_err(|error| format!("runtime shutdown: {error}"))
}

pub(super) fn simulate_case(seed: u64) -> (Vec<String>, u64) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let gates = Arc::new(MemoryGates::new());
    let wire = Wire(Arc::new(AtomicU64::new(0)));
    let run = epoch(
        seed,
        &clock,
        "host_interrupt fenced",
        reopened(&gates, &wire),
    );
    let wrong = match run {
        (Ended::Finished, Some(Ok(()))) => Vec::new(),
        (Ended::Finished, Some(Err(error))) => vec![error],
        (ended, _) => vec![format!("the fenced reopen ended {ended:?}")],
    };
    (wrong, wire.0.load(Ordering::Acquire))
}
