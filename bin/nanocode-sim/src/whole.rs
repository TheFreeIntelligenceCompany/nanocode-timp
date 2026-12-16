mod ownership;

use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    durability::{MemoryStore, SessionStore, TurnStatus},
};
use nanocode_gatelog::{Codec, MemoryGates};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, SharedGates, Window};
use serde_json::{Value, json};

use crate::{
    children::{ChildDisk, ChildFaults, ChildMutation, Host, SimChildren},
    executor::{Clock, Ended, Executor, Task},
    httpd::{Connector, HttpFaults, HttpServer, WireMutation},
    network::{Network, NetworkFaults, Transport},
    rng::Rng,
    server::{CHILD_MARK, EFFECT_TOOL, final_text, root_prompt, word_after},
    sqlstore::SimSql,
    world::{World, WorldCounts},
};

pub const ROOTS_MAX: u64 = 2;
pub const TURNS_MAX: u64 = 3;
pub const CRASHES_MAX: u64 = 3;
pub const CRASH_HORIZON_MS: u64 = 120_000;
pub const STOP_AFTER_MS_MAX: u64 = 60_000;
pub const STOP_PPM: u64 = 200_000;
pub const HIBERNATION_PPM: u64 = 500_000;
pub const RESIDENT_MAX: u64 = 4;
pub const SETTLE_DEADLINE: Duration = Duration::from_secs(1_800);
pub const SETTLE_POLL: Duration = Duration::from_secs(1);
pub const RESUBMITS_MAX: u64 = 8;
pub const RESUBMIT_DELAY: Duration = Duration::from_secs(5);
pub const CANCEL_TURN_PPM: u64 = 300_000;
pub const CANCEL_POLL: Duration = Duration::from_millis(100);
const FORCED_CANCEL_WAIT: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const ENDPOINT: &str = "http://model.sim/v1";
const MESSAGES_URL: &str = "http://model.sim/v1/messages";
const EPOCHS_MAX: u64 = CRASHES_MAX + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreKind {
    Memory,
    Sql,
    GateLog,
}

impl StoreKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "memory" => Some(Self::Memory),
            "sql" => Some(Self::Sql),
            "log" | "gatelog" => Some(Self::GateLog),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Sql => "sql",
            Self::GateLog => "log",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WireKind {
    #[default]
    Transport,
    Http,
}

impl WireKind {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "transport" => Some(Self::Transport),
            "http" => Some(Self::Http),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Http => "http",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChildMode {
    #[default]
    Local,
    Remote,
}

impl ChildMode {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "local" => Some(Self::Local),
            "remote" => Some(Self::Remote),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WholeOptions {
    pub store: Option<StoreKind>,
    pub calm: bool,
    pub verbose: bool,
    pub wire: WireKind,
    pub mutation: WireMutation,
    pub children: ChildMode,
    pub child_mutation: ChildMutation,
    pub store_mutation: JournalMutation,
    pub deferred_start: bool,
    pub child_cancel_unsent_once: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalMutation {
    None,
    SubagentJournalKeepsRevision,
    CellJournalKeepsHead,
}

impl JournalMutation {
    const ALL: [Self; 2] = [Self::SubagentJournalKeepsRevision, Self::CellJournalKeepsHead];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SubagentJournalKeepsRevision => "subagent_journal_keeps_revision",
            Self::CellJournalKeepsHead => "cell_journal_keeps_head",
        }
    }

    pub fn names() -> String {
        Self::ALL.map(Self::name).join("|")
    }

    const fn journal(self) -> nanocode_durability::sim::Mutation {
        match self {
            Self::None => nanocode_durability::sim::Mutation::None,
            Self::SubagentJournalKeepsRevision => {
                nanocode_durability::sim::Mutation::SubagentJournalKeepsRevision
            }
            Self::CellJournalKeepsHead => nanocode_durability::sim::Mutation::CellJournalKeepsHead,
        }
    }
}

impl Default for WholeOptions {
    fn default() -> Self {
        Self {
            store: None,
            calm: false,
            verbose: false,
            wire: WireKind::Transport,
            mutation: WireMutation::None,
            children: ChildMode::Local,
            child_mutation: ChildMutation::None,
            store_mutation: JournalMutation::None,
            deferred_start: false,
            child_cancel_unsent_once: false,
        }
    }
}

enum Wire {
    Transport(Arc<Network>),
    Http(Arc<HttpServer>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Never,
    Cancel,
    Close,
}

struct Shape {
    stop: Stop,
    stop_after: Duration,
    hibernation: Option<usize>,
    roots: u64,
    turns: u64,
    store: StoreKind,
    crashes: Vec<u64>,
    faults: NetworkFaults,
    http_faults: HttpFaults,
    wire: WireKind,
    cancel_turn: Option<(u64, u64)>,
    children: ChildMode,
    child_faults: ChildFaults,
}


impl Shape {
    fn of(seed: u64, options: WholeOptions) -> Self {
        let mut rng = Rng::derive(seed, "whole-shape");
        let roots = rng.range(1, ROOTS_MAX);
        let turns = rng.range(1, TURNS_MAX);
        let store = options.store.unwrap_or_else(|| match options.children {
            ChildMode::Remote => StoreKind::GateLog,
            ChildMode::Local if rng.chance(crate::rng::PPM / 2) => StoreKind::Memory,
            ChildMode::Local => StoreKind::Sql,
        });
        let crashes = match store {
            StoreKind::Memory => Vec::new(),
            StoreKind::Sql | StoreKind::GateLog => {
                let count = rng.range(0, CRASHES_MAX);
                let mut crashes: Vec<u64> = (0..count)
                    .map(|_| rng.range(0, CRASH_HORIZON_MS) * 1_000_000)
                    .collect();
                crashes.sort_unstable();
                crashes
            }
        };
        let stop = if rng.chance(STOP_PPM) {
            Stop::Cancel
        } else if rng.chance(STOP_PPM) {
            Stop::Close
        } else {
            Stop::Never
        };
        let stop_after = Duration::from_millis(rng.range(0, STOP_AFTER_MS_MAX));
        let hibernation = rng.chance(HIBERNATION_PPM).then(|| {
            usize::try_from(rng.range(0, RESIDENT_MAX)).expect("a resident bound fits in usize")
        });
        let mut cancels = Rng::derive(seed, "whole-cancel");
        let cancel_turn = cancels
            .chance(CANCEL_TURN_PPM)
            .then(|| (cancels.range(0, roots - 1), cancels.range(0, turns - 1)));
        let forced = options.child_cancel_unsent_once;
        let (crashes, stop, cancel_turn) = if forced {
            (Vec::new(), Stop::Cancel, None)
        } else {
            (crashes, stop, cancel_turn)
        };
        Self {
            stop,
            stop_after,
            hibernation,
            roots,
            turns,
            store,
            crashes,
            faults: NetworkFaults::of(seed, options.calm),
            http_faults: HttpFaults::of(seed, options.calm),
            wire: options.wire,
            cancel_turn,
            children: options.children,
            child_faults: if forced {
                ChildFaults::cancel_unsent_once(seed)
            } else {
                ChildFaults::of(seed, options.calm)
            },
        }
    }

