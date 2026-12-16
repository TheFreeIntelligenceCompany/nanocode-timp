use super::*;
use nanocode_agent_core::events::AgentEventKind;

const CHILD: &str = "GEMINI_CHILD_TASK";
const OUTPUT: &str = "result from the Gemini child";
const SIDE: &str = "GEMINI_SIDE_QUESTION";
const CODEX_CHILD: &str = "CODEX_CHILD_TASK";
const CODEX_OUTPUT: &str = "result from the Codex child";
const FACTS_PARENT_SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000a6d20";
const FACTS_TURN: &str = "antigravity-facts-cross-family-turn";

#[derive(Default)]
struct DelegationWire {
    calls: AtomicU64,
    compacting: AtomicBool,
    compacted: AtomicU64,
    child: Atom<Option<String>>,
    wrong: Atom<Vec<String>>,
}

struct DelegationSender(Arc<DelegationWire>);

fn call(name: &str, args: Value) -> Value {
    json!({"functionCall": {"name": name, "args": args}})
}

impl DelegationSender {
    fn reply(
        &self,
        request: nanocode_http::layer::Request,
    ) -> Result<nanocode_http::layer::Response, String> {
        let body: Value =
            serde_json::from_slice(request.body.as_bytes().ok_or("a streamed request body")?)
                .map_err(|error| error.to_string())?;
        let streaming = !request.url.contains(":generateContent");
        let wire = &self.0;
        let parts = if wire.compacting.load(Ordering::Acquire) {
            wire.compacted.fetch_add(1, Ordering::AcqRel);
            wire.check_compaction();
            vec![
                json!({"text": "Compaction thought", "thought": true}),
                json!({"text": "Compaction summary"}),
            ]
        } else if !streaming {
            return Err("a session given its tools made a grounding request".to_owned());
        } else {
            let session = body["labels"]["cascade_id"]
                .as_str()
                .ok_or("request lacked a cascade ID")?;
            let declared = declared(&body);
            if declared != ["exec", "wait"] {
                return Err(format!(
                    "Code Mode antigravity declared top-level tools {declared:?}, expected [\"exec\", \"wait\"]"
                ));
            }
            let exec_description = declarations(&body)
                .find(|decl| decl["name"].as_str() == Some("exec"))
                .and_then(|decl| decl["description"].as_str())
                .unwrap_or_default();
            if !exec_description.contains("### `check_host`")
                || ["read_file", "run_command", "search_web", "schedule"]
                    .iter()
                    .any(|name| exec_description.contains(&format!("### `{name}`")))
            {
                return Err(
                    "a session given its tools did not offer exactly those in Code Mode".to_owned(),
                );
            }
            let contents = body["contents"]
                .as_array()
                .ok_or("request lacked contents")?;
            let first = contents
                .first()
                .ok_or("request had no contents")?
                .to_string();
            let last = contents
                .last()
                .ok_or("request had no contents")?
                .to_string();
            let side = last.contains(SIDE);
            wire.check(session, (!side).then_some(TURN));
            if side {
                vec![json!({"text": SIDE})]
            } else if first.contains(CHILD) {
                if session == SESSION {
                    return Err("the child used the parent session".to_owned());
                }
                if contents.len() == 1 {
                    wire.child.set(Some(session.to_owned()));
                    vec![call(
                        "exec",
                        json!({"code": format!(
                            "await tools.check_host({{}}); text(JSON.stringify(await tools.submit_result({{output: {OUTPUT:?}}})));"
                        )}),
                    )]
                } else {
                    vec![json!({"text": "Child finished"})]
                }
            } else if session != SESSION {
                return Err(format!("the parent used session {session:?}"));
            } else if contents.len() == 1 {
                vec![call(
                    "exec",
                    json!({"code": format!(
                        "const child = await tools.spawn_agent({{role: 'worker', task: {CHILD:?}, harness: null, model: null, thinking: null, reasoning_mode: null, output_contract: {{kind: 'string'}}}}); const waited = await tools.wait_agent({{agent_ids: [child.agent_id], timeout_ms: {}}}); text(JSON.stringify(waited.agents[0].status));",
                        crate::server::WAIT_AGENT_TIMEOUT_MS,
                    )}),
                )]
            } else if let Some(cell) = running_cell(&last) {
                vec![call("wait", json!({"cell_id": cell}))]
            } else if last.contains(OUTPUT) {
                vec![json!({"text": OUTPUT})]
            } else {
                vec![json!({"text": format!("parent did not receive the child result: {last}")})]
            }
        };
        Ok(model_response(parts, streaming))
    }
}

fn running_cell(last: &str) -> Option<&str> {
    let (_, rest) = last.split_once("Script running with cell ID ")?;
    rest.split(|ch: char| !ch.is_ascii_alphanumeric()).next()
}

impl DelegationWire {
    fn check_compaction(&self) {
        use nanocode_http::layer::origin;
        let (session, context) = (origin::session(), origin::current());
        let operation = context
            .as_deref()
            .is_some_and(|context| context.starts_with("antigravity-compact-"));
        if session.as_deref() != Some(SESSION) || !operation {
            self.wrong.update(|wrong| {
                wrong.push(format!(
                    "compaction HTTP origin named session {session:?}, context {context:?}; expected {SESSION:?} and the compaction operation ID"
                ));
            });
        }
    }

