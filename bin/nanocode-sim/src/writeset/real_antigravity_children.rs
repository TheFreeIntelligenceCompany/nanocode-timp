use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode::antigravity::GoogleBuilder as _;
use nanocode::{
    Agent, PromptRequest,
    durability::{OwnedState, OwnerId, OwnerToken, StateStore, StoreRecord, StoredState},
};
use nanocode_agent_core::{AgentHandle, SpawnOptions};
use nanocode_backend_antigravity::{AntigravityExtract, AntigravityFold};
use nanocode_durability_core::{FactLogs as _, Outcome, StoreError, StoreFuture};
use nanocode_gatelog::{AtRisk, Codec, GateStore, MemoryGates, Session, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, Tools as GateTools, Window};
use nanocode_subagents::facts;
use nanocode_sync::Atom;
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Value, json};

use super::real_codex_children::{Announcing, around, epoch, finished, first_difference};
use super::{Invariant, Run, workload::Workload};
use crate::executor::{Clock, Ended};

pub const COVERAGE: &[&str] = &[
    "antigravity_children_crash_between_turns",
    "antigravity_children_crash_in_model_call",
    "antigravity_children_reopened_with_history",
    "antigravity_children_tool_rounds",
    "antigravity_children_batch",
    "antigravity_children_reopened_other_model",
    "antigravity_children_fork",
    "antigravity_children_deferred_parent",
    "antigravity_children_recorded",
    "antigravity_children_fork_refused",
    "antigravity_children_compacting_parent",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ChildInMemory,
    ModelUnrestored,
    ForkInMemory,
    BatchInMemory,
    DeferredInMemory,
    ForkBased,
    ForkOverHistory,
    ForkRequestsDropped,
    ChildUnrecorded,
}

pub const ALL: [Mutation; 9] = [
    Mutation::ChildInMemory,
    Mutation::ModelUnrestored,
    Mutation::ForkInMemory,
    Mutation::BatchInMemory,
    Mutation::DeferredInMemory,
    Mutation::ForkBased,
    Mutation::ForkOverHistory,
    Mutation::ForkRequestsDropped,
    Mutation::ChildUnrecorded,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::ForkOverHistory => "antigravity_children_fork_over_history",
            Self::ForkRequestsDropped => "antigravity_children_fork_requests_dropped",
            Self::ChildUnrecorded => "antigravity_children_unrecorded",
            Self::ChildInMemory => "antigravity_children_in_memory",
            Self::ModelUnrestored => "antigravity_children_model_unrestored",
            Self::ForkInMemory => "antigravity_children_fork_in_memory",
            Self::BatchInMemory => "antigravity_children_batch_in_memory",
            Self::DeferredInMemory => "antigravity_children_deferred_in_memory",
            Self::ForkBased => "antigravity_children_fork_based",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ForkOverHistory | Self::ChildUnrecorded => Invariant::D1,
            Self::ChildInMemory
            | Self::ModelUnrestored
            | Self::ForkInMemory
            | Self::BatchInMemory
            | Self::DeferredInMemory
            | Self::ForkBased
            | Self::ForkRequestsDropped => Invariant::D5,
        }
    }

    const fn antigravity(self) -> nanocode_backend_antigravity::sim::Mutation {
        use nanocode_backend_antigravity::sim::Mutation as M;
        match self {
            Self::ChildInMemory => M::FactsChildInMemory,
            Self::ModelUnrestored => M::FactsChildModelUnrestored,
            Self::ForkInMemory => M::FactsForkInMemory,
            Self::BatchInMemory => M::FactsBatchInMemory,
            Self::DeferredInMemory => M::FactsDeferredChildInMemory,
            Self::ForkBased => M::FactsForkBased,
            Self::ForkOverHistory => M::FactsForkOverHistory,
            Self::ForkRequestsDropped => M::FactsForkRequestsDropped,
            Self::ChildUnrecorded => M::FactsChildUnrecorded,
        }
    }
}