    fn describe(&self) -> String {
        format!(
            "scenario=runtime wire={} children={} stop={:?} stop_after_ms={} resident<={:?} roots={} turns={} store={} crashes_ms={:?} calm_network={} cancel_turn={:?}{}",
            self.wire.name(),
            self.children.name(),
            self.stop,
            self.stop_after.as_millis(),
            self.hibernation,
            self.roots,
            self.turns,
            self.store.name(),
            self.crashes
                .iter()
                .map(|at| at / 1_000_000)
                .collect::<Vec<_>>(),
            match self.wire {
                WireKind::Transport => self.faults.calm(),
                WireKind::Http => self.http_faults.calm(),
            },
            self.cancel_turn,
            match self.children {
                ChildMode::Local => String::new(),
                ChildMode::Remote => format!(
                    " child_crashes_ms={:?} kill_after_ms={} calm_children={} queued_spawns={} volatile_children={}",
                    self.child_faults
                        .crashes
                        .iter()
                        .map(|at| at / 1_000_000)
                        .collect::<Vec<_>>(),
                    self.child_faults.kill_after.as_millis(),
                    self.child_faults.calm(),
                    self.child_faults.queued_spawns,
                    self.child_faults.volatile
                ),
            }
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WholeStats {
    pub seeds: u64,
    pub crashes: u64,
    pub epochs: u64,
    pub turns: u64,
    pub failed_turns: u64,
    pub world: WorldCounts,
}

impl WholeStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.crashes += other.crashes;
        self.epochs += other.epochs;
        self.turns += other.turns;
        self.failed_turns += other.failed_turns;
        self.world.requests += other.world.requests;
        self.world.effects += other.world.effects;
        self.world.acked += other.world.acked;
        self.world.spawned += other.world.spawned;
        self.world.submitted += other.world.submitted;
        self.world.waits += other.world.waits;
        self.world.faults += other.world.faults;
        self.world.connections += other.world.connections;
        self.world.reuses += other.world.reuses;
        self.world.child_crashes += other.world.child_crashes;
        self.world.child_model_calls += other.world.child_model_calls;
        self.world.hedges += other.world.hedges;
    }
}

pub struct WholeOutcome {
    pub lines: Vec<String>,
    pub digest: u64,
    pub wrong: Option<String>,
    pub stats: WholeStats,
    pub shape: String,
}

struct EffectTool(Arc<World>);

impl nanocode::FunctionHandler for EffectTool {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let key = input
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| "sim_effect needs a key".to_owned())?;
            self.0.effect(key);
            Ok(json!({"applied": key}))
        })
    }
}

fn tools(world: &Arc<World>, parts: Option<&GateLogParts>) -> Tools {
    let builder = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            EFFECT_TOOL,
            "Apply a simulated external effect once",
            json!({"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]}),
            Arc::new(EffectTool(Arc::clone(world))),
        ));
    let builder = match parts {
        Some(parts) => builder
            .effect_gate(Arc::clone(&parts.gate))
            .cell_journals(parts.journals.clone()),
        None => builder,
    };
    builder.build().expect("the simulated tools build")
}

struct GateLogParts {
    gate: Arc<dyn nanocode_tool_host::effects::EffectGate>,
    journals: nanocode_tool_host::code_mode::CellJournals,
    #[allow(dead_code)]
    facts: Arc<GateFacts>,
}

struct NoEffects;
impl nanocode_gates::Tools for NoEffects {
    fn effect(&self, _tool: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::External
    }
}

struct Durable {
    kind: StoreKind,
    sql: Option<SimSql>,
    gates: Arc<MemoryGates>,
    folded: Arc<nanocode_sync::Atom<Option<Vec<u8>>>>,
    keeps_stale: bool,
    region: Arc<nanocode_sync::Atom<Option<Vec<u8>>>>,
    skips_clear: bool,
    deferred_start: bool,
}

struct SimRegion {
    folded: Arc<nanocode_sync::Atom<Option<Vec<u8>>>>,
    keeps_stale: bool,
    pending: Arc<nanocode_sync::Atom<bool>>,
    region: Arc<nanocode_sync::Atom<Option<Vec<u8>>>>,
    skips_clear: bool,
    world: Arc<World>,
}

