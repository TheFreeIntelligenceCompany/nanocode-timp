use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    Agent, Claude, ClaudeClient, DurableAgentExt, PromptRequest,
    claude::{
        ClaudeToolReply, ClaudeTools, ToolDefinition, ToolResultContent,
        durability::ClaudeExtract,
        transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    },
    durability::DurableSession,
};
use nanocode_agent_core::{ClaudeModel, ModelSelection, SpawnOptions};
use nanocode_durability_core::{FactLogs, Outcome};
use nanocode_gatelog::{AtRisk, Codec, MemoryGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, Tools as GateTools, Window};
use nanocode_subagents::facts;
use nanocode_sync::Atom;
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json};

use super::real_codex_children::{Announcing, around, epoch, finished, first_difference};
use super::{Invariant, Run, workload::Workload};
use crate::executor::{Clock, Ended};

pub const COVERAGE: &[&str] = &[
    "claude_children_crash_between_turns",
    "claude_children_crash_in_model_call",
    "claude_children_reopened_with_history",
    "claude_children_tool_rounds",
    "claude_children_batch",
    "claude_children_reopened_other_model",
    "claude_children_fork",
    "claude_children_deferred_parent",
    "claude_children_recorded",
    "claude_children_fork_refused",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ChildInMemory,
    ModelUnrestored,
    ForkInMemory,
    DeferredInMemory,
    ForkOverHistory,
    ChildUnrecorded,
}

pub const ALL: [Mutation; 6] = [
    Mutation::ChildInMemory,
    Mutation::ModelUnrestored,
    Mutation::ForkInMemory,
    Mutation::DeferredInMemory,
    Mutation::ForkOverHistory,
    Mutation::ChildUnrecorded,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::ForkOverHistory => "claude_children_fork_over_history",
            Self::ChildUnrecorded => "claude_children_unrecorded",
            Self::ChildInMemory => "claude_children_in_memory",
            Self::ModelUnrestored => "claude_children_model_unrestored",
            Self::ForkInMemory => "claude_children_fork_in_memory",
            Self::DeferredInMemory => "claude_children_deferred_in_memory",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ForkOverHistory | Self::ChildUnrecorded => Invariant::D1,
            Self::ChildInMemory
            | Self::ModelUnrestored
            | Self::ForkInMemory
            | Self::DeferredInMemory => Invariant::D5,
        }
    }

    const fn claude(self) -> nanocode::claude::sim::Mutation {
        match self {
            Self::ChildInMemory => nanocode::claude::sim::Mutation::FactsChildInMemory,
            Self::ModelUnrestored => nanocode::claude::sim::Mutation::FactsModelUnrestored,
            Self::ForkInMemory => nanocode::claude::sim::Mutation::FactsForkInMemory,
            Self::DeferredInMemory => nanocode::claude::sim::Mutation::FactsDeferredChildInMemory,
            Self::ForkOverHistory => nanocode::claude::sim::Mutation::FactsForkOverHistory,
            Self::ChildUnrecorded => nanocode::claude::sim::Mutation::FactsChildUnrecorded,
        }
    }
}

const SCOPE: &str = "write-set-claude-children";
const REOPENED: &str = "write-set-claude-children-reopened";
const RESTARTED: &str = "write-set-claude-children-restarted";
const ROOT: &str = "0190f5a2-7c1e-7000-8000-0000005c1a0d";
const SPAWN_CALL: &str = "toolu_spawn_claude_child";
const BASE_URL: &str = "http://model.sim/v1";
const MODEL: &str = "claude-haiku-5-5";
const TOOL: &str = "act";
const MARK: &str = "CHILDTURN ";
const PARENT_PROMPT: &str = "PARENTTURN";
const PARENT_TURN: &str = "claude-parent-turn";
const ARMS: u64 = 3;
const TURNS: (u64, u64) = (2, 4);
const ROUNDS: u64 = 3;
const SEEN_TURNS: u64 = 2;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    Spawn,
    Batch,
    Fork,
}

