use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_sync::Atom;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended},
    rng::Rng,
    steercarry::{epoch, event_stream},
    sqlstore::SimSql,
};

const SESSION_RECOVER: &str = "0190f5a2-7c1e-7000-8000-0000007a4101";
const SESSION_EXHAUST: &str = "0190f5a2-7c1e-7000-8000-0000007a4102";
const TOOL: &str = "probe";
const CLAUDE_MODEL: &str = "claude-opus-5-5";
const BASE_URL: &str = "http://model.sim/v1";
const THINKING_MARK: &str = "TRUNCATED_THINKING_PAYLOAD_128K";
const REASONING_NUDGE: &str = "Output token limit hit while you were still reasoning";

struct Wire {
    cuts: u64,
    exhaust: bool,
    calls: AtomicU64,
    bodies: Atom<Vec<String>>,
}

struct Probe;

impl nanocode::FunctionHandler for Probe {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move { Ok(Value::String("probe ok".to_owned())) })
    }
}

struct ClaudeWire(Arc<Wire>);

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let body = request.body.clone();
            self.0.bodies.update(|bodies| bodies.push(body.clone()));
            drop(request);
            let sse = if number == 1 {
                tool_response(number)
            } else if body.contains(THINKING_MARK) {
                refusal_response(number)
            } else if self.0.exhaust || number <= 1 + self.0.cuts {
                thinking_max_tokens_response(number)
            } else {
                crate::server::events(
                    CLAUDE_MODEL,
                    &format!("mt{number}"),
                    &json!({"type": "text", "text": ""}),
                    Some(json!({"type": "text_delta", "text": "recovered"})),
                    "end_turn",
                )
            };
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn sse_pack(events: Vec<(&str, Value)>) -> String {
    events
        .into_iter()
        .map(|(name, event)| format!("event: {name}\ndata: {event}\n\n"))
        .collect()
}

fn tool_response(number: u64) -> String {
    sse_pack(vec![
        (
            "message_start",
            json!({"type":"message_start","message":{"id":format!("msg_mt{number}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":100,"output_tokens":0}}}),
        ),
        (
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":format!("toolu_mt{number}"),"name":TOOL,"input":{}}}),
        ),
        (
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        ),
        (
            "content_block_stop",
            json!({"type":"content_block_stop","index":0}),
        ),
        (
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":20}}),
        ),
        ("message_stop", json!({"type":"message_stop"})),
    ])
}

fn thinking_max_tokens_response(number: u64) -> String {
    sse_pack(vec![
        (
            "message_start",
            json!({"type":"message_start","message":{"id":format!("msg_mt{number}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":200,"output_tokens":0}}}),
        ),
        (
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        ),
        (
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":format!("{THINKING_MARK}_{number}")}}),
        ),
        (
            "content_block_stop",
            json!({"type":"content_block_stop","index":0}),
        ),
        (
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_sequence":null},"usage":{"output_tokens":128000}}),
        ),
        ("message_stop", json!({"type":"message_stop"})),
    ])
}

fn refusal_response(number: u64) -> String {
    sse_pack(vec![
        (
            "message_start",
            json!({"type":"message_start","message":{"id":format!("msg_mt{number}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":128200,"output_tokens":0}}}),
        ),
        (
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null},"usage":{"output_tokens":0}}),
        ),
        ("message_stop", json!({"type":"message_stop"})),
    ])
}

fn runtime(wire: &Arc<Wire>, kv: SimSql) -> Result<Nanocode, String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Return probe status",
            json!({"type": "object", "properties": {}}),
            Arc::new(Probe),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let client = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(ClaudeWire(Arc::clone(wire)));
    let store = nanocode::session_store(kv.store())
        .map_err(|error| format!("session store: {error}"))?;
    Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Max)
        .workspace(std::env::temp_dir())
        .durability(store)
        .claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| true))
        .build()
        .map_err(|error| format!("runtime: {error}"))
}

async fn run_turn(wire: &Arc<Wire>, kv: SimSql, session: &str) -> Result<String, String> {
    let nanocode = runtime(wire, kv)?;
    let (agent, _events) = nanocode
        .spawn()
        .session_id(session)
        .backend::<nanocode::Claude>()
        .model(nanocode::ClaudeModel::Opus55)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let turn = agent
        .prompt(PromptRequest::new("solve the task").request_id("turn-mt"))
        .await
        .map_err(|error| format!("turn: {error}"))?;
    turn.result()
        .await
        .map(|reply| reply.final_message)
        .map_err(|error| error.to_string())
}

