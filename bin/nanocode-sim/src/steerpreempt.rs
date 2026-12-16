use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{Nanocode, PromptRequest, Thinking, Tools, backend::Prompt};
use nanocode_sync::Atom;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended},
    rng::Rng,
    steercarry::{epoch, event_stream},
    sqlstore::SimSql,
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000005ee7c0";
const TOOL: &str = "hold";
const EXEC: &str = "exec";
const BASE_URL: &str = "http://model.sim/v1";
const REQUEST: &str = "turn-preempt";
const STEER_ID: &str = "steer-preempt";
const STEER_TEXT: &str = "PREEMPTMARK use the second ledger";
const STEER_MARK: &str = "PREEMPTMARK";
const HELD: &str = "HELDMARK";
const CALL_ID: &str = "call_preempt1";
const YIELD_AFTER: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    Sampling,
    Tools,
}

struct Wire {
    arrival: Arrival,
    hold: Duration,
    clock: Arc<Clock>,
    calls: AtomicU64,
    sampling: AtomicBool,
    steered: AtomicBool,
    entered: Atom<Option<u64>>,
    bodies: Atom<Vec<(u64, String)>>,
}

struct Hold(Arc<Wire>);

impl nanocode::FunctionHandler for Hold {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let now = self.0.clock.now_ns();
            self.0.entered.update(|entered| *entered = Some(now));
            nanocode_platform::sleep(self.0.hold).await;
            Ok(Value::String(HELD.to_owned()))
        })
    }
}

struct CodexWire(Arc<Wire>);