impl nanocode::claude::RootRegion for SimRegion {
    fn adopted(&self, fresh: bool) {
        self.world
            .trace(&format!("adopted the mapped root request fresh={fresh}"));
        self.pending.set(false);
    }

    fn store(&self, region: Option<Vec<u8>>) {
        if self.skips_clear && region.is_none() {
            return;
        }
        self.folded.set(region.clone());
        if !(self.keeps_stale && self.region.get().is_some()) {
            self.region.set(region);
        }
    }
}

impl Durable {
    async fn session_store(
        &self,
    ) -> Result<(SessionStore, Option<GateLogParts>), String> {
        let store = match self.kind {
            StoreKind::Memory => MemoryStore::new()
                .map_err(|error| format!("MemoryStore::new failed: {error}"))
                .and_then(|store| {
                    nanocode::session_store(store)
                        .map_err(|error| format!("session store: {error}"))
                }),
            StoreKind::Sql => nanocode::session_store(self.sql.as_ref().expect("a sql seed has a sql store").store())
            .map_err(|error| format!("session store: {error}")),
            StoreKind::GateLog => {
                let facts = Arc::new(GateFacts::new(GateConfig {
                    store: Arc::clone(&self.gates) as SharedGates,
                    policy: nanocode_gates::Policy {
                        codec: Codec::Plain,
                        at_risk: Default::default(),
                        seen: Window::Turns(8),
                        thinking: nanocode_gatelog::ThinkingRetention::Session,
                    },
                    extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
                    tools: Arc::new(NoEffects),
                    workspace: None,
                }).pin_model_boundaries());
                let gate: Arc<dyn nanocode_tool_host::effects::EffectGate> = Arc::clone(&facts) as _;
                let journals = facts.cell_journals()
                    .map(|cells| nanocode_tool_host::code_mode::CellJournals::with_sink(cells))
                    .unwrap_or_default();
                let store = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
                    .map_err(|error| format!("session store: {error}"))?;
                return Ok((self.started(store), Some(GateLogParts { gate, journals, facts })));
            }
        };
        store.map(|store| (self.started(store), None))
    }

    const fn started(&self, store: SessionStore) -> SessionStore {
        if self.deferred_start {
            store.with_deferred_start()
        } else {
            store
        }
    }
}

struct Remote {
    seed: u64,
    clock: Arc<Clock>,
    disk: Arc<ChildDisk>,
    faults: ChildFaults,
    mutation: ChildMutation,
}

impl Remote {
    fn children(&self, epoch: u64, world: &Arc<World>) -> Arc<SimChildren> {
        SimChildren::new(
            self.seed,
            epoch,
            Arc::clone(&self.clock),
            Arc::clone(&self.disk),
            Arc::clone(world),
            self.faults.clone(),
            self.mutation,
        )
    }
}

type Listing = Vec<(String, Vec<String>)>;

fn claude(wire: &Wire) -> Result<ClaudeClient, String> {
    match wire {
        Wire::Transport(network) => {
            Ok(
                ClaudeClient::messages_api(ENDPOINT, "sk-sim", CONNECT_TIMEOUT, IDLE_TIMEOUT)
                    .map_err(|error| format!("claude client: {error}"))?
                    .with_transport(Transport(Arc::clone(network))),
            )
        }
        Wire::Http(server) => {
            let builder = nanocode_http::Client::builder()
                .no_proxy()
                .connect_timeout(CONNECT_TIMEOUT)
                .default_headers(nanocode_http::accept_encoding(
                    nanocode_http::header::HeaderMap::new(),
                ))
                .connector(Connector(Arc::clone(server)));
            let builder = match server.mutation() {
                WireMutation::NoReadTimeout => builder,
                _ => builder.read_timeout(IDLE_TIMEOUT),
            };
            let http = builder
                .build()
                .map_err(|error| format!("http client: {error}"))?;
            Ok(ClaudeClient::new(http, MESSAGES_URL, "sk-sim"))
        }
    }
}

pub const WORKSPACE: &str = "/nonexistent/nanocode-sim";

fn codex(world: &Arc<World>) -> Result<nanocode::CodexHarness, String> {
    let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(ENDPOINT)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexUnreachable(Arc::clone(world)))
        .model(nanocode::codex::Model::Luna)
        .build()
        .map_err(|error| format!("openai client: {error}"))?;
    Ok(nanocode::CodexHarness::new(openai))
}

struct CodexUnreachable(Arc<World>);

impl nanocode::http::Layer for CodexUnreachable {
    fn send<'a>(
        &'a self,
        _request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        self.0.wrong(
            "remote_cross_family_native: a Codex child of a runtime with a child host ran in the parent"
                .to_owned(),
        );
        Box::pin(async {
            Err(nanocode::http::Error::new(
                "a Codex child of this runtime runs on its child host only",
            ))
        })
    }
}