struct Shared {
    rounds: Vec<u64>,
    arm: Arm,
    deferred: bool,
    reopened_model: Option<ClaudeModel>,
    spawned: Atom<Option<String>>,
    reforked: Atom<Option<Result<(), String>>>,
    bodies: Atom<Vec<String>>,
    runs: Atom<BTreeMap<(u64, u64), u64>>,
    unclosed: AtomicU64,
}

fn prompt(turn: u64) -> String {
    format!("{MARK}{turn}")
}

fn request_id(turn: u64) -> String {
    format!("claude-child-turn-{turn}")
}

fn done(turn: u64) -> String {
    format!("done {turn}")
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

fn position(body: &Value) -> Option<(u64, u64)> {
    let messages = body["messages"].as_array()?;
    let (at, turn) = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, message)| {
            (message["role"] == "user")
                .then(|| text_of(&message["content"]))?
                .split_once(MARK)
                .and_then(|(_, after)| after.split_whitespace().next()?.parse().ok())
                .map(|turn| (at, turn))
        })?;
    let answered = messages[at..]
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .count() as u64;
    Some((turn, answered))
}

struct Wire {
    shared: Arc<Shared>,
    hold: Option<usize>,
}

impl HttpTransport for Wire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(request.body.as_bytes()).into_owned();
            let parsed: Value = serde_json::from_str(&text).unwrap_or_default();
            let mut sent = 0;
            self.shared.bodies.update(|bodies| {
                sent = bodies.len();
                bodies.push(text.clone());
            });
            if self.hold == Some(sent) {
                return std::future::pending().await;
            }
            let model = parsed["model"].as_str().unwrap_or(MODEL).to_owned();
            let (turn, answered) = position(&parsed).unwrap_or((u64::MAX, 0));
            let wanted = self
                .shared
                .rounds
                .get(usize::try_from(turn).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(0);
            let id = format!("{turn}_{answered}");
            let sse = if answered < wanted {
                let input = json!({"turn": turn, "round": answered}).to_string();
                crate::server::events(
                    &model,
                    &id,
                    &json!({"type": "tool_use", "id": format!("toolu_{id}"), "name": TOOL, "input": {}}),
                    Some(json!({"type": "input_json_delta", "partial_json": input})),
                    "tool_use",
                )
            } else {
                crate::server::events(
                    &model,
                    &id,
                    &json!({"type": "text", "text": ""}),
                    Some(json!({"type": "text_delta", "text": done(turn)})),
                    "end_turn",
                )
            };
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                crate::memory::event_stream(),
                Box::pin(nanocode_sync::stream::once(async { Ok(sse.into_bytes()) })),
            ))
        })
    }
}

fn ran(shared: &Shared, input: &Value) -> String {
    let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
    let key = (field("turn"), field("round"));
    shared
        .runs
        .update(|runs| *runs.entry(key).or_default() += 1);
    format!("ran {}.{}", key.0, key.1)
}

fn schema() -> Value {
    json!({"type": "object", "properties": {"turn": {"type": "integer"}, "round": {"type": "integer"}}})
}

fn claude_tools(shared: &Arc<Shared>) -> ClaudeTools {
    let definition = ToolDefinition {
        name: TOOL.into(),
        description: "Record one step of the child's work".into(),
        input_schema: schema().into(),
        strict: None,
        defer_loading: false,
        cache_control: None,
    };
    let shared = Arc::clone(shared);
    ClaudeTools::new().tool_with_context(definition, move |input: Value, _| {
        let shared = Arc::clone(&shared);
        async move {
            Ok(ClaudeToolReply::success(ToolResultContent::Text(ran(
                &shared, &input,
            ))))
        }
    })
}

struct Act(Arc<Shared>);

impl nanocode::FunctionHandler for Act {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move { Ok(Value::String(ran(&self.0, &input))) })
    }
}