impl nanocode::http::Layer for CodexWire {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            drop(request);
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let now = self.0.clock.now_ns();
            self.0
                .bodies
                .update(|bodies| bodies.push((now, body.clone())));
            if number == 1 && self.0.arrival == Arrival::Sampling {
                self.0.sampling.store(true, Ordering::Release);
                while !self.0.steered.load(Ordering::Acquire) {
                    nanocode_platform::sleep(POLL).await;
                }
            }
            let id = format!("resp_preempt{number}");
            let item = if number == 1 {
                json!({
                    "type": "custom_tool_call",
                    "id": format!("ctc_preempt{number}"),
                    "call_id": CALL_ID,
                    "name": EXEC,
                    "input": format!(
                        "// @exec: {{\"yield_time_ms\": {}}}\nconst held = await tools.{TOOL}({{}});\ntext(JSON.stringify(held));",
                        YIELD_AFTER.as_millis()
                    ),
                })
            } else {
                json!({
                    "type": "message",
                    "id": format!("msg_preempt{number}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                })
            };
            let sse: String = [
                json!({"type": "response.created", "response": {"id": id}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ]
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            })
            .collect();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn runtime(wire: &Arc<Wire>, kv: SimSql) -> Result<Nanocode, String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Wait until the hold ends",
            json!({"type": "object", "properties": {}}),
            Arc::new(Hold(Arc::clone(wire))),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(BASE_URL)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexWire(Arc::clone(wire)))
        .model(nanocode::codex::Model::Luna)
        .build()
        .map_err(|error| format!("openai client: {error}"))?;
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store)
        .openai(nanocode::CodexHarness::new(openai).direct_tools_for(|_| false))
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

async fn turn(wire: &Arc<Wire>, kv: SimSql, delay: Duration) -> Result<(), String> {
    let runtime = runtime(wire, kv)?;
    let (agent, events) = runtime
        .spawn()
        .session_id(SESSION)
        .backend::<nanocode::Codex>()
        .model(nanocode::codex::Model::Luna)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let turn = agent
        .prompt(PromptRequest::new("PREEMPTTURN check both ledgers").request_id(REQUEST))
        .await
        .map_err(|error| format!("turn: {error}"))?;
    match wire.arrival {
        Arrival::Sampling => {
            while !wire.sampling.load(Ordering::Acquire) {
                nanocode_platform::sleep(POLL).await;
            }
        }
        Arrival::Tools => {
            while wire.entered.get().is_none() {
                nanocode_platform::sleep(POLL).await;
            }
            nanocode_platform::sleep(delay).await;
        }
    }
    turn.steer_with_id(STEER_ID.to_owned(), Prompt::new(STEER_TEXT))
        .await
        .map_err(|error| format!("steer: {error}"))?;
    wire.steered.store(true, Ordering::Release);
    turn.result()
        .await
        .map_err(|error| format!("turn result: {error}"))?;
    Ok(())
}

fn judged(wire: &Wire) -> Vec<String> {
    let bodies = wire.bodies.get();
    let mut wrong = Vec::new();
    if bodies.len() != 2 {
        wrong.push(format!("{} model requests, not 2", bodies.len()));
        return wrong;
    }
    if bodies[0].1.contains(STEER_MARK) {
        wrong.push("the first model request held the steer".to_owned());
    }
    let (at, body) = &bodies[1];
    if body.matches(STEER_MARK).count() != 1 {
        wrong.push("the second model request did not hold the steer once".to_owned());
    }
    match (body.find(CALL_ID), body.find(STEER_MARK)) {
        (Some(output), Some(steer)) if output < steer => {}
        (output, steer) => wrong.push(format!(
            "the steer at {steer:?} does not follow the cell's output at {output:?}"
        )),
    }
    let held = body.contains(HELD);
    match wire.arrival {
        Arrival::Sampling if !held => wrong.push(
            "a steer accepted while the model sampled cut the next cell short before it finished or yielded"
                .to_owned(),
        ),
        Arrival::Tools if held => wrong.push(
            "a steer accepted while the cell ran waited for the cell to finish".to_owned(),
        ),
        Arrival::Tools => {
            let entered = wire.entered.get().unwrap_or_default();
            let bound = u64::try_from(YIELD_AFTER.as_nanos()).unwrap_or(u64::MAX);
            if at.saturating_sub(entered) >= bound {
                wrong.push(format!(
                    "a steer accepted while the cell ran reached the model {} ms after the nested call started, not before the cell's yield",
                    at.saturating_sub(entered) / 1_000_000
                ));
            }
        }
        Arrival::Sampling => {}
    }
    wrong
}

fn case(seed: u64, clock: &Arc<Clock>, arrival: Arrival) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, &format!("steer_preempt {arrival:?}"));
    let yield_ms = u64::try_from(YIELD_AFTER.as_millis()).unwrap_or(u64::MAX);
    let hold = match arrival {
        Arrival::Sampling => Duration::from_millis(rng.range(1, yield_ms)),
        Arrival::Tools => Duration::from_millis(rng.range(yield_ms * 2, yield_ms * 4)),
    };
    let delay = Duration::from_millis(rng.below(yield_ms / 2));
    let wire = Arc::new(Wire {
        arrival,
        hold,
        clock: Arc::clone(clock),
        calls: AtomicU64::new(0),
        sampling: AtomicBool::new(false),
        steered: AtomicBool::new(false),
        entered: Atom::new(None),
        bodies: Atom::new(Vec::new()),
    });
    let kv = SimSql::open(seed, clock);
    let label = format!(
        "steer_preempt {arrival:?} hold={}ms delay={}ms",
        hold.as_millis(),
        delay.as_millis()
    );
    match epoch(seed, clock, &label, turn(&wire, kv, delay)) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: ended {ended:?} without a result")),
    }
    let wrong = judged(&wire);
    if wrong.is_empty() {
        Ok(wire.calls.load(Ordering::Acquire))
    } else {
        Err(format!("{label}: {}", wrong.join("; ")))
    }
}

pub fn check(seed: u64, clock: &Arc<Clock>) -> Result<u64, String> {
    let mut calls = 0;
    for arrival in [Arrival::Sampling, Arrival::Tools] {
        calls += case(seed, clock, arrival)?;
    }
    Ok(calls)
}
