use std::sync::Arc;

use nanocode::antigravity::GoogleBuilder;
use serde_json::{Value, json};

use super::{Answers, Body, LIVE_DONE, LIVE_HOST, LIVE_TASK, LIVE_TASK_END, text_of};
use crate::writeset::real_runtime::gemini::untimed;

const STAMPS: [&str; 2] = ["Created At: ", "Completed At: "];

fn unstamped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let found = STAMPS
            .into_iter()
            .filter_map(|mark| rest.find(mark).map(|at| (at, mark)))
            .min();
        let Some((at, mark)) = found else {
            break;
        };
        let start = at + mark.len();
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find("\\n")
            .map_or(rest.len(), |end| start + end);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn masked(text: &str) -> String {
    unstamped(&untimed(text))
}

pub(super) const MODEL: &str = "gemini-4-neon";

fn task(contents: &[Value]) -> Option<u64> {
    contents
        .iter()
        .filter(|content| content["role"] == "user")
        .find_map(|content| {
            let text = text_of(&content["parts"]);
            let (_, after) = text.split_once(LIVE_TASK)?;
            let (id, _) = after.split_once(LIVE_TASK_END)?;
            id.parse().ok()
        })
}

fn answered(contents: &[Value]) -> bool {
    contents
        .last()
        .and_then(|last| last["parts"].as_array())
        .is_some_and(|parts| parts.iter().any(|part| part.get("functionResponse").is_some()))
}

fn served(status: nanocode_http::types::StatusCode, text: String) -> nanocode::http::Response {
    nanocode::http::Response::new(
        status,
        crate::memory::event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(text.into_bytes()) },
        )),
    )
}

pub(super) struct Wire(pub(super) Arc<Answers>);

impl nanocode::http::Sender for Wire {
    fn send(
        &self,
        request: nanocode::http::Request,
    ) -> nanocode::http::BoxFuture<'_, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let text = String::from_utf8_lossy(&request.body.collect().await?).into_owned();
            let body: Value = serde_json::from_str(&text).expect("Gemini sends a JSON request");
            let contents = body["contents"].as_array().cloned().unwrap_or_default();
            let Some(child) = task(&contents) else {
                let error = json!({"error": {"code": 400, "message": "a live child request names no task"}});
                return Ok(served(
                    nanocode_http::types::StatusCode::BAD_REQUEST,
                    error.to_string(),
                ));
            };
            let at = 1 + contents
                .iter()
                .filter(|content| content["role"] == "model")
                .count();
            let items: Vec<Value> = contents
                .iter()
                .map(|content| {
                    serde_json::from_str(&masked(&content.to_string()))
                        .unwrap_or_else(|_| content.clone())
                })
                .collect();
            self.0.bodies.update(|bodies| {
                bodies.push(Body {
                    child,
                    count: at,
                    messages: Value::Array(items.clone()).to_string(),
                    items: items.clone(),
                    minted: Vec::new(),
                    text: masked(&text),
                });
            });
            nanocode_platform::sleep(self.0.latency(child, at)).await;
            let part = if answered(&contents) {
                json!({"text": LIVE_DONE})
            } else {
                json!({"functionCall": {"name": nanocode_subagents::facts::SUBMIT, "args": {"output": format!("child {child} at {at}")}}})
            };
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
                "modelVersion": MODEL,
            });
            Ok(served(
                nanocode_http::types::StatusCode::OK,
                format!("data: {chunk}\n\n"),
            ))
        })
    }
}

pub(super) struct Host {
    pub(super) agent: nanocode::Agent,
    pub(super) handle: nanocode_agent_core::AgentHandle,
    pub(super) runtime: nanocode::Nanocode,
}

pub(super) async fn host(
    facts: &Arc<nanocode_gates::GateFacts>,
    answers: &Arc<Answers>,
    registry: &Arc<nanocode_subagents::Registry>,
) -> Result<Host, String> {
    let sessions = nanocode::session_store(nanocode_gates::GateStateStore::new(Arc::clone(facts)))
        .map_err(|error| format!("the Gemini host's store: {error}"))?;
    let slot = Arc::new(nanocode_sync::Slot::default());
    let kept = Arc::clone(&slot);
    let delegated = Arc::clone(registry);
    let runtime = nanocode::Nanocode::builder()
        .tools_factory(move |handle| {
            if handle.session_id() == LIVE_HOST {
                kept.put(handle.clone());
            }
            let direct = nanocode::Tools::builder()
                .without_defaults()
                .exposure(nanocode_tool_host::ToolExposure::DirectOnly)
                .build()?;
            nanocode_subagents::install_tools(direct, handle, Arc::clone(&delegated))
        })
        .without_subagents()
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .durability(sessions)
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
                .sender(Arc::new(Wire(Arc::clone(answers))))
                .app_data(std::env::temp_dir().join("nanocode-sim-write-set-subagents")),
        )
        .for_backend::<crate::antigravitydurable::Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("build the Gemini host: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .session_id(LIVE_HOST)
        .build()
        .await
        .map_err(|error| format!("open the Gemini host: {error}"))?;
    drop(events);
    let handle = slot
        .take()
        .ok_or("the Gemini host built no tools for its own session")?;
    Ok(Host {
        agent,
        handle,
        runtime,
    })
}

pub(super) fn called(uses: &[super::Called<'_>]) -> Value {
    json!({
        "call": 0,
        "parts": uses
            .iter()
            .map(|(id, tool, input)| json!({"functionCall": {"id": id, "name": tool, "args": input}}))
            .collect::<Vec<_>>(),
        "ids": uses.iter().map(|(id, _, _)| id.clone()).collect::<Vec<_>>(),
    })
}

pub(super) fn said(text: &str) -> Value {
    json!({"call": 0, "parts": [{"text": text}], "ids": []})
}