fn catalog(shared: &Arc<Shared>) -> Result<nanocode::Tools, nanocode_tool_host::ToolsBuildError> {
    nanocode::Tools::builder()
        .without_defaults()
        .exposure(nanocode_tool_host::ToolExposure::DirectOnly)
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Record one step of the child's work",
            schema(),
            Arc::new(Act(Arc::clone(shared))),
        ))
        .build()
}

struct External;

impl GateTools for External {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::External
    }
}

fn config(memory: Arc<MemoryGates>) -> GateConfig {
    GateConfig {
        store: memory,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(SEEN_TURNS),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(ClaudeExtract::new(vec![TOOL.to_owned()])),
        tools: Arc::new(External),
        workspace: None,
    }
}

fn client(shared: &Arc<Shared>, hold: Option<usize>) -> Result<ClaudeClient, String> {
    Ok(
        ClaudeClient::messages_api(BASE_URL, "sk-sim", RESPONSE_TIMEOUT, RESPONSE_TIMEOUT)
            .map_err(|error| error.to_string())?
            .with_transport(Wire {
                shared: Arc::clone(shared),
                hold,
            }),
    )
}

async fn deferred_parent(
    gates: &Arc<GateFacts>,
    shared: &Arc<Shared>,
    client: ClaudeClient,
) -> Result<(nanocode_agent::Runtime<Announcing>, Agent), String> {
    let sessions = nanocode::session_store(GateStateStore::new(Arc::clone(gates)))
        .map_err(|error| format!("session store: {error}"))?;
    let runtime = nanocode_agent::Runtime::<Announcing>::builder()
        .tools(catalog(shared).map_err(|error| format!("tools: {error}"))?)
        .workspace(std::env::temp_dir())
        .durability(sessions)
        .claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| true))
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (parent, events) = runtime
        .spawn()
        .session_id(ROOT)
        .backend::<nanocode::Claude>()
        .model(ClaudeModel::Haiku55)
        .build()
        .await
        .map_err(|error| format!("deferred facts-only parent: {error}"))?;
    drop(events);
    Ok((runtime, parent))
}

struct Parent {
    _runtime: Option<nanocode_agent::Runtime<Announcing>>,
    agent: Agent,
    host: Option<nanocode_agent_core::AgentHandle>,
}

async fn parent(
    gates: &Arc<GateFacts>,
    shared: &Arc<Shared>,
    hold: Option<usize>,
) -> Result<Parent, String> {
    let client = client(shared, hold)?;
    if shared.deferred {
        let (runtime, agent) = deferred_parent(gates, shared, client).await?;
        return Ok(Parent {
            _runtime: Some(runtime),
            agent,
            host: None,
        });
    }
    let state = DurableSession::open(GateStateStore::new(Arc::clone(gates)), ROOT)
        .await
        .map_err(|error| format!("open the parent session: {error}"))?;
    let host = Arc::new(nanocode_sync::Slot::default());
    let kept = Arc::clone(&host);
    let tooled = Arc::clone(shared);
    let (agent, _): (Agent, _) = Claude::builder(client, MODEL)
        .session_id(ROOT)
        .tools_factory(move |handle| {
            if handle.session_id() == ROOT {
                kept.put(handle.clone());
            }
            Ok(claude_tools(&tooled))
        })
        .durability(state)
        .await
        .map_err(|error| format!("facts-only parent: {error}"))?
        .build()
        .map_err(|error| format!("build the parent: {error}"))?;
    Ok(Parent {
        _runtime: None,
        agent,
        host: host.take(),
    })
}