const SCOPE: &str = "write-set-antigravity-children";
const RESTARTED: &str = "write-set-antigravity-children-restarted";
const REOPENED: &str = "write-set-antigravity-children-reopened";
const ROOT: &str = "0190f5a2-7c1e-7000-8000-0000005a6c1d";
const SPAWN_CALL: &str = "call_spawn_antigravity_child";
const MODEL: &str = "gemini-4-neon";
const OTHER_MODEL: &str = "gemini-3.8-flash";
const TOOL: &str = "act";
const MARK: &str = "CHILDTURN ";
const PARENT_PROMPT: &str = "PARENTTURN";
const PARENT_TURN: &str = "antigravity-parent-turn";
const PARENT_AGAIN: &str = "PARENTAGAIN";
const PARENT_AGAIN_TURN: &str = "antigravity-parent-turn-again";
const COMPACTING: &str = "Write a continuation summary";
const SUMMARY: &str = "<CONTEXT_SUMMARY>";
const PARENT_SUMMARIZED: &str = "the parent summarized";
const CHILD_SUMMARIZED: &str = "the child summarized";
const GENERATED: &str = "This summary was generated at ";
const FILLED: u64 = 1 << 40;
const TIME: &str = "The current local time is: ";
const EXECUTION: &str = "\"last_execution_id\":\"";
const ARMS: u64 = 3;
const TURNS: (u64, u64) = (2, 4);
const ROUNDS: u64 = 3;
const SEEN_TURNS: u64 = 2;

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
    compact: bool,
    reopened_model: Option<&'static str>,
    spawned: Atom<Option<String>>,
    reforked: Atom<Option<Result<(), String>>>,
    bodies: Atom<Vec<String>>,
    runs: Atom<BTreeMap<(u64, u64), u64>>,
    unclosed: AtomicU64,
    writes: AtomicU64,
}

fn prompt(turn: u64) -> String {
    format!("{MARK}{turn}")
}

fn request_id(turn: u64) -> String {
    format!("antigravity-child-turn-{turn}")
}

fn done(turn: u64) -> String {
    format!("done {turn}")
}

fn text_of(content: &Value) -> String {
    content["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect()
}

fn position(body: &Value) -> Option<(u64, u64)> {
    let contents = body["contents"].as_array()?;
    let (at, turn) = contents
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, content)| {
            (content["role"] == "user")
                .then(|| text_of(content))?
                .rsplit_once(MARK)
                .and_then(|(_, after)| {
                    after
                        .split(|c: char| !c.is_ascii_digit())
                        .next()?
                        .parse()
                        .ok()
                })
                .map(|turn| (at, turn))
        })?;
    let answered = contents[at..]
        .iter()
        .filter_map(|content| content["parts"].as_array())
        .flatten()
        .filter(|part| part.get("functionResponse").is_some())
        .count() as u64;
    Some((turn, answered))
}

fn body_of(sent: &str) -> Value {
    sent.split_once('\n')
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or_default()
}

struct Wire {
    shared: Arc<Shared>,
    hold: Option<usize>,
}

impl nanocode::http::Sender for Wire {
    fn send(
        &self,
        request: nanocode::http::Request,
    ) -> nanocode::http::BoxFuture<'_, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let url = request.url.clone();
            let body = request.body.collect().await?;
            let text = format!("{url}\n{}", String::from_utf8_lossy(&body));
            let parsed = body_of(&text);
            let mut sent = 0;
            self.shared.bodies.update(|bodies| {
                sent = bodies.len();
                bodies.push(text.clone());
            });
            if self.hold == Some(sent) {
                return std::future::pending().await;
            }
            let position = position(&parsed);
            if text.contains(COMPACTING) {
                let summarized = match position {
                    Some(_) => CHILD_SUMMARIZED,
                    None => PARENT_SUMMARIZED,
                };
                return Ok(served(&json!({"text": summarized}), 1));
            }
            let (turn, answered) = position.unwrap_or((u64::MAX, 0));
            let wanted = self
                .shared
                .rounds
                .get(usize::try_from(turn).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(0);
            let part = if answered < wanted {
                json!({"functionCall": {"name": TOOL, "args": {"turn": turn, "round": answered}}})
            } else {
                json!({"text": done(turn)})
            };
            let filled = self.shared.compact
                && match position {
                    Some(_) => {
                        !text.contains(CHILD_SUMMARIZED)
                            && turn + 2 == self.shared.rounds.len() as u64
                            && answered >= wanted
                    }
                    None => {
                        !text.contains(SUMMARY)
                            && text.contains(PARENT_PROMPT)
                            && !text.contains(PARENT_AGAIN)
                    }
                };
            Ok(served(&part, if filled { FILLED } else { 1 }))
        })
    }
}