fn runtime(
    store: SessionStore,
    parts: Option<&GateLogParts>,
    claude: ClaudeClient,
    world: &Arc<World>,
    children: Option<&Arc<SimChildren>>,
) -> Result<Nanocode, String> {
    let hedging = Arc::new(nanocode::hedge::Hedging::new(
        nanocode::hedge::HedgePolicy::DEFAULT,
    ));
    let claude = nanocode::ClaudeHarness::new(claude)
        .configure(move |builder| Ok(builder.hedging(Arc::clone(&hedging))));
    let builder = Nanocode::builder()
        .claude(claude)
        .openai(codex(world)?)
        .tools(tools(world, parts))
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(PathBuf::from(WORKSPACE));
    let builder = match parts {
        // The runtime has to own the very store the sim opens and reads sessions with:
        // gates() would build a second store over the same facts, and every
        // open_loaded_owned after a restart would be refused as a different store.
        // The sim reports a turn running once prompt() returns and keeps no
        // durable copy of its prompt, so it has each started turn's prompt
        // written before prompt() returns.
        Some(parts) => builder
            .durability(store)
            .gate_turns(Arc::clone(&parts.facts))
            .acknowledge_started_turns(),
        None => builder.durability(store),
    };
    let builder = match crate::boardagents::plane() {
        Some(plane) => builder.subagent_coordination(plane),
        None => builder,
    };
    let builder = match children {
        Some(children) => builder.child_host(Host(Arc::clone(children))),
        None => builder,
    };
    let runtime = builder
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    if let Some(children) = children {
        children.attach(
            runtime
                .remote_children()
                .ok_or_else(|| "a runtime with a child host has no remote children".to_owned())?,
        );
        if children.queued_spawns() {
            runtime
                .subagents()
                .ok_or_else(|| "a runtime with a child host has no subagents".to_owned())?
                .set_queued_spawns(true);
        }
        children.start();
    }
    Ok(runtime)
}

fn session_of(root: u64) -> String {
    format!("sim-root-{root}")
}

fn label_of(root: u64) -> String {
    format!("r{root}")
}

struct Client {
    failed: RefCell<Vec<(String, u64)>>,
    flushes: bool,
    stopped: std::cell::Cell<bool>,
}

async fn open_root(
    runtime: &Nanocode,
    store: &SessionStore,
    root: u64,
    epoch: u64,
    world: &World,
) -> Result<nanocode::Agent, String> {
    let session = session_of(root);
    if epoch > 0 {
        let opened = if (root + epoch) % 2 == 1 {
            match store.load(&session).await {
                Ok(stored) => runtime
                    .open_loaded_owned(store, stored)
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            }
        } else {
            runtime
                .open_session(&session)
                .await
                .map_err(|error| error.to_string())
        };
        match opened {
            Ok((agent, _events)) => {
                world.trace(&format!("opened {session}"));
                if let Some(control) = runtime.subagents() {
                    control.await_restored(&agent, &session).await;
                }
                return Ok(agent);
            }
            Err(error) => world.trace(&format!("open {session} failed: {error}")),
        }
    }
    let (agent, _events) = runtime
        .spawn()
        .backend::<nanocode::Claude>()
        .model(nanocode::ClaudeModel::Haiku55)
        .session_id(session.clone())
        .build()
        .await
        .map_err(|error| format!("spawn {session}: {error}"))?;
    world.trace(&format!("spawned {session}"));
    Ok(agent)
}

async fn acknowledge(
    agent: &nanocode::Agent,
    store: &SessionStore,
    flushes: bool,
    label: &str,
    turn: u64,
) -> Result<(), String> {
    agent
        .flush()
        .await
        .map_err(|error| format!("{label} flush after turn {turn}: {error}"))?;
    if flushes {
        store
            .flush()
            .await
            .map_err(|error| format!("{label} store flush after turn {turn}: {error}"))?;
    }
    Ok(())
}

async fn check_acked(store: &SessionStore, root: u64, world: &World) {
    let label = label_of(root);
    let session = session_of(root);
    for turn in world.acked(&label).into_keys() {
        let status = stored_status(store, &session, &format!("turn-{turn}")).await;
        if !matches!(status, Some(TurnStatus::Completed)) {
            world.wrong(format!(
                "acked_turn_lost: {label} turn {turn} was acknowledged and is {status:?} after a restart"
            ));
        }
    }
    for turn in world.started(&label) {
        if !world.acked(&label).contains_key(&turn) {
            let status = stored_status(store, &session, &format!("turn-{turn}")).await;
            if status.is_none() {
                world.wrong(format!(
                    "acked_turn_lost: {label} turn {turn} was started but is not in the store after a restart"
                ));
            }
        }
    }
}