async fn parent_turn(
    gates: &Arc<GateFacts>,
    shared: &Shared,
    parent: &Agent,
) -> Result<(), String> {
    let log = gates.scoped(ROOT, false);
    let request = PromptRequest::new(PARENT_PROMPT).request_id(PARENT_TURN);
    let value = serde_json::value::to_raw_value(&request.prompt)
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    let prompted = facts::prompted(PARENT_TURN, value)
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    let after = facts::append(&*log, 0, facts::stored(prompted))
        .await
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    parent
        .prompt(request)
        .await
        .map_err(|error| format!("parent turn: {error}"))?
        .result()
        .await
        .map_err(|error| format!("parent turn result: {error}"))?;
    let closed = facts::finished(PARENT_TURN, after, Outcome::Completed)
        .map_err(|error| format!("parent turn close: {error}"))?;
    if facts::append(&*log, after, closed).await.is_err() {
        shared.unclosed.fetch_add(1, Ordering::AcqRel);
    }
    Ok(())
}

async fn opened(
    gates: &Arc<GateFacts>,
    shared: &Arc<Shared>,
    parent: &Parent,
    reopened: bool,
) -> Result<Agent, String> {
    let (child, _) = match (shared.arm, reopened) {
        (Arm::Fork, false) => {
            parent_turn(gates, shared, &parent.agent).await?;
            parent
                .agent
                .fork(nanocode::ForkRequest::latest())
                .await
                .map_err(|error| format!("fork the facts-only parent: {error}"))?
        }
        (Arm::Batch, false) => {
            let host = parent
                .host
                .as_ref()
                .ok_or("the facts-only parent built no tools for its own session")?;
            let mut spawned = host
                .spawn_many(1)
                .await
                .map_err(|error| format!("spawn the batch child: {error}"))?;
            spawned.pop().ok_or("a batch of one spawned no child")?
        }
        _ => {
            let session = shared
                .spawned
                .read(Clone::clone)
                .unwrap_or_else(|| facts::child_state(ROOT, SPAWN_CALL));
            let options = SpawnOptions::new().session_id(session);
            let options = match shared.reopened_model.filter(|_| reopened) {
                Some(model) => options.harness_model(ModelSelection::Claude(model)),
                None => options,
            };
            parent
                .agent
                .spawn_with(options)
                .await
                .map_err(|error| format!("spawn the child: {error}"))?
        }
    };
    let id = child.session_id().to_owned();
    shared.spawned.update(|spawned| *spawned = Some(id.clone()));
    Ok(child)
}