fn served(part: &Value, prompt_tokens: u64) -> nanocode::http::Response {
    let chunk = json!({
        "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": prompt_tokens, "candidatesTokenCount": 1, "totalTokenCount": prompt_tokens + 1},
        "modelVersion": MODEL,
    });
    let sse = format!("data: {chunk}\n\n");
    nanocode::http::Response::new(
        nanocode_http::types::StatusCode::OK,
        crate::memory::event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(sse.into_bytes()) },
        )),
    )
}

struct Act(Arc<Shared>);

impl nanocode::FunctionHandler for Act {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
            let key = (field("turn"), field("round"));
            self.0
                .runs
                .update(|runs| *runs.entry(key).or_default() += 1);
            Ok(Value::String(format!("ran {}.{}", key.0, key.1)))
        })
    }
}

fn catalog(shared: &Arc<Shared>) -> Result<nanocode::Tools, nanocode_tool_host::ToolsBuildError> {
    nanocode::Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Record one step of the child's work",
            json!({"type": "object", "properties": {"turn": {"type": "integer"}, "round": {"type": "integer"}}}),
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
        extract: Arc::new(AntigravityExtract::new(vec![TOOL.to_owned()])),
        tools: Arc::new(External),
        workspace: None,
    }
}

struct Watched {
    inner: GateStateStore,
    shared: Arc<Shared>,
}

impl Watched {
    fn wrote(&self) {
        self.shared.writes.fetch_add(1, Ordering::AcqRel);
    }
}

impl StateStore for Watched {
    fn facts(&self) -> Option<Arc<dyn nanocode_durability_core::FactLogs>> {
        self.inner.facts()
    }

    fn facts_only(&self) -> bool {
        self.inner.facts_only()
    }

    fn payload_kept(&mut self, state_id: &str) {
        self.wrote();
        self.inner.payload_kept(state_id);
    }

    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        self.inner.read_record(state_id, key)
    }

    fn peek<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        self.inner.peek(state_id)
    }

    fn acquire<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        self.inner.acquire(state_id, owner_id)
    }

    fn replace<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        self.wrote();
        self.inner
            .replace(state_id, owner, expected_revision, payload, records)
    }

    fn put_records<'a>(
        &'a mut self,
        state_id: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.wrote();
        self.inner.put_records(state_id, records)
    }
}

fn harness(shared: &Arc<Shared>, hold: Option<usize>) -> nanocode::antigravity::AntigravityHarness {
    nanocode::antigravity::AntigravityHarness::new()
        .direct_tools_for(|_| true)
        .endpoint(nanocode::antigravity::Endpoint {
            base_url: "http://model.sim".to_owned(),
            auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route: nanocode::antigravity::Route::GeminiApi,
            notice: None,
        })
        .sender(Arc::new(Wire {
            shared: Arc::clone(shared),
            hold,
        }))
        .app_data(std::env::temp_dir().join("nanocode-sim-write-set-antigravity-children"))
}

struct Parent {
    _deferred: Option<nanocode_agent::Runtime<Announcing>>,
    _quiet: Option<nanocode::Nanocode>,
    agent: Agent,
    handle: Option<AgentHandle>,
}

