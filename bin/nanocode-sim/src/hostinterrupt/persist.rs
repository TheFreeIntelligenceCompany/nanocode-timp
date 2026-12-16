use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    codex::transport::host::{
        ConnectedHost, HostConnectRequest, HostError, HostFuture, HostHttpResponse, HostTransport,
        send_http,
    },
    http::{BoxFuture, Error, Request, Response, Sender},
};

use super::{BASE_URL, Reply, codex_events, identified::codex_exec};
use crate::{
    executor::{Clock, Ended},
    steercarry::{epoch, event_stream},
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000057a3";
const PROMPT: &str = "PERSIST explain where the value comes from";
const ANSWERED: &str = "The value comes from the lookup table. I did not change any files.";
const UNWORKED: &str = "There is no new request to address.";
const REVISED: &str = "The value comes from the lookup table, read again after the notice.";
const NUDGE: &str = "<persistence>";
const RESULT: &str = "call_output";
const CHECK: &str = "text(\"checked\");";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FollowUp {
    Unworked,
    Worked,
}

pub(super) const FOLLOW_UPS: [FollowUp; 2] = [FollowUp::Unworked, FollowUp::Worked];

impl FollowUp {
    const fn expected(self) -> &'static str {
        match self {
            Self::Unworked => ANSWERED,
            Self::Worked => REVISED,
        }
    }
}

struct Model {
    follow_up: FollowUp,
    calls: AtomicU64,
}

impl Model {
    fn reply(&self, body: &str) -> Reply {
        match (body.contains(NUDGE), self.follow_up, body.contains(RESULT)) {
            (false, _, _) => Reply::Text(ANSWERED),
            (true, FollowUp::Unworked, _) => Reply::Text(UNWORKED),
            (true, FollowUp::Worked, false) => {
                Reply::Tool("exec", serde_json::json!({"code": CHECK}))
            }
            (true, FollowUp::Worked, true) => Reply::Text(REVISED),
        }
    }
}

#[derive(Clone)]
struct Wire(Arc<Model>);

impl Sender for Wire {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, Error>> {
        Box::pin(async move {
            nanocode_platform::sleep(Duration::from_millis(10)).await;
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let number = usize::try_from(number).unwrap_or(usize::MAX);
            let body = match self.0.reply(&body) {
                Reply::Tool(_, input) => {
                    codex_exec(number, input["code"].as_str().unwrap_or_default())
                }
                reply => codex_events(number, &reply),
            };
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

impl HostTransport for Wire {
    fn connect<'a>(
        &'a self,
        _request: HostConnectRequest<'a>,
    ) -> HostFuture<'a, Result<ConnectedHost, HostError>> {
        Box::pin(async { Err(HostError::new("the simulated host serves HTTPS only")) })
    }

    fn http<'a>(
        &'a self,
        request: HostConnectRequest<'a>,
        body: &'a str,
    ) -> HostFuture<'a, Result<HostHttpResponse, HostError>> {
        Box::pin(send_http(self, request, body))
    }

    fn sleep<'a>(&'a self, _session_id: &'a str, duration: Duration) -> HostFuture<'a, ()> {
        Box::pin(nanocode_platform::sleep(duration))
    }
}

/// Gatelog variant: the same persistence-reply test with a gatelog-backed runtime.
pub(super) fn simulate_case(seed: u64, follow_up: FollowUp) -> (Vec<String>, u64) {
    use std::sync::Arc;
    use nanocode::{Nanocode, PromptRequest, Thinking, Tools};
    use nanocode_gatelog::{Codec, MemoryGates};
    use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
    use nanocode_turnlog::EffectClass;

    struct GateEffects;
    impl nanocode_gates::Tools for GateEffects {
        fn effect(&self, _tool: &str) -> EffectClass {
            EffectClass::External
        }
    }

    async fn gate_answered(wire: &Wire) -> Result<String, String> {
        let gates = Arc::new(MemoryGates::new());
        let facts = Arc::new(
            GateFacts::new(GateConfig {
                store: Arc::clone(&gates) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: Default::default(),
                    seen: Window::Turns(8),
                    thinking: nanocode_gatelog::ThinkingRetention::Session,
                },
                extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
                    "exec".to_owned(),
                ])),
                tools: Arc::new(GateEffects),
                workspace: None,
            })
            .pin_model_boundaries(),
        );
        let tools = Tools::builder()
            .without_defaults()
            .build()
            .map_err(|error| format!("tools: {error}"))?;
        let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
            .api_base_url(BASE_URL)
            .transport(nanocode::codex::transport::ResponsesTransport::Https)
            .host_transport(wire.clone())
            .model(nanocode::codex::Model::Luna)
            .build()
            .map_err(|error| format!("openai client: {error}"))?;
        let runtime = Nanocode::builder()
            .tools(tools)
            .runner_management(false)
            .thinking(Thinking::Low)
            .workspace(std::env::temp_dir())
            .gates(facts)
            .openai(nanocode::CodexHarness::new(openai).headless(true))
            .build()
            .map_err(|error| format!("runtime build: {error}"))?;
        let (root, _events) = runtime
            .spawn()
            .session_id(SESSION)
            .build()
            .await
            .map_err(|error| format!("root: {error}"))?;
        let result = root
            .prompt(PromptRequest::new(PROMPT))
            .await
            .map_err(|error| format!("turn: {error}"))?
            .result()
            .await
            .map_err(|error| format!("turn result: {error}"));
        root.shutdown()
            .await
            .map_err(|error| format!("root shutdown: {error}"))?;
        runtime
            .shutdown()
            .await
            .map_err(|error| format!("runtime shutdown: {error}"))?;
        Ok(result?.final_message)
    }

    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let wire = Wire(Arc::new(Model {
        follow_up,
        calls: AtomicU64::new(0),
    }));
    let (ended, result) = epoch(
        seed,
        &clock,
        &format!("host_interrupt persistence gatelog {follow_up:?}"),
        gate_answered(&wire),
    );
    let calls = wire.0.calls.load(Ordering::Acquire);
    let wrong = match (ended, result) {
        (Ended::Finished, Some(Ok(message))) if message == follow_up.expected() => Vec::new(),
        (Ended::Finished, Some(Ok(message))) => vec![format!(
            "the turn ended with {message:?} instead of {:?}",
            follow_up.expected()
        )],
        (Ended::Finished, Some(Err(error))) => vec![error],
        (ended, _) => vec![format!("ended {ended:?} without a result")],
    };
    (wrong, calls)
}
