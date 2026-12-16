use std::sync::{Arc, atomic::Ordering};

use nanocode::{
    Agent, Nanocode, Thinking, Tools, antigravity::GoogleBuilder, durability::SessionStore,
    http::Response,
};
use nanocode_gates::GateEffects;
use nanocode_tool_host::effects::EffectGate;
use serde_json::{Value, json};

use super::{DONE, Shared, TOOL, summary};

pub(super) const MODEL: &str = "gemini-4-neon";
const TIME: &str = "The current local time is: ";
const EXECUTION: &str = "\"last_execution_id\":\"";

const COMPACTING: &str = "Write a continuation summary";
const SUMMARY: &str = "<CONTEXT_SUMMARY>";
const FILLED: u64 = 1 << 40;

fn own(body: &Value, turn: u64) -> u64 {
    body["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|content| content["parts"].as_array())
        .flatten()
        .filter_map(|part| part.get("functionCall"))
        .filter(|call| call["args"]["turn"].as_u64() == Some(turn))
        .count() as u64
}

fn served(text: String) -> Response {
    Response::new(
        nanocode_http::types::StatusCode::OK,
        crate::memory::event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(text.into_bytes()) },
        )),
    )
}

fn chunk(part: &Value, prompt_tokens: u64) -> String {
    let chunk = json!({
        "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": prompt_tokens, "candidatesTokenCount": 1, "totalTokenCount": prompt_tokens + 1},
        "modelVersion": MODEL,
    });
    format!("data: {chunk}\n\n")
}

pub(super) fn unsummarized(body: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    if let Some(contents) = value["contents"].as_array_mut() {
        contents.retain(|content| !content.to_string().contains(SUMMARY));
    }
    value.to_string()
}

struct Wire(Arc<Shared>);

impl nanocode::http::Sender for Wire {
    fn send(
        &self,
        request: nanocode::http::Request,
    ) -> nanocode::http::BoxFuture<'_, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let text = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let body: Value = serde_json::from_str(&text).expect("Gemini sends a JSON request");
            let shared = &self.0;
            let turn = shared.turn.load(Ordering::Acquire);
            if text.contains(COMPACTING) {
                shared.compactions.fetch_add(1, Ordering::AcqRel);
                return Ok(served(chunk(&json!({"text": summary(turn)}), 1)));
            }
            let answered = match shared.compact {
                Some((at, round)) if at == turn && text.contains(&summary(turn)) => {
                    own(&body, turn) + round + 1
                }
                _ => own(&body, turn),
            };
            shared
                .bodies
                .update(|bodies| bodies.push((turn, answered, text.clone())));
            let part = if answered < shared.rounds_of(turn) {
                json!({"functionCall": {"name": TOOL, "args": {"turn": turn, "round": answered}}})
            } else {
                json!({"text": DONE})
            };
            let filled = shared.compact == Some((turn, answered));
            Ok(served(chunk(&part, if filled { FILLED } else { 1 })))
        })
    }
}

struct Act(Arc<Shared>);

impl nanocode::FunctionHandler for Act {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let receipt = context.effect_key();
        Box::pin(async move {
            let shared = &self.0;
            let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
            let key = (field("turn"), field("round"));
            let text = format!("ran {}.{}", key.0, key.1);
            shared
                .runs
                .update(|runs| *runs.entry(key).or_default() += 1);
            shared.ran.fetch_add(1, Ordering::AcqRel);
            if let Some(receipt) = receipt {
                shared.receipts.update(|receipts| {
                    receipts.insert(receipt, text.clone());
                });
            }
            Ok(Value::String(text))
        })
    }
}

fn tools(shared: &Arc<Shared>, gate: Option<Arc<GateEffects>>) -> Result<Tools, String> {
    let builder = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "act on the world",
            json!({"type": "object"}),
            Arc::new(Act(Arc::clone(shared))),
        ));
    match gate {
        Some(gate) => builder.effect_gate(gate as Arc<dyn EffectGate>),
        None => builder,
    }
    .build()
    .map_err(|error| format!("tools: {error}"))
}

pub(super) async fn agent(
    shared: &Arc<Shared>,
    store: SessionStore,
    gate: Option<Arc<GateEffects>>,
    session: &str,
) -> Result<(Agent, Nanocode), String> {
    let runtime = Nanocode::builder()
        .tools(tools(shared, gate)?)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store)
        .google(
            nanocode::antigravity::AntigravityHarness::new()
                .direct_tools_for(|_| true)
                .endpoint(nanocode::antigravity::Endpoint {
                    base_url: "http://model.sim".to_owned(),
                    auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
                    user_agent: "sim".to_owned(),
                    route: nanocode::antigravity::Route::GeminiApi,
                    notice: None,
                })
                .sender(Arc::new(Wire(Arc::clone(shared))))
                .app_data(std::env::temp_dir().join("nanocode-sim-write-set-runtime")),
        )
        .for_backend::<crate::antigravitydurable::Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .session_id(session)
        .build()
        .await
        .map_err(|error| format!("spawn: {error}"))?;
    drop(events);
    Ok((agent, runtime))
}

pub(super) fn contents(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .map(|body| json!({"contents": body["contents"]}).to_string())
        .unwrap_or_default()
}

pub(super) fn refolded(contents: &[u8]) -> Vec<u8> {
    serde_json::from_slice::<Value>(contents)
        .map(|contents| json!({"contents": contents}).to_string())
        .unwrap_or_default()
        .into_bytes()
}

pub(crate) fn untimed(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let found = [TIME, EXECUTION]
            .into_iter()
            .filter_map(|mark| rest.find(mark).map(|at| (at, mark)))
            .min();
        let Some((at, mark)) = found else {
            break;
        };
        let start = at + mark.len();
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find(['.', '"'])
            .map_or(rest.len(), |end| start + end);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

pub(super) fn ends_in_round(request: &[u8]) -> bool {
    serde_json::from_slice::<Value>(request).is_ok_and(|body| {
        body["contents"]
            .as_array()
            .and_then(|contents| contents.last())
            .and_then(|last| last["parts"].as_array())
            .is_some_and(|parts| {
                !parts.is_empty()
                    && parts
                        .iter()
                        .all(|part| part.get("functionResponse").is_some())
            })
    })
}

pub(super) fn ends_in_calls(request: &[u8]) -> bool {
    serde_json::from_slice::<Value>(request).is_ok_and(|body| {
        body["contents"]
            .as_array()
            .and_then(|contents| contents.last())
            .and_then(|last| last["parts"].as_array())
            .is_some_and(|parts| parts.iter().any(|part| part.get("functionCall").is_some()))
    })
}