async fn parent(
    gates: &Arc<GateFacts>,
    shared: &Arc<Shared>,
    hold: Option<usize>,
) -> Result<Parent, String> {
    let sessions = nanocode::session_store(Watched {
        inner: GateStateStore::new(Arc::clone(gates)),
        shared: Arc::clone(shared),
    })
    .map_err(|error| format!("session store: {error}"))?;
    if shared.deferred {
        let runtime = nanocode_agent::Runtime::<Announcing>::builder()
            .tools(catalog(shared).map_err(|error| format!("tools: {error}"))?)
            .workspace(std::env::temp_dir())
            .durability(sessions)
            .harness(harness(shared, hold))
            .build()
            .map_err(|error| format!("runtime build: {error}"))?;
        let (agent, events) = runtime
            .spawn()
            .session_id(ROOT)
            .backend::<crate::antigravitydurable::Gemini>()
            .model(MODEL)
            .build()
            .await
            .map_err(|error| format!("deferred facts-only parent: {error}"))?;
        drop(events);
        return Ok(Parent {
            _deferred: Some(runtime),
            _quiet: None,
            agent,
            handle: None,
        });
    }
    let slot = Arc::new(nanocode_sync::Slot::default());
    let kept = Arc::clone(&slot);
    let tooled = Arc::clone(shared);
    let runtime = nanocode::Nanocode::builder()
        .tools_factory(move |handle| {
            if handle.session_id() == ROOT {
                kept.put(handle.clone());
            }
            catalog(&tooled)
        })
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .durability(sessions)
        .google(harness(shared, hold))
        .for_backend::<crate::antigravitydurable::Gemini>()
        .model(MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    let (agent, events) = runtime
        .spawn()
        .session_id(ROOT)
        .build()
        .await
        .map_err(|error| format!("facts-only parent: {error}"))?;
    drop(events);
    Ok(Parent {
        _deferred: None,
        _quiet: Some(runtime),
        agent,
        handle: slot.take(),
    })
}

async fn parent_turns(
    gates: &Arc<GateFacts>,
    shared: &Shared,
    parent: &Agent,
) -> Result<(), String> {
    let after = parent_turn(gates, shared, parent, (PARENT_PROMPT, PARENT_TURN), 0).await?;
    if shared.compact {
        parent_turn(gates, shared, parent, (PARENT_AGAIN, PARENT_AGAIN_TURN), after).await?;
    }
    Ok(())
}

async fn parent_turn(
    gates: &Arc<GateFacts>,
    shared: &Shared,
    parent: &Agent,
    (text, turn): (&str, &str),
    after: u64,
) -> Result<u64, String> {
    let log = gates.scoped(ROOT, false);
    let request = PromptRequest::new(text).request_id(turn);
    let value = serde_json::value::to_raw_value(&request.prompt)
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    let prompted = facts::prompted(turn, value)
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    let after = facts::append(&*log, after, facts::stored(prompted))
        .await
        .map_err(|error| format!("parent turn prompt: {error}"))?;
    parent
        .prompt(request)
        .await
        .map_err(|error| format!("parent turn: {error}"))?
        .result()
        .await
        .map_err(|error| format!("parent turn result: {error}"))?;
    let closed = facts::finished(turn, after, Outcome::Completed)
        .map_err(|error| format!("parent turn close: {error}"))?;
    match facts::append(&*log, after, closed).await {
        Ok(seq) => Ok(seq),
        Err(_) => {
            shared.unclosed.fetch_add(1, Ordering::AcqRel);
            Ok(after)
        }
    }
}

async fn opened(
    gates: &Arc<GateFacts>,
    shared: &Arc<Shared>,
    parent: &Parent,
    reopened: bool,
) -> Result<Agent, String> {
    let (child, _) = match (shared.arm, reopened) {
        (Arm::Fork, false) => {
            parent_turns(gates, shared, &parent.agent).await?;
            parent
                .agent
                .fork(nanocode::ForkRequest::latest())
                .await
                .map_err(|error| format!("fork the facts-only parent: {error}"))?
        }
        (Arm::Batch, false) => {
            let handle = parent
                .handle
                .as_ref()
                .ok_or("the facts-only parent built no tools for its own session")?;
            let mut spawned = handle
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
                Some(model) => options
                    .harness_model(nanocode::antigravity::AntigravityHarness::selection(model)),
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

async fn refolded(memory: MemoryGates, session: &str) -> Result<Vec<u8>, String> {
    let facts = GateFacts::new(config(Arc::new(memory)));
    nanocode_durability_core::fold_facts::<AntigravityFold>(&*facts.log(session))
        .await
        .map_err(|error| format!("fold the child's gate log: {error}"))?
        .request()
        .map_err(|error| format!("render the child's gate log: {error}"))
}

async fn kept_matches(memory: &MemoryGates, session: &str) -> Result<(), String> {
    let gated = Session::new(session);
    if memory
        .snapshot(&gated)
        .await
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(());
    }
    let kept = refolded(memory.copied(), session).await?;
    let plain = memory.copied();
    plain
        .put_snapshot(&gated, &[])
        .await
        .map_err(|error| error.to_string())?;
    let plain = refolded(plain, session).await?;
    if kept != plain {
        let at = first_difference(
            &String::from_utf8_lossy(&kept),
            &String::from_utf8_lossy(&plain),
        );
        return Err(format!(
            "antigravity_children_snapshot: the child resumed from its fold snapshot renders a request that differs from the full fold's at byte {at} of {} and {}",
            kept.len(),
            plain.len()
        ));
    }
    Ok(())
}

async fn child(
    memory: Arc<MemoryGates>,
    shared: Arc<Shared>,
    hold: Option<usize>,
    turns: std::ops::Range<u64>,
    prompted: Option<u64>,
    reopened: bool,
) -> Result<(), String> {
    let store = Arc::clone(&memory);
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
    if !reopened {
        child
            .shutdown()
            .await
            .map_err(|error| format!("shut the child down: {error}"))?;
        kept_matches(&store, &session).await?;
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
    compact: bool,
    reopened_model: Option<&'static str>,
}

impl Plan {
    fn shared(&self) -> Arc<Shared> {
        Arc::new(Shared {
            rounds: self.rounds.clone(),
            arm: self.arm,
            deferred: self.deferred,
            compact: self.compact,
            reopened_model: self.reopened_model,
            spawned: Atom::default(),
            reforked: Atom::default(),
            bodies: Atom::default(),
            runs: Atom::default(),
            unclosed: AtomicU64::new(0),
            writes: AtomicU64::new(0),
        })
    }
}

fn plan(run: &mut Run) -> Plan {
    let turns = run.rng.range(TURNS.0, TURNS.1);
    let rounds: Vec<u64> = (0..turns).map(|_| run.rng.below(ROUNDS)).collect();
    if rounds.iter().any(|&rounds| rounds > 0) {
        run.cover("antigravity_children_tool_rounds");
    }
    let arm = match run.rng.below(ARMS) {
        0 => Arm::Batch,
        1 => Arm::Fork,
        _ => Arm::Spawn,
    };
    match arm {
        Arm::Batch => run.cover("antigravity_children_batch"),
        Arm::Fork => run.cover("antigravity_children_fork"),
        Arm::Spawn => {}
    }
    let deferred = arm != Arm::Batch && run.rng.below(2) == 0;
    if deferred {
        run.cover("antigravity_children_deferred_parent");
    }
    let reopened_model = (run.rng.below(2) == 0).then_some(OTHER_MODEL);
    if reopened_model.is_some() {
        run.cover("antigravity_children_reopened_other_model");
    }
    let compact = arm == Arm::Fork && run.rng.below(4) != 0;
    if compact {
        run.cover("antigravity_children_compacting_parent");
    }
    Plan {
        turns,
        rounds,
        arm,
        deferred,
        compact,
        reopened_model,
    }
}

fn starts(bodies: &[String]) -> Vec<usize> {
    let mut seen = None;
    bodies
        .iter()
        .enumerate()
        .filter_map(|(at, body)| {
            let turn = position(&body_of(body)).map(|(turn, _)| turn);
            (turn != seen).then(|| {
                seen = turn;
                at
            })
        })
        .collect()
}

fn untimed(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let found = [TIME, EXECUTION, GENERATED]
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

fn judge_render(run: &mut Run, crashed: u64, resumed: &[String], wanted: &[String]) {
    run.checked(Invariant::D5);
    if let Some((at, (sent, wanted))) = resumed
        .iter()
        .map(|sent| untimed(sent))
        .zip(wanted.iter().map(|wanted| untimed(wanted)))
        .enumerate()
        .find(|(_, (sent, wanted))| sent != wanted)
    {
        let byte = first_difference(&sent, &wanted);
        run.fail(
            Invariant::D5,
            format!(
                "antigravity_children_resume_render: request {at} of the child reopened before turn {crashed} differs from the never-crashed child at byte {byte}: sent ...{}... wanted ...{}...",
                around(&sent, byte),
                around(&wanted, byte)
            ),
        );
    } else if resumed.len() != wanted.len() {
        run.fail(
            Invariant::D5,
            format!(
                "antigravity_children_resume_render: the child reopened before turn {crashed} sent {} requests where the never-crashed child sent {}",
                resumed.len(),
                wanted.len()
            ),
        );
    } else {
        run.cover("antigravity_children_reopened_with_history");
    }
}

fn judge_prompts(run: &mut Run, turns: u64, expected: &[String], bodies: &[String]) {
    for (what, sent) in [("never-crashed", expected), ("reopened", bodies)] {
        let Some(last) = sent.last() else {
            continue;
        };
        for turn in 0..turns {
            run.checked(Invariant::D2);
            let held = last.matches(&format!("{}\"", prompt(turn))).count()
                + last.matches(&format!("{}\\n", prompt(turn))).count()
                + last.matches(&format!("{}<", prompt(turn))).count();
            if held != 1 {
                run.fail(
                    Invariant::D2,
                    format!(
                        "antigravity_children_prompt_once: the {what} child's last request holds turn {turn}'s prompt {held} times"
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
                "antigravity_children_turn_closed: {unclosed} child turns could not log their close"
            ),
        );
    }
    run.checked(Invariant::D6);
    let writes = reference.writes.load(Ordering::Acquire) + live.writes.load(Ordering::Acquire);
    if writes > 0 {
        run.fail(
            Invariant::D6,
            format!(
                "antigravity_children_no_store_writes: the parent and child wrote {writes} times to the facts-only session store"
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
                "antigravity_children_tool_once: the child's tool call {turn}.{round} ran {times} times"
            ),
        );
    } else if runs.keys().ne(wanted_runs.keys()) {
        run.fail(
            Invariant::D3,
            format!(
                "antigravity_children_tool_once: the child ran tool calls {:?} where the never-crashed child ran {:?}",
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
        run.cover("antigravity_children_crash_between_turns");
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
    run.cover("antigravity_children_crash_in_model_call");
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

fn measure(run: &mut Run, plan: &Plan, memory: &MemoryGates) {
    if plan.arm == Arm::Fork {
        return;
    }
    let meter = memory.meter();
    run.count("antigravity_children_turns", plan.turns);
    run.count("antigravity_children_gate_bytes", meter.gate_bytes);
    run.count("antigravity_children_chunk_bytes", meter.chunk_bytes);
    run.count("antigravity_children_reference_appends", meter.appends);
}

fn judge_refork(run: &mut Run, arm: Arm, live: &Shared) {
    if arm != Arm::Fork {
        return;
    }
    run.checked(Invariant::D1);
    match live.reforked.read(Clone::clone) {
        Some(Err(error)) if error.contains("already holds history") => {
            run.cover("antigravity_children_fork_refused");
        }
        other => run.fail(
            Invariant::D1,
            format!(
                "antigravity_children_fork_refused: a fork onto the reopened fork's id, which holds history, answered {other:?}"
            ),
        ),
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
    measure(run, &plan, &unbroken);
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
    if before.len() != kept
        || before[..]
            .iter()
            .map(|body| untimed(body))
            .ne(expected[..kept].iter().map(|body| untimed(body)))
    {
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
    if let Err(error) = finished("the reopened child", epoch(seed, &clock, REOPENED, work)) {
        run.checked(Invariant::D5);
        run.fail(
            Invariant::D5,
            format!("antigravity_children_reopen: the child reopened before turn {crashed} did not resume: {error}"),
        );
        return Ok(());
    }
    let bodies = live.bodies.read(Clone::clone);
    judge_render(run, crashed, &bodies[kept..], &expected[resumed_from..]);
    judge_prompts(run, turns, &expected, &bodies);
    judge_refork(run, plan.arm, &live);
    judge_runs(run, &reference, &live);
    if plan.deferred {
        let work = super::real_claude_children::recorded(
            config(Arc::clone(&memory)),
            (ROOT, MARK),
            live.spawned.read(Clone::clone),
            (plan.arm == Arm::Fork, plan.compact),
        );
        match finished("the restarted session store", epoch(seed, &clock, RESTARTED, work)) {
            Ok(()) => run.cover("antigravity_children_recorded"),
            Err(error) => run.fail(Invariant::D1, error),
        }
    }
    run.count("antigravity_children_requests", bodies.len() as u64);
    run.count("antigravity_children_appends", memory.meter().appends);
    for body in &bodies {
        run.mix(untimed(body).as_bytes());
    }
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::AntigravityChildren(*mutation)));
    nanocode_backend_antigravity::sim::mutate(mutation.map_or(
        nanocode_backend_antigravity::sim::Mutation::None,
        Mutation::antigravity,
    ));
    let scenario = scenario(run);
    nanocode_backend_antigravity::sim::mutate(nanocode_backend_antigravity::sim::Mutation::None);
    if let Err(error) = scenario {
        run.fail(Invariant::D1, format!("antigravity_children: {error}"));
    }
}