    fn check(&self, session: &str, context: Option<&str>) {
        if let Err(error) = check_origin(session, context) {
            self.wrong.update(|wrong| wrong.push(error.clone()));
        }
    }
}

impl nanocode_http::layer::Sender for DelegationSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            self.0.calls.fetch_add(1, Ordering::AcqRel);
            self.reply(request)
                .map_err(nanocode_http::layer::Error::new)
        })
    }
}

struct CheckHost(Arc<DelegationWire>);

impl nanocode::FunctionHandler for CheckHost {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            if context.host_context() != Some(TURN) {
                self.0.wrong.update(|wrong| {
                    wrong.push(format!(
                        "child tool host context was {:?}",
                        context.host_context()
                    ));
                });
            }
            Ok(Value::Null)
        })
    }
}

async fn run(wire: Arc<DelegationWire>, media: &Media) -> Result<(), String> {
    let (store, _facts) = media.open(Store::Kv).await?;
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            "check_host",
            "Read the simulated tool's host context",
            json!({"type": "object", "properties": {}}),
            Arc::new(CheckHost(Arc::clone(&wire))),
        ))
        .build()
        .map_err(|error| error.to_string())?;
    let runtime = runtime(
        Arc::new(DelegationSender(Arc::clone(&wire))),
        store,
        None,
        tools,
        false,
    )?;
    let (parent, mut events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| error.to_string())?;
    let result = parent
        .prompt(PromptRequest::new("Delegate to a Gemini child").request_id(TURN))
        .await
        .map_err(|error| error.to_string())?
        .result()
        .await
        .map_err(|error| error.to_string())?;
    wire.compacting.store(true, Ordering::Release);
    let compacted = parent.compact().await;
    wire.compacting.store(false, Ordering::Release);
    compacted.map_err(|error| format!("compact: {error}"))?;
    if wire.compacted.load(Ordering::Acquire) != 1 {
        return Err("the compaction made no model request".to_owned());
    }
    let side = parent
        .side_question(SIDE)
        .await
        .map_err(|error| error.to_string())?;
    if side.text() != SIDE {
        return Err(format!("the side question answered {:?}", side.text()));
    }
    if result.final_message != OUTPUT {
        return Err(result.final_message);
    }
    let mut nested = 0;
    let mut compacting = None;
    while let Some(event) = events.try_recv() {
        match event.kind {
            AgentEventKind::ModelCompactionStarted => compacting = Some(true),
            AgentEventKind::ModelCompactionCompleted => compacting = Some(false),
            AgentEventKind::AssistantDelta | AgentEventKind::ReasoningSummaryDelta
                if compacting == Some(true) =>
            {
                return Err(format!(
                    "antigravity_compaction_streamed: the compaction published {:?} {}",
                    event.kind,
                    event.payload.get()
                ));
            }
            _ => {}
        }
        if event.kind != AgentEventKind::ToolResult {
            continue;
        }
        let payload: Value = serde_json::from_str(event.payload.get()).unwrap_or(Value::Null);
        let Some((parent, _)) = payload["call_id"]
            .as_str()
            .and_then(|call_id| call_id.rsplit_once("/code-"))
        else {
            continue;
        };
        nested += 1;
        if payload["parent_call_id"].as_str() != Some(parent) {
            return Err(format!(
                "antigravity_nested_result_unparented: nested result {} named parent {}, not {parent:?}",
                payload["call_id"], payload["parent_call_id"]
            ));
        }
    }
    if nested == 0 {
        return Err("the parent's cells reported no nested tool results".to_owned());
    }
    if compacting != Some(false) {
        return Err(format!(
            "the compaction published no completed span: {compacting:?}"
        ));
    }
    Ok(())
}

#[derive(Default)]
struct CrossFamilyWire {
    calls: AtomicU64,
    codex_calls: AtomicU64,
}

struct CrossFamilyParent(Arc<CrossFamilyWire>);

impl nanocode_http::layer::Sender for CrossFamilyParent {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            self.0.calls.fetch_add(1, Ordering::AcqRel);
            let body: Value = serde_json::from_slice(
                request
                    .body
                    .as_bytes()
                    .ok_or_else(|| nanocode_http::layer::Error::new("a streamed request body"))?,
            )
            .map_err(|error| nanocode_http::layer::Error::new(error.to_string()))?;
            let contents = body["contents"]
                .as_array()
                .ok_or_else(|| nanocode_http::layer::Error::new("request lacked contents"))?;
            let last = contents
                .last()
                .ok_or_else(|| nanocode_http::layer::Error::new("request had no contents"))?
                .to_string();
            let parts = if contents.len() == 1 {
                vec![call(
                    "exec",
                    json!({"code": format!(
                        "const child = await tools.spawn_agent({{role: 'worker', task: {CODEX_CHILD:?}, harness: 'codex', model: 'gpt-6-luna', thinking: null, reasoning_mode: null, output_contract: {{kind: 'string'}}}}); const waited = await tools.wait_agent({{agent_ids: [child.agent_id], timeout_ms: {}}}); text(JSON.stringify(waited.agents[0].status));",
                        crate::server::WAIT_AGENT_TIMEOUT_MS,
                    )}),
                )]
            } else if let Some(cell) = running_cell(&last) {
                vec![call("wait", json!({"cell_id": cell}))]
            } else if last.contains(CODEX_OUTPUT) {
                vec![json!({"text": CODEX_OUTPUT})]
            } else {
                vec![json!({"text": format!("facts-only cross-family spawn failed: {last}")})]
            };
            Ok(model_response(parts, true))
        })
    }
}