async fn child(
    memory: Arc<MemoryGates>,
    shared: Arc<Shared>,
    hold: Option<usize>,
    turns: std::ops::Range<u64>,
    prompted: Option<u64>,
    reopened: bool,
) -> Result<(), String> {
    let gates = Arc::new(GateFacts::new(config(memory)));
    let parent = parent(&gates, &shared, hold).await?;
    let child = opened(&gates, &shared, &parent, reopened).await?;
    let session = child.session_id().to_owned();
    let log = gates.scoped(&session, false);
    let mut after = 0;
    for turn in turns {
        let id = request_id(turn);
        let request = PromptRequest::new(prompt(turn)).request_id(id.clone());
        if prompted != Some(turn) {
            let value = serde_json::value::to_raw_value(&request.prompt)
                .map_err(|error| format!("child turn {turn} prompt: {error}"))?;
            let prompted = facts::prompted(&id, value)
                .map_err(|error| format!("child turn {turn} prompt: {error}"))?;
            after = facts::append(&*log, after, facts::stored(prompted))
                .await
                .map_err(|error| format!("child turn {turn} prompt: {error}"))?;
        }
        let answer = child
            .prompt(request)
            .await
            .map_err(|error| format!("child turn {turn}: {error}"))?
            .result()
            .await
            .map_err(|error| format!("child turn {turn} result: {error}"))?
            .final_message()
            .to_owned();
        if answer != done(turn) {
            return Err(format!("child turn {turn} answered {answer:?}"));
        }
        let closed = facts::finished(&id, after, Outcome::Completed)
            .map_err(|error| format!("child turn {turn} close: {error}"))?;
        match facts::append(&*log, after, closed).await {
            Ok(seq) => after = seq,
            Err(_) => {
                shared.unclosed.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    if reopened && shared.arm == Arm::Fork {
        let request = nanocode::ForkRequest::latest().session_id(session);
        let reforked = parent.agent.fork(request).await;
        let reforked = reforked.map(drop).map_err(|error| error.to_string());
        shared.reforked.set(Some(reforked));
    }
    Ok(())
}

struct Plan {
    turns: u64,
    rounds: Vec<u64>,
    arm: Arm,
    deferred: bool,
    reopened_model: Option<ClaudeModel>,
}

impl Plan {
    fn shared(&self) -> Arc<Shared> {
        Arc::new(Shared {
            rounds: self.rounds.clone(),
            arm: self.arm,
            deferred: self.deferred,
            reopened_model: self.reopened_model,
            spawned: Atom::default(),
            reforked: Atom::default(),
            bodies: Atom::default(),
            runs: Atom::default(),
            unclosed: AtomicU64::new(0),
        })
    }
}

fn plan(run: &mut Run) -> Plan {
    let turns = run.rng.range(TURNS.0, TURNS.1);
    let rounds: Vec<u64> = (0..turns).map(|_| run.rng.below(ROUNDS)).collect();
    if rounds.iter().any(|&rounds| rounds > 0) {
        run.cover("claude_children_tool_rounds");
    }
    let arm = match run.rng.below(ARMS) {
        0 => Arm::Batch,
        1 => Arm::Fork,
        _ => Arm::Spawn,
    };
    match arm {
        Arm::Batch => run.cover("claude_children_batch"),
        Arm::Fork => run.cover("claude_children_fork"),
        Arm::Spawn => {}
    }
    let deferred = arm != Arm::Batch && run.rng.below(2) == 0;
    if deferred {
        run.cover("claude_children_deferred_parent");
    }
    let reopened_model = (run.rng.below(2) == 0).then_some(ClaudeModel::Sonnet55);
    if reopened_model.is_some() {
        run.cover("claude_children_reopened_other_model");
    }
    Plan {
        turns,
        rounds,
        arm,
        deferred,
        reopened_model,
    }
}

fn starts(bodies: &[String]) -> Vec<usize> {
    let mut seen = None;
    bodies
        .iter()
        .enumerate()
        .filter_map(|(at, body)| {
            let turn = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|body| position(&body))
                .map(|(turn, _)| turn);
            (turn != seen).then(|| {
                seen = turn;
                at
            })
        })
        .collect()
}

fn judge_render(run: &mut Run, crashed: u64, resumed: &[String], wanted: &[String]) {
    run.checked(Invariant::D5);
    if let Some((at, (sent, wanted))) = resumed
        .iter()
        .zip(wanted)
        .enumerate()
        .find(|(_, (sent, wanted))| sent != wanted)
    {
        let byte = first_difference(sent, wanted);
        run.fail(
            Invariant::D5,
            format!(
                "claude_children_resume_render: request {at} of the child reopened before turn {crashed} differs from the never-crashed child at byte {byte}: sent ...{}... wanted ...{}...",
                around(sent, byte),
                around(wanted, byte)
            ),
        );
    } else if resumed.len() != wanted.len() {
        run.fail(
            Invariant::D5,
            format!(
                "claude_children_resume_render: the child reopened before turn {crashed} sent {} requests where the never-crashed child sent {}",
                resumed.len(),
                wanted.len()
            ),
        );
    } else {
        run.cover("claude_children_reopened_with_history");
    }
}

fn judge_prompts(run: &mut Run, turns: u64, expected: &[String], bodies: &[String]) {
    for (what, sent) in [("never-crashed", expected), ("reopened", bodies)] {
        let Some(last) = sent.last() else {
            continue;
        };
        for turn in 0..turns {
            run.checked(Invariant::D2);
            let held = last.matches(&format!("{}\"", prompt(turn))).count();
            if held != 1 {
                run.fail(
                    Invariant::D2,
                    format!(
                        "claude_children_prompt_once: the {what} child's last request holds turn {turn}'s prompt {held} times"
                    ),
                );
            }
        }
    }
}

fn judge_runs(run: &mut Run, reference: &Shared, live: &Shared) {
    run.checked(Invariant::D1);
    let unclosed =
        reference.unclosed.load(Ordering::Acquire) + live.unclosed.load(Ordering::Acquire);
    if unclosed > 0 {
        run.fail(
            Invariant::D1,
            format!(
                "claude_children_turn_closed: {unclosed} child turns could not log their close"
            ),
        );
    }
    run.checked(Invariant::D3);
    let runs = live.runs.read(Clone::clone);
    let wanted_runs = reference.runs.read(Clone::clone);
    if let Some(((turn, round), times)) = runs.iter().find(|(_, times)| **times != 1) {
        run.fail(
            Invariant::D3,
            format!(
                "claude_children_tool_once: the child's tool call {turn}.{round} ran {times} times"
            ),
        );
    } else if runs.keys().ne(wanted_runs.keys()) {
        run.fail(
            Invariant::D3,
            format!(
                "claude_children_tool_once: the child ran tool calls {:?} where the never-crashed child ran {:?}",
                runs.keys().collect::<Vec<_>>(),
                wanted_runs.keys().collect::<Vec<_>>()
            ),
        );
    }
}

fn crash(
    run: &mut Run,
    clock: &Arc<Clock>,
    plan: &Plan,
    (memory, live): (&Arc<MemoryGates>, &Arc<Shared>),
    (crashed, held): (u64, Option<usize>),
) -> Result<(usize, usize), String> {
    let seed = run.seed;
    let Some(held) = held else {
        run.cover("claude_children_crash_between_turns");
        let work = child(
            Arc::clone(memory),
            Arc::clone(live),
            None,
            0..crashed,
            None,
            false,
        );
        finished(
            "the child before its crash",
            epoch(seed, clock, SCOPE, work),
        )?;
        let sent = live.bodies.read(Vec::len);
        return Ok((sent, sent));
    };
    run.cover("claude_children_crash_in_model_call");
    let work = child(
        Arc::clone(memory),
        Arc::clone(live),
        Some(held),
        0..plan.turns,
        None,
        false,
    );
    let first = epoch(seed, clock, SCOPE, work);
    if !matches!(first, (Ended::Crashed | Ended::Stuck, None)) {
        return Err(format!(
            "the child never crashed in its model call {held}: {:?}",
            first.0
        ));
    }
    Ok((held, held + 1))
}

fn judge_refork(run: &mut Run, arm: Arm, live: &Shared) {
    if arm != Arm::Fork {
        return;
    }
    run.checked(Invariant::D1);
    match live.reforked.read(Clone::clone) {
        Some(Err(error)) if error.contains("already holds history") => {
            run.cover("claude_children_fork_refused");
        }
        other => run.fail(
            Invariant::D1,
            format!(
                "claude_children_fork_refused: a fork onto the reopened fork's id, which holds history, answered {other:?}"
            ),
        ),
    }
}

pub(super) async fn recorded(
    config: GateConfig,
    (root, mark): (&str, &str),
    spawned: Option<String>,
    (fork, compacted): (bool, bool),
) -> Result<(), String> {
    let child = spawned.ok_or("the reopened run spawned no child")?;
    let gates = Arc::new(GateFacts::new(config));
    let sessions = nanocode::session_store(GateStateStore::new(gates))
        .map_err(|error| format!("session store: {error}"))?;
    let stored = sessions
        .load(&child)
        .await
        .map_err(|error| format!("a restarted store cannot load child {child}: {error}"))?;
    let lineage = &stored.summary.record.lineage;
    if lineage.root_session_id != root {
        return Err(format!(
            "child {child} is recorded under {}, not under its root {root}",
            lineage.root_session_id
        ));
    }
    let transcript = stored
        .into_transcript()
        .map_err(|error| format!("child {child}'s transcript: {error}"))?;
    let prompted = transcript.iter().any(|item| {
        matches!(item, nanocode::durability::TranscriptItem::User(text) if text.contains(mark))
    });
    if transcript.is_empty() || (!prompted && !compacted) {
        return Err(format!(
            "child {child} reloads with {transcript:?} after a restart, without its prompts"
        ));
    }
    let listed = sessions
        .brief_page(None, usize::MAX, |_| true)
        .await
        .map_err(|error| format!("list sessions: {error}"))?;
    let shown = listed.iter().any(|brief| brief.session_id == child);
    match (fork, shown) {
        (true, false) => Err(format!("fork {child} is missing from the user's sessions")),
        (false, true) => Err(format!("subagent {child} is listed among the user's sessions")),
        _ => Ok(()),
    }
}

fn scenario(run: &mut Run) -> Result<(), String> {
    let seed = run.seed;
    let plan = plan(run);
    let turns = plan.turns;
    let clock = Clock::new();
    let reference = plan.shared();
    let unbroken = Arc::new(MemoryGates::new());
    let work = child(
        Arc::clone(&unbroken),
        Arc::clone(&reference),
        None,
        0..turns,
        None,
        false,
    );
    finished("the never-crashed child", epoch(seed, &clock, SCOPE, work))?;
    if plan.arm != Arm::Fork {
        let meter = unbroken.meter();
        run.count("claude_children_turns", turns);
        run.count("claude_children_gate_bytes", meter.gate_bytes);
        run.count("claude_children_chunk_bytes", meter.chunk_bytes);
        run.count("claude_children_reference_appends", meter.appends);
    }
    let expected = reference.bodies.read(Clone::clone);
    let first_turns = starts(&expected);
    if first_turns.len() as u64 != turns {
        return Err(format!(
            "the never-crashed child sent {} turns of requests, not {turns}",
            first_turns.len()
        ));
    }
    let crashed = run.rng.range(1, turns - 1);
    let held = (run.rng.below(2) == 0)
        .then(|| first_turns[usize::try_from(crashed).expect("a turn index fits in usize")]);
    let memory = Arc::new(MemoryGates::new());
    let live = plan.shared();
    let (resumed_from, kept) = crash(run, &clock, &plan, (&memory, &live), (crashed, held))?;
    let before = live.bodies.read(Clone::clone);
    if before.len() != kept || before[..] != expected[..kept] {
        return Err(format!(
            "the child sent {} requests before its crash where the never-crashed child sent {kept}",
            before.len()
        ));
    }
    let work = child(
        Arc::clone(&memory),
        Arc::clone(&live),
        None,
        crashed..turns,
        held.is_some().then_some(crashed),
        true,
    );
    finished("the reopened child", epoch(seed, &clock, REOPENED, work))?;
    let bodies = live.bodies.read(Clone::clone);
    judge_render(run, crashed, &bodies[kept..], &expected[resumed_from..]);
    judge_prompts(run, turns, &expected, &bodies);
    judge_refork(run, plan.arm, &live);
    judge_runs(run, &reference, &live);
    if plan.deferred {
        let work = recorded(
            config(Arc::clone(&memory)),
            (ROOT, MARK),
            live.spawned.read(Clone::clone),
            (plan.arm == Arm::Fork, false),
        );
        match finished("the restarted session store", epoch(seed, &clock, RESTARTED, work)) {
            Ok(()) => run.cover("claude_children_recorded"),
            Err(error) => run.fail(Invariant::D1, error),
        }
    }
    run.count("claude_children_requests", bodies.len() as u64);
    run.count("claude_children_appends", memory.meter().appends);
    for body in &bodies {
        run.mix(body.as_bytes());
    }
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::ClaudeChildren(*mutation)));
    nanocode::claude::sim::mutate(
        mutation.map_or(nanocode::claude::sim::Mutation::None, Mutation::claude),
    );
    let scenario = scenario(run);
    nanocode::claude::sim::mutate(nanocode::claude::sim::Mutation::None);
    if let Err(error) = scenario {
        run.fail(Invariant::D1, format!("claude_children: {error}"));
    }
}