async fn submit(
    agent: &nanocode::Agent,
    store: &SessionStore,
    flushes: bool,
    label: &str,
    turn: u64,
    cancel: bool,
    world: &World,
) -> Result<String, String> {
    let request_id = format!("turn-{turn}");
    world.start_turn(label, turn);
    let submitted = agent
        .prompt(PromptRequest::new(root_prompt(label, turn)).request_id(&request_id))
        .await;
    let running = submitted.map_err(|error| error.to_string())?;
    if !cancel {
        return running
            .result()
            .await
            .map(|result| result.final_message().to_owned())
            .map_err(|error| error.to_string());
    }
    let control = running.control();
    let done = std::cell::Cell::new(false);
    let cancelled = std::cell::Cell::new(false);
    let result = async {
        let result = running.result().await;
        done.set(true);
        result
    };
    let canceller = async {
        while !done.get() {
            if world.saw(label, turn) {
                world.trace(&format!("cancel {label} turn {turn}"));
                cancelled.set(control.cancel().await.is_ok());
                return;
            }
            nanocode_platform::sleep(CANCEL_POLL).await;
        }
    };
    let (result, ()) = nanocode_sync::future::join(result, canceller).await;
    match result {
        Ok(result) => Ok(result.final_message().to_owned()),
        Err(nanocode::NanocodeError::TurnCancelled) if cancelled.get() => {
            acknowledge(agent, store, flushes, label, turn).await?;
            world.cancelled(label, turn);
            Err(nanocode::NanocodeError::TurnCancelled.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

async fn stored_status(
    store: &SessionStore,
    session: &str,
    request_id: &str,
) -> Option<TurnStatus> {
    store
        .turn(session, request_id)
        .await
        .ok()
        .flatten()
        .map(|turn| turn.status)
}

async fn run_turn(
    agent: &nanocode::Agent,
    store: &SessionStore,
    flushes: bool,
    label: &str,
    turn: u64,
    cancel: bool,
    world: &World,
) -> Result<String, String> {
    let session = agent.session_id().to_owned();
    let request_id = format!("turn-{turn}");
    let mut attempt = 0;
    loop {
        world.trace(&format!("submit {label} {request_id} attempt {attempt}"));
        let error = match submit(
            agent,
            store,
            flushes,
            label,
            turn,
            cancel && attempt == 0,
            world,
        )
        .await
        {
            Ok(text) => return Ok(text),
            Err(error) => error,
        };
        let status = stored_status(store, &session, &request_id).await;
        world.trace(&format!(
            "{label} turn {turn} attempt {attempt} failed ({status:?}): {error}"
        ));
        if !matches!(status, Some(TurnStatus::Pending)) || attempt >= RESUBMITS_MAX {
            return Err(error);
        }
        attempt += 1;
        nanocode_platform::sleep(RESUBMIT_DELAY).await;
    }
}

const SSE_GARBLED: [&str; 2] = ["invalid UTF-8 SSE line", "expected message_start"];

async fn run_root(
    runtime: &Nanocode,
    store: &SessionStore,
    shape: &Shape,
    root: u64,
    epoch: u64,
    world: &World,
    client: &Client,
) -> Result<nanocode::Agent, String> {
    let agent = open_root(runtime, store, root, epoch, world).await?;
    if epoch > 0 {
        check_acked(store, root, world).await;
    }
    let label = label_of(root);
    for turn in 0..shape.turns {
        if world.acked(&label).contains_key(&turn)
            || client.failed.borrow().contains(&(label.clone(), turn))
        {
            continue;
        }
        let cancel = shape.cancel_turn == Some((root, turn)) && !client.stopped.get();
        match run_turn(&agent, store, client.flushes, &label, turn, cancel, world).await {
            Ok(text) => {
                acknowledge(&agent, store, client.flushes, &label, turn).await?;
                if text != final_text(&label, turn) {
                    world.wrong(format!(
                        "{label} turn {turn} answered {text:?}, not the model's final text"
                    ));
                }
                world.ack(&label, turn, &text);
            }
            Err(error) => {
                world.trace(&format!("{label} turn {turn} failed: {error}"));
                if SSE_GARBLED.iter().any(|garbled| error.contains(garbled)) {
                    world.wrong(format!(
                        "sse_garbled: {label} turn {turn} failed on bytes the server never sent as SSE: {error}"
                    ));
                }
                client.failed.borrow_mut().push((label.clone(), turn));
            }
        }
    }
    Ok(agent)
}

async fn settle(
    runtime: &Nanocode,
    store: &SessionStore,
    shape: &Shape,
    world: &World,
) -> Result<(), String> {
    let started = nanocode_platform::now();
    for root in 0..shape.roots {
        let session = session_of(root);
        let mut retries = 0;
        loop {
            match runtime.settle(&session).await {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) if lost_before(&mut retries) => {
                    world.trace(&format!(
                        "settle {session} retried after a lost journal write: {error}"
                    ));
                }
                Err(error) => return Err(format!("settle {session}: {error}")),
            }
            if nanocode_platform::now().duration_since(started) >= SETTLE_DEADLINE {
                let activity = match runtime.subagents() {
                    Some(control) => format!("{:?}", control.activity(&session).await),
                    None => "no subagents".to_owned(),
                };
                let pending = runtime.pending_turns(&session).await;
                let turns = store.load(&session).await.map(|stored| {
                    stored
                        .turns
                        .iter()
                        .map(|turn| format!("{}={:?}", turn.id, turn.status))
                        .collect::<Vec<_>>()
                });
                return Err(format!(
                    "{session} did not settle within {} s of virtual time: activity {activity}, pending turns {pending:?}, stored turns {turns:?}",
                    SETTLE_DEADLINE.as_secs()
                ));
            }
            nanocode_platform::sleep(SETTLE_POLL).await;
        }
        world.trace(&format!("settled {session}"));
    }
    Ok(())
}

fn lost_before(retries: &mut u32) -> bool {
    if crate::sqlstore::journal_losses() == 0 || *retries >= LOST_JOURNAL_RETRIES {
        return false;
    }
    *retries += 1;
    true
}

const LOST_JOURNAL_RETRIES: u32 = 8;

async fn stop(
    runtime: &Nanocode,
    shape: &Shape,
    world: &World,
    client: &Client,
) -> Result<(), String> {
    if shape.stop == Stop::Never || client.stopped.get() {
        return Ok(());
    }
    match world.cancel_target() {
        Some(prefix) => held(world, &prefix).await,
        None => nanocode_platform::sleep(shape.stop_after).await,
    }
    if client.stopped.replace(true) {
        return Ok(());
    }
    let Some(control) = runtime.subagents() else {
        return Ok(());
    };
    for root in 0..shape.roots {
        let session = session_of(root);
        world.trace(&format!("{:?} {session}", shape.stop));
        match shape.stop {
            Stop::Cancel => control.cancel_all(&session).await,
            Stop::Close => {
                let mut retries = 0;
                loop {
                    match control.close_all(&session).await {
                        Ok(()) => break,
                        Err(error) if lost_before(&mut retries) => world.trace(&format!(
                            "close_all {session} retried after a lost journal write: {error}"
                        )),
                        Err(error) => return Err(format!("close_all {session}: {error}")),
                    }
                }
            }
            Stop::Never => {}
        }
        world.trace(&format!("{:?} {session} returned", shape.stop));
    }
    Ok(())
}

async fn held(world: &World, prefix: &str) {
    let started = nanocode_platform::now();
    while !world.holds(prefix) {
        if nanocode_platform::now().duration_since(started) >= FORCED_CANCEL_WAIT {
            world.trace(&format!(
                "no child of {prefix} was held for the forced cancel"
            ));
            return;
        }
        nanocode_platform::sleep(CANCEL_POLL).await;
    }
}

async fn settled(runtime: &Nanocode, shape: &Shape, world: &World) -> Result<(), String> {
    let Some(control) = runtime.subagents() else {
        return Ok(());
    };
    for root in 0..shape.roots {
        let session = session_of(root);
        let mut retries = 0;
        let listed = loop {
            match control.agents(&session).await {
                Ok(listed) => break listed,
                Err(error) if lost_before(&mut retries) => world.trace(&format!(
                    "the directory of {session} retried after a lost journal write: {error}"
                )),
                Err(error) => {
                    return Err(format!(
                        "the directory of {session} did not answer: {error}"
                    ));
                }
            }
        };
        for entry in listed {
            world.trace(&format!(
                "{session} agent {} {:?}",
                entry.agent_id,
                std::mem::discriminant(&entry.status)
            ));
            if entry.status.is_active() {
                return Err(format!(
                    "{session} agent {} is {:?} after its root settled",
                    entry.agent_id, entry.status
                ));
            }
            if shape.stop == Stop::Never
                && shape.cancel_turn.is_none()
                && let Some(label) = word_after(&entry.task, CHILD_MARK)
                && world.receipted(label)
                && !matches!(&entry.status, nanocode::AgentStatus::Completed { output } if *output == json!(format!("{label} done")))
            {
                world.wrong(format!(
                    "receipted_child_lost: {session} agent {} ({label}) received an accepted submit_result receipt and ended {:?}",
                    entry.agent_id, entry.status
                ));
            }
        }
    }
    Ok(())
}

async fn listing(runtime: &Nanocode, shape: &Shape) -> Result<(Listing, BTreeSet<String>), String> {
    let Some(control) = runtime.subagents() else {
        return Ok((Vec::new(), BTreeSet::new()));
    };
    let mut listing = Vec::new();
    let mut completed = BTreeSet::new();
    for root in 0..shape.roots {
        let session = session_of(root);
        let mut retries = 0;
        let entries = loop {
            match control.agents(&session).await {
                Ok(entries) => break entries,
                Err(_) if lost_before(&mut retries) => {}
                Err(error) => {
                    return Err(format!(
                        "the directory of {session} did not answer: {error}"
                    ));
                }
            }
        };
        let mut lines = Vec::new();
        for entry in &entries {
            if matches!(entry.status, nanocode::AgentStatus::Completed { .. })
                && let Some(label) = word_after(&entry.task, CHILD_MARK)
            {
                completed.insert(label.to_owned());
            }
            lines.push(
                serde_json::to_string(entry).map_err(|error| {
                    format!("agent {} does not encode: {error}", entry.agent_id)
                })?,
            );
        }
        listing.push((session, lines));
    }
    Ok((listing, completed))
}

fn difference(before: &Listing, after: &Listing) -> Option<String> {
    for ((session, lines), (_, restored)) in before.iter().zip(after) {
        if let Some(at) =
            (0..lines.len().max(restored.len())).find(|at| lines.get(*at) != restored.get(*at))
        {
            return Some(format!(
                "{session} entry {at}: {:?} before the restart, {:?} after",
                lines.get(at),
                restored.get(at)
            ));
        }
    }
    (before.len() != after.len()).then(|| {
        format!(
            "{} roots before the restart, {} after",
            before.len(),
            after.len()
        )
    })
}

async fn verify(
    durable: &Durable,
    shape: &Shape,
    number: u64,
    wire: &Wire,
    world: &Arc<World>,
    remote: Option<&Remote>,
    before: Listing,
) -> Result<(), String> {
    world.trace(&format!("epoch {number} verifies the restart"));
    nanocode::claude::durability::forget_templates();
    let (store, parts) = durable.session_store().await?;
    let children = remote.map(|remote| remote.children(number, world));
    let runtime = runtime(
        store.clone(),
        parts.as_ref(),
        claude(wire)?,
        world,
        children.as_ref(),
    )?;
    let mut agents = Vec::new();
    for root in 0..shape.roots {
        agents.push(open_root(&runtime, &store, root, number, world).await?);
        check_acked(&store, root, world).await;
    }
    let (after, completed) = listing(&runtime, shape).await?;
    if shape.stop != Stop::Close
        && let Some(difference) = difference(&before, &after)
    {
        world.wrong(format!("remote_list_changed: {difference}"));
    }
    settle(&runtime, &store, shape, world).await?;
    if let Some(children) = &children {
        let runs = children.run_calls();
        if shape.stop != Stop::Close && runs > 0 {
            world.wrong(format!(
                "remote_restart_reran: the parent ran {runs} child turns after a restart of settled roots"
            ));
        }
        if shape.stop == Stop::Never
            && shape.cancel_turn.is_none()
            && let Some(lost) = children.lost(&completed)
        {
            world.wrong(format!("remote_turn_lost: {lost}"));
        }
        if shape.child_faults.cancel_unsent_once {
            let forced = children.forced_cancel();
            world.trace(&format!(
                "forced child cancel: unsent {} resent {}",
                forced.unsent, forced.resent
            ));
            if forced.unsent == 0 {
                world.wrong(
                    "child_cancel_unsent_missed: no child cancel reached the held child".to_owned(),
                );
            } else if forced.resent == 0 {
                world.wrong(
                    "child_cancel_unretried: a child cancel the host never received was not sent again"
                        .to_owned(),
                );
            }
        }
    }
    drop(agents);
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    world.trace("shut down");
    Ok(())
}

async fn epoch(
    durable: &Durable,
    shape: &Shape,
    epoch: u64,
    wire: &Wire,
    world: &Arc<World>,
    client: &Client,
    remote: Option<&Remote>,
) -> Result<Option<Listing>, String> {
    world.trace(&format!("epoch {epoch}"));
    ownership::check()
        .await
        .map_err(|error| format!("ownership: {error}"))?;
    nanocode::claude::durability::forget_templates();
    let (store, parts) = durable.session_store().await?;
    let children = remote.map(|remote| remote.children(epoch, world));
    let pending = Arc::new(nanocode_sync::Atom::new(false));
    let model = claude(wire)?.with_root_region(
        session_of(0),
        SimRegion {
            folded: Arc::clone(&durable.folded),
            keeps_stale: durable.keeps_stale,
            pending: Arc::clone(&pending),
            region: Arc::clone(&durable.region),
            skips_clear: durable.skips_clear,
            world: Arc::clone(world),
        },
    );
    if durable.region.get() != durable.folded.get() {
        world.wrong("the mapped root region differs from the folded root state".to_owned());
    }
    if let Some(region) = durable.region.get().as_deref() {
        model
            .prefetch_root_region(region)
            .await
            .map_err(|error| format!("mapped_root_region_invalid: {error}"))?;
        pending.set(true);
        world.trace("prefetched the mapped root request");
    }
    let runtime = runtime(
        store.clone(),
        parts.as_ref(),
        model,
        world,
        children.as_ref(),
    )?;
    if let (Some(control), Some(resident_max)) = (runtime.subagents(), shape.hibernation) {
        control.set_hibernation(true);
        control.set_max_resident(resident_max);
    }
    let roots = async {
        let mut agents = Vec::new();
        for root in 0..shape.roots {
            agents.push(run_root(&runtime, &store, shape, root, epoch, world, client).await?);
        }
        Ok::<_, String>(agents)
    };
    let (agents, stopped) =
        nanocode_sync::future::join(roots, stop(&runtime, shape, world, client)).await;
    let agents = agents?;
    stopped?;
    settle(&runtime, &store, shape, world).await?;
    settled(&runtime, shape, world).await?;
    if shape.stop == Stop::Never && shape.cancel_turn.is_none() && *pending.get() {
        world.wrong("the restored root never made the call its mapped root image made".to_owned());
    }
    if children.is_some() && durable.kind != StoreKind::Memory {
        let (before, _) = listing(&runtime, shape).await?;
        nanocode_platform::sleep(shape.child_faults.kill_after).await;
        world.trace("killed after the roots settled");
        drop(agents);
        return Ok(Some(before));
    }
    drop(agents);
    runtime
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    world.trace("shut down");
    Ok(None)
}

fn drop_spawned() {
    loop {
        let spawned = crate::host::spawned();
        if spawned.is_empty() {
            return;
        }
        drop(spawned);
    }
}

const JOURNAL_LOST_PPM_MAX: u64 = 1_000_000;

pub fn simulate(seed: u64, options: WholeOptions) -> WholeOutcome {
    if options.mutation == WireMutation::CloseByPrompt {
        nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::CloseByPrompt);
    }
    if options.mutation == WireMutation::ResumedOrderLost {
        nanocode_agent::backend::sim::mutate(nanocode_agent::backend::sim::Mutation::ResumedOrderLost);
    }
    if options.mutation == WireMutation::PromptUnacked {
        nanocode_agent::gate_log::sim::mutate(nanocode_agent::gate_log::sim::Mutation::PromptUnacked);
    }
    nanocode_agent::gate_log::sim::set_crash_window(CRASH_HORIZON_MS / (ROOTS_MAX * TURNS_MAX));
    if options.mutation == WireMutation::ReopenForgetsAgents {
        nanocode_board::sim::mutate(nanocode_board::sim::Mutation::ReopenForgetsAgents);
    }
    if options.child_mutation == ChildMutation::DeliveryFresh {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::DeliveryFresh);
    }
    if options.child_mutation == ChildMutation::CancelUnretried {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::CancelUnretried);
    }
    if options.child_mutation == ChildMutation::ConversationClaimed {
        nanocode_subagents::sim::mutate(
            nanocode_subagents::sim::Mutation::RemoteConversationClaimed,
        );
    }
    if options.child_mutation == ChildMutation::ResumeMessaged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::RemoteResumeMessaged);
    }
    if options.child_mutation == ChildMutation::TreeUnreopened {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsTreeUnreopened);
    }
    if options.child_mutation == ChildMutation::RemoteCallsUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsRemoteCallsUnlogged);
    }
    if options.child_mutation == ChildMutation::RemoteSendsUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsRemoteSendsUnlogged);
    }
    if options.child_mutation == ChildMutation::QueuedSpawnUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsQueuedSpawnUnlogged);
    }
    if options.child_mutation == ChildMutation::LastOutputDropped {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsLastOutputDropped);
    }
    if options.child_mutation == ChildMutation::DropUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsDropUnlogged);
    }
    if options.child_mutation == ChildMutation::RemoteCallsUnread {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsRemoteCallsUnread);
    }
    if options.child_mutation == ChildMutation::DispatchUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsDispatchUnlogged);
    }
    if options.child_mutation == ChildMutation::SettleUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsSettleUnlogged);
    }
    if options.child_mutation == ChildMutation::CutRerun {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsCutRerun);
    }
    if options.child_mutation == ChildMutation::CutUnlogged {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsCutUnlogged);
    }
    let shape = Shape::of(seed, options);
    if std::env::var_os("NANOCODE_SIM_POLLS").is_some() {
        eprintln!("RUN seed {seed}");
    }
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let world = World::new(Arc::clone(&clock), options.verbose);
    if shape.child_faults.cancel_unsent_once {
        world.target_cancel(format!("{}.t0.", label_of(0)));
    }
    nanocode_durability::sim::mutate(options.store_mutation.journal());
    crate::sqlstore::forget_journal_losses();
    let wire = match shape.wire {
        WireKind::Transport => Wire::Transport(Arc::new(Network::new(
            seed,
            Arc::clone(&world),
            shape.faults,
            options.mutation,
        ))),
        WireKind::Http => Wire::Http(Arc::new(HttpServer::new(
            seed,
            Arc::clone(&world),
            shape.http_faults,
            options.mutation,
            IDLE_TIMEOUT,
        ))),
    };
    let remote = (shape.children == ChildMode::Remote).then(|| Remote {
        seed,
        clock: Arc::clone(&clock),
        disk: ChildDisk::new(),
        faults: shape.child_faults.clone(),
        mutation: options.child_mutation,
    });
    let durable = Durable {
        folded: Arc::new(nanocode_sync::Atom::new(None)),
        keeps_stale: options.child_mutation == ChildMutation::RegionKeepsStale,
        region: Arc::new(nanocode_sync::Atom::new(None)),
        gates: Arc::new(MemoryGates::new()),
        skips_clear: options.child_mutation == ChildMutation::RegionSkipsClear,
        deferred_start: options.deferred_start,
        kind: shape.store,
        sql: (shape.store == StoreKind::Sql).then(|| {
            let lost = Rng::derive(seed, "whole journal lost").range(0, JOURNAL_LOST_PPM_MAX);
            SimSql::losing(seed, lost, &clock)
        }),
    };
    let client = Client {
        failed: RefCell::new(Vec::new()),
        flushes: options.mutation != WireMutation::AcksUnflushed,
        stopped: std::cell::Cell::new(false),
    };
    let mut crashes: VecDeque<u64> = shape.crashes.iter().copied().collect();
    let mut stats = WholeStats {
        seeds: 1,
        ..WholeStats::default()
    };
    let mut verdict = None;
    for number in 0..EPOCHS_MAX {
        stats.epochs += 1;
        let result = RefCell::new(None);
        let mut executor = Executor::new(
            Arc::clone(&clock),
            Rng::derive(seed, &format!("scheduler {number}")),
        );
        let task: Task<'_> = Box::pin(async {
            let outcome = epoch(
                &durable,
                &shape,
                number,
                &wire,
                &world,
                &client,
                remote.as_ref(),
            )
            .await;
            let audit = crate::boardagents::audit().await;
            result.replace(Some(
                outcome.and_then(|listing| audit.map_or(Ok(listing), Err)),
            ));
        });
        let crash_at = crashes.pop_front();
        world.begin_epoch(number);
        let ended = executor.run(vec![task], crash_at);
        drop(executor);
        drop_spawned();
        match (ended, result.into_inner()) {
            (Ended::Crashed, _) => {
                stats.crashes += 1;
                world.trace(&format!("crash in epoch {number}"));
            }
            (_, Some(outcome)) => {
                verdict = Some(outcome);
                break;
            }
            (Ended::Stuck, None) => {
                verdict = Some(Err(format!(
                    "epoch {number}: every task waits and no timer is set"
                )));
                break;
            }
            (Ended::Finished, None) => {
                verdict = Some(Err(format!("epoch {number} finished without a verdict")));
                break;
            }
        }
    }
    let verdict = match verdict {
        Some(Ok(Some(before))) => {
            stats.epochs += 1;
            let result = RefCell::new(None);
            world.begin_epoch(EPOCHS_MAX);
            let mut executor =
                Executor::new(Arc::clone(&clock), Rng::derive(seed, "scheduler verify"));
            let task: Task<'_> = Box::pin(async {
                let outcome = verify(
                    &durable,
                    &shape,
                    EPOCHS_MAX,
                    &wire,
                    &world,
                    remote.as_ref(),
                    before,
                )
                .await;
                let audit = crate::boardagents::audit().await;
                result.replace(Some(outcome.and_then(|()| audit.map_or(Ok(()), Err))));
            });
            let ended = executor.run(vec![task], None);
            drop(executor);
            drop_spawned();
            result.into_inner().unwrap_or_else(|| {
                Err(format!(
                    "the verification epoch ended {ended:?} without a verdict"
                ))
            })
        }
        Some(outcome) => outcome.map(drop),
        None => Err("the run never ended".to_owned()),
    };
    stats.world = world.counts();
    stats.failed_turns = u64::try_from(client.failed.borrow().len()).expect("a count fits in u64");
    stats.turns = shape.roots * shape.turns;
    let wrong = world.first_violation().or(verdict.err());
    WholeOutcome {
        lines: world.lines(),
        digest: world.digest(),
        wrong,
        stats,
        shape: shape.describe(),
    }
}

pub fn run_seed(seed: u64, options: WholeOptions) -> WholeOutcome {
    std::panic::catch_unwind(|| simulate(seed, options)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default();
        WholeOutcome {
            lines: Vec::new(),
            digest: 0,
            wrong: Some(format!("panic: {message}")),
            stats: WholeStats::default(),
            shape: String::new(),
        }
    })
}

pub fn divergence(first: &[String], second: &[String]) -> String {
    let at = first
        .iter()
        .zip(second)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| first.len().min(second.len()));
    format!(
        "first divergence at trace line {at}: {:?} then {:?}",
        first.get(at),
        second.get(at)
    )
}