fn check_requests(bodies: &[String]) -> Vec<String> {
    let mut wrong = Vec::new();
    for (index, body) in bodies.iter().enumerate() {
        let parsed: Value = match serde_json::from_str(body) {
            Ok(parsed) => parsed,
            Err(error) => {
                wrong.push(format!("request {index} invalid json: {error}"));
                continue;
            }
        };
        let Some(messages) = parsed.get("messages").and_then(Value::as_array) else {
            wrong.push(format!("request {index} missing messages"));
            continue;
        };
        if body.contains(THINKING_MARK) {
            wrong.push(format!("request {index} replayed truncated thinking block"));
        }
        let mut previous_role: Option<&str> = None;
        for (position, message) in messages.iter().enumerate() {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            if previous_role == Some(role) {
                wrong.push(format!(
                    "request {index} has adjacent {role} messages at {position}"
                ));
            }
            previous_role = Some(role);
            if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                if blocks.is_empty() {
                    wrong.push(format!(
                        "request {index} has empty {role} message at {position}"
                    ));
                }
                for block in blocks {
                    let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "thinking" | "redacted_thinking") {
                        wrong.push(format!(
                            "request {index} kept {kind} block at message {position}"
                        ));
                    }
                }
            }
        }
        if index >= 2 && !body.contains(REASONING_NUDGE) {
            wrong.push(format!(
                "continuation request {index} missing reasoning-cut nudge"
            ));
        }
    }
    wrong
}

fn clean_kv(seed: u64, clock: &Arc<Clock>) -> SimSql {
    SimSql::open(seed, clock)
}

pub fn check(seed: u64, clock: &Arc<Clock>) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "max_tokens_thinking");
    let cuts = 1 + rng.pick(3) as u64;
    let recover = Arc::new(Wire {
        cuts,
        exhaust: false,
        calls: AtomicU64::new(0),
        bodies: Atom::new(Vec::new()),
    });
    let label = format!("max_tokens_thinking cuts={cuts}");
    let (ended, result) = epoch(
        seed,
        clock,
        &label,
        run_turn(&recover, clean_kv(seed, clock), SESSION_RECOVER),
    );
    let mut wrong = Vec::new();
    match (ended, result) {
        (Ended::Finished, Some(Ok(reply))) => {
            if reply != "recovered" {
                wrong.push(format!("recover reply was {reply:?}, not \"recovered\""));
            }
        }
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(format!("recover turn failed: {error}"));
        }
        (ended, _) => {
            wrong.push(format!("recover turn ended {ended:?} without a result"));
        }
    }
    let recover_calls = recover.calls.load(Ordering::Acquire);
    let expected_recover = 2 + cuts;
    if recover_calls != expected_recover {
        wrong.push(format!(
            "recover made {recover_calls} model calls, not {expected_recover}"
        ));
    }
    wrong.extend(check_requests(&recover.bodies.get()));

    let exhaust = Arc::new(Wire {
        cuts: 0,
        exhaust: true,
        calls: AtomicU64::new(0),
        bodies: Atom::new(Vec::new()),
    });
    let (ended, result) = epoch(
        seed.wrapping_add(1),
        clock,
        "max_tokens_thinking exhaust",
        run_turn(
            &exhaust,
            clean_kv(seed.wrapping_add(1), clock),
            SESSION_EXHAUST,
        ),
    );
    match (ended, result) {
        (Ended::Finished, Some(Err(error))) => {
            if !error.contains("output token limit exhausted after 3 continuations") {
                wrong.push(format!(
                    "exhaust turn error was {error:?}, not output token limit exhausted"
                ));
            }
        }
        (Ended::Finished, Some(Ok(reply))) => {
            wrong.push(format!(
                "exhaust turn unexpectedly succeeded with {reply:?}"
            ));
        }
        (ended, _) => {
            wrong.push(format!("exhaust turn ended {ended:?} without a result"));
        }
    }
    let exhaust_calls = exhaust.calls.load(Ordering::Acquire);
    if exhaust_calls != 5 {
        wrong.push(format!("exhaust made {exhaust_calls} model calls, not 5"));
    }
    wrong.extend(check_requests(&exhaust.bodies.get()));

    if wrong.is_empty() {
        Ok(recover_calls + exhaust_calls)
    } else {
        Err(format!("{label}: {}", wrong.join("; ")))
    }
}