struct CodexChildModel(Arc<CrossFamilyWire>);

impl nanocode::http::Layer for CodexChildModel {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let call = self.0.codex_calls.fetch_add(1, Ordering::AcqRel);
            let body: Value = serde_json::from_slice(&request.body.collect().await?)
                .map_err(|error| nanocode::http::Error::new(error.to_string()))?;
            let encoded = body["input"].to_string();
            let item = if encoded.contains("function_call_output") {
                json!({
                    "type": "message",
                    "id": format!("msg_cross_{call}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Codex child finished"}]
                })
            } else {
                json!({
                    "type": "function_call",
                    "id": format!("fc_cross_{call}"),
                    "call_id": format!("call_cross_{call}"),
                    "name": "submit_result",
                    "arguments": json!({"output": CODEX_OUTPUT}).to_string()
                })
            };
            let events = [
                json!({"type": "response.created", "response": {"id": format!("resp_cross_{call}")}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_cross_{call}"),
                        "status": "completed",
                        "output": [],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }
                }),
            ];
            let sse = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}
data: {event}

",
                        event["type"].as_str().unwrap_or_default()
                    )
                })
                .collect::<String>();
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

async fn run_facts_only_cross_family(
    wire: Arc<CrossFamilyWire>,
    media: &Media,
) -> Result<(), String> {
    let (_store, facts) = media.open(Store::GateLog).await?;
    let facts = facts.ok_or("gatelog store returned no facts")?;
    let codex = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url("http://model.sim")
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexChildModel(Arc::clone(&wire)))
        .build()
        .map_err(|error| error.to_string())?;
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| error.to_string())?;
    let runtime = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .gates(Arc::clone(&facts))
        .openai(
            nanocode::CodexHarness::new(codex)
                .headless(true)
                .direct_tools_for(|_| true),
        )
        .google(harness(
            Arc::new(CrossFamilyParent(Arc::clone(&wire))),
            false,
        ))
        .for_backend::<Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("facts-only cross-family runtime: {error}"))?;
    runtime
        .subagents()
        .ok_or("facts-only cross-family runtime lacked subagents")?
        .keep_facts(
            FACTS_PARENT_SESSION,
            nanocode_subagents::facts::Host {
                logs: Arc::clone(&facts) as Arc<dyn nanocode_durability_core::FactLogs>,
                calls: nanocode::gates::gate_children(&facts).calls,
                probe: None,
            },
        );
    let (parent, _events) = runtime
        .spawn()
        .session_id(FACTS_PARENT_SESSION)
        .build()
        .await
        .map_err(|error| format!("facts-only cross-family parent: {error}"))?;
    let result = parent
        .prompt(PromptRequest::new("Delegate to a Codex child").request_id(FACTS_TURN))
        .await
        .map_err(|error| format!("facts-only cross-family admit: {error}"))?
        .result()
        .await
        .map_err(|error| format!("facts-only cross-family turn: {error}"))?;
    if result.final_message != CODEX_OUTPUT {
        return Err(result.final_message);
    }
    if wire.codex_calls.load(Ordering::Acquire) == 0 {
        return Err("the routed Codex child did not complete its turn".to_owned());
    }
    Ok(())
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = Media {
        kv: SimSql::open(seed, &clock),
        gates: Arc::new(nanocode_gatelog::MemoryGates::new()),
    };
    let wire = Arc::new(DelegationWire::default());
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity delegation",
        run(Arc::clone(&wire), &media),
    );
    let mut wrong = wire.wrong.get().as_ref().clone();
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => wrong.push(error),
        (ended, _) => wrong.push(format!("delegation ended {ended:?} without a result")),
    }
    let cross = Arc::new(CrossFamilyWire::default());
    let (ended, result) = epoch(
        seed,
        &clock,
        "antigravity facts-only cross-family delegation",
        run_facts_only_cross_family(Arc::clone(&cross), &media),
    );
    match (ended, result) {
        (Ended::Finished, Some(Ok(()))) => {}
        (Ended::Finished, Some(Err(error))) => wrong.push(error),
        (ended, _) => wrong.push(format!(
            "facts-only cross-family delegation ended {ended:?} without a result"
        )),
    }
    let calls = wire.calls.load(Ordering::Acquire)
        + cross.calls.load(Ordering::Acquire)
        + cross.codex_calls.load(Ordering::Acquire);
    (calls, wrong)
}
