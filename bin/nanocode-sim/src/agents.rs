use std::{cell::RefCell, sync::Arc, time::Duration};

use nanocode::tool_contract::{Tool, ToolCollection, ToolContext, ToolInput};
use nanocode_agent_core::{AgentHandle, events::AgentEventKind};
use nanocode_board::{Board, NewTask, Op, Phase, TaskId};
use nanocode_code_mode::{
    CodeModeToolset, ToolOutput,
    code_mode::{CodeModeObserver, CodeModeRuntime},
    contract::DEFAULT_TOOL_OUTPUT_TOKENS,
    embedded::{HostFuture, OwnedToolContext},
};
use nanocode_dispatch::{Budgets, IntentState, Policy, Role};
use nanocode_dispatcher::{BRIEF, Dispatcher, Pool};
use nanocode_durability_core::{
    OwnedState, OwnerId, OwnerToken, StateStore, StoreError, StoreFuture, StoreRecord, StoredState,
};
use nanocode_subagents::{
    BoardAgents,
    AgentDirectoryEntry, AgentId, AgentStartReport, AgentStatus, AgentTask, Coordination,
    DEFAULT_MAX_SUBAGENTS, DISPATCH_LABEL, DISPATCH_POLL_MS, DISPATCH_ROLE, HostedView,
    MessagePriority, MessagePurpose, Registry, ScopedAgentUpdate, SubagentControl, SubagentPool,
};
use nanocode_sync::mpsc::UnboundedReceiver;
use nanocode_turnlog::{LogHost, MemoryLog};
use serde_json::Value;

use crate::{
    board::identity,
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
    scripted::{Counts, Ledger, Script, ScriptedFactory, ScriptedStore, simulated_model},
};

pub const CHILDREN_MIN: u64 = 1;
pub const CHILDREN_MAX: u64 = 64;
pub const RESIDENT_MAX: u64 = 4;
pub const TURN_STEPS_MAX: u64 = 8;
pub const STEP_LATENCY_MS_MIN: u64 = 50;
pub const STEP_LATENCY_MS_MAX: u64 = 20_000;
pub const RESTORE_LATENCY_MS_MAX: u64 = 2_000;
pub const SHUTDOWN_LATENCY_MS_MAX: u64 = 1_000;
pub const CANCEL_PPM: u64 = 250_000;
pub const POOLED_MAX: u64 = 4;
pub const RUNTIME_STOP_TIMEOUT: Duration = Duration::from_secs(30);
const ROOT_SESSION: &str = "root";
const FACTS_SESSION: &str = "facts-root";
const FACTS_CHILDREN: u64 = 2;
const FACTS_SEEN_TURNS: u64 = 1;
const POOL_SCOPE: &str = "pool";
const POOL_OWNER: &str = "agent:sim";
const POOL_POSTER: &str = "agent:sim+poster";
const POOL_KIND: &str = "kind";
const POOL_WORK: &str = "code";
const POOL_MEMBER: &str = "member";
const POOL_PROJECT: &str = "project";
const POOL_CHARTER_MS: u64 = 1_000;
const POOL_LEASE_MS: u64 = 3_600_000;
const POOL_IDLE_RETIRE_MS: u64 = 60_000;
const POOL_PASSES_MAX: u64 = 16;
const HOSTED_PASSES_MAX: u64 = 24;
const HOSTED_POLL: Duration = Duration::from_millis(DISPATCH_POLL_MS);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentsMutation {
    None,
    CancelIgnored,
    ShutdownHangs,
    ShutdownKeepsHarness,
    TurnLeaks,
    BoardFailuresUnread,
    PoolRetireKeepsAgent,
    PoolForgetsIntent,
    WaitRepeatsIds,
    WaitRepeatsUnread,
    WaitIgnoresCarrierRelease,
    WaitKeepsOriginTurn,
    WaitForgetsDiscard,
    RestoreRemembersWaits,
    RouteSkipsClaim,
    ScopeJobsOverlap,
    RestoreSharesClaim,
    ScopeJobsStopInline,
    ScopeLocksKept,
    RestoreFailureCached,
    CapacityUntyped,
    KeptRedelivered,
    FactsJournaled,
    DirectoryIgnoresIds,
    DirectoryIncludesOutput,
    DirectoryObservesStatus,
    WaitNeedsRootWatch,
    WaitKeepsRetiredClaim,
    WaitIgnoresReturnedRevision,
    WaitSharesAdmittedClaim,
    WaitReadsCutCarrier,
    WaitParksAnyCancel,
    WaitReadsOmittedCarrier,
    WaitDropsUnread,
    CodeModeBindsPostCell,
    PlainFinalMessageRejected,
}

impl AgentsMutation {
    const ALL: [Self; 36] = [
        Self::None,
        Self::CancelIgnored,
        Self::ShutdownHangs,
        Self::ShutdownKeepsHarness,
        Self::TurnLeaks,
        Self::BoardFailuresUnread,
        Self::PoolRetireKeepsAgent,
        Self::PoolForgetsIntent,
        Self::WaitRepeatsIds,
        Self::WaitRepeatsUnread,
        Self::WaitIgnoresCarrierRelease,
        Self::WaitKeepsOriginTurn,
        Self::WaitForgetsDiscard,
        Self::RestoreRemembersWaits,
        Self::RouteSkipsClaim,
        Self::ScopeJobsOverlap,
        Self::RestoreSharesClaim,
        Self::ScopeJobsStopInline,
        Self::ScopeLocksKept,
        Self::RestoreFailureCached,
        Self::CapacityUntyped,
        Self::KeptRedelivered,
        Self::FactsJournaled,
        Self::DirectoryIgnoresIds,
        Self::DirectoryIncludesOutput,
        Self::DirectoryObservesStatus,
        Self::WaitNeedsRootWatch,
        Self::WaitKeepsRetiredClaim,
        Self::WaitIgnoresReturnedRevision,
        Self::WaitSharesAdmittedClaim,
        Self::WaitReadsCutCarrier,
        Self::WaitParksAnyCancel,
        Self::WaitReadsOmittedCarrier,
        Self::WaitDropsUnread,
        Self::CodeModeBindsPostCell,
        Self::PlainFinalMessageRejected,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CancelIgnored => "cancel_ignored",
            Self::ShutdownHangs => "shutdown_hangs",
            Self::ShutdownKeepsHarness => "shutdown_keeps_harness",
            Self::TurnLeaks => "turn_leaks",
            Self::BoardFailuresUnread => "board_failures_unread",
            Self::PoolRetireKeepsAgent => "pool_retire_keeps_agent",
            Self::PoolForgetsIntent => "pool_forgets_intent",
            Self::WaitIgnoresCarrierRelease => "wait_ignores_carrier_release",
            Self::WaitForgetsDiscard => "wait_forgets_discard",
            Self::WaitKeepsOriginTurn => "wait_keeps_origin_turn",
            Self::WaitRepeatsUnread => "wait_repeats_unread",
            Self::WaitRepeatsIds => "wait_repeats_ids",
            Self::RestoreRemembersWaits => "restore_remembers_waits",
            Self::RouteSkipsClaim => "route_skips_claim",
            Self::ScopeJobsOverlap => "scope_jobs_overlap",
            Self::RestoreSharesClaim => "restore_shares_claim",
            Self::ScopeJobsStopInline => "scope_jobs_stop_inline",
            Self::ScopeLocksKept => "scope_locks_kept",
            Self::RestoreFailureCached => "restore_failure_cached",
            Self::CapacityUntyped => "capacity_untyped",
            Self::KeptRedelivered => "kept_redelivered",
            Self::FactsJournaled => "facts_journaled",
            Self::DirectoryIgnoresIds => "directory_ignores_ids",
            Self::DirectoryIncludesOutput => "directory_includes_output",
            Self::DirectoryObservesStatus => "directory_observes_status",
            Self::WaitNeedsRootWatch => "wait_needs_root_watch",
            Self::WaitKeepsRetiredClaim => "wait_keeps_retired_claim",
            Self::WaitIgnoresReturnedRevision => "wait_ignores_returned_revision",
            Self::WaitSharesAdmittedClaim => "wait_shares_admitted_claim",
            Self::WaitReadsCutCarrier => "wait_reads_cut_carrier",
            Self::WaitParksAnyCancel => "wait_parks_any_cancel",
            Self::WaitReadsOmittedCarrier => "wait_reads_omitted_carrier",
            Self::WaitDropsUnread => "wait_drops_unread",
            Self::CodeModeBindsPostCell => "code_mode_binds_post_cell",
            Self::PlainFinalMessageRejected => "plain_final_message_rejected",
        }
    }

    pub fn names() -> String {
        Self::ALL.map(Self::name).join("|")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Close,
    Cancel,
}

struct Shape {
    children: u64,
    pooled: u64,
    resident_max: usize,
    stop_after: Duration,
    stop: Stop,
    script: Script,
}

impl Shape {
    fn of(seed: u64, mutation: AgentsMutation) -> Self {
        let mut rng = Rng::derive(seed, "agents-shape");
        let children = rng.range(CHILDREN_MIN, CHILDREN_MAX);
        let resident_max = rng.range(0, RESIDENT_MAX);
        let stop = if rng.chance(CANCEL_PPM) {
            Stop::Cancel
        } else {
            Stop::Close
        };
        let script = Script {
            steps_max: rng.range(1, TURN_STEPS_MAX),
            step_latency_ms_min: STEP_LATENCY_MS_MIN,
            step_latency_ms_max: rng.range(STEP_LATENCY_MS_MIN, STEP_LATENCY_MS_MAX),
            restore_latency_ms_max: rng.range(0, RESTORE_LATENCY_MS_MAX),
            shutdown_latency_ms_max: rng.range(0, SHUTDOWN_LATENCY_MS_MAX),
            mutation,
        };
        let turn_ms_max = script.steps_max * script.step_latency_ms_max;
        let stop_after = Duration::from_millis(rng.range(0, turn_ms_max));
        let pooled = rng.range(1, POOLED_MAX);
        Self {
            children,
            pooled,
            resident_max: usize::try_from(resident_max).expect("a resident bound fits in usize"),
            stop_after,
            stop,
            script,
        }
    }

    fn describe(&self) -> String {
        format!(
            "scenario=agents children={} pooled={} resident<={} stop={:?} after_ms={} steps<={} latency_ms<={} restore_ms<={} shutdown_ms<={}",
            self.children,
            self.pooled,
            self.resident_max,
            self.stop,
            self.stop_after.as_millis(),
            self.script.steps_max,
            self.script.step_latency_ms_max,
            self.script.restore_latency_ms_max,
            self.script.shutdown_latency_ms_max
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AgentStats {
    pub seeds: u64,
    pub closes: u64,
    pub cancels: u64,
    pub children: u64,
    pub spawned: u64,
    pub restored: u64,
    pub parked: u64,
    pub steps: u64,
    pub turns: u64,
    pub stop_ms_max: u64,
}

impl AgentStats {
    pub fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.closes += other.closes;
        self.cancels += other.cancels;
        self.children += other.children;
        self.spawned += other.spawned;
        self.restored += other.restored;
        self.parked += other.parked;
        self.steps += other.steps;
        self.turns += other.turns;
        self.stop_ms_max = self.stop_ms_max.max(other.stop_ms_max);
    }

    fn of(shape: &Shape, counts: Counts, stop_ms: u64) -> Self {
        Self {
            seeds: 1,
            closes: u64::from(shape.stop == Stop::Close),
            cancels: u64::from(shape.stop == Stop::Cancel),
            children: shape.children,
            spawned: counts.spawned,
            restored: counts.restored,
            parked: counts.parked,
            steps: counts.steps,
            turns: counts.turns,
            stop_ms_max: stop_ms,
        }
    }
}

pub struct AgentOutcome {
    pub digest: u64,
    pub wrong: Option<String>,
    pub stats: AgentStats,
    pub shape: String,
}

struct Run {
    registry: Arc<Registry>,
    control: SubagentControl,
    root: AgentHandle,
    updates: UnboundedReceiver<ScopedAgentUpdate>,
    plane: Option<Arc<dyn Coordination>>,
}

fn build(ledger: &Arc<Ledger>, shape: &Shape) -> Run {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let plane = crate::boardagents::plane();
    control.set_coordination(plane.clone());
    control.set_hibernation(true);
    control.set_max_resident(shape.resident_max);
    registry.set_store(Arc::new(ScriptedStore::new(Arc::clone(ledger))));
    let root = AgentHandle::new(
        ROOT_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    Run {
        registry,
        control,
        root,
        updates,
        plane,
    }
}

fn tasks(children: u64) -> Vec<AgentTask> {
    (0..children)
        .map(|child| AgentTask {
            role: "worker".to_owned(),
            task: format!("task {child}"),
            output_schema: Value::Object(serde_json::Map::new()),
        })
        .collect()
}

async fn stop(run: &Run, shape: &Shape, clock: &Clock) -> Result<u64, String> {
    let began_ns = clock.now_ns();
    match shape.stop {
        Stop::Close => run
            .control
            .close_all(ROOT_SESSION)
            .await
            .map_err(|error| format!("close_all failed: {error}"))?,
        Stop::Cancel => run.control.cancel_all(ROOT_SESSION).await,
    }
    let took = Duration::from_nanos(clock.now_ns() - began_ns);
    let took_ms = u64::try_from(took.as_millis()).expect("a virtual stop fits in u64 milliseconds");
    if took >= RUNTIME_STOP_TIMEOUT {
        return Err(format!(
            "{:?} took {took_ms} ms of virtual time, not under the runtime's stop deadline of {} ms",
            shape.stop,
            RUNTIME_STOP_TIMEOUT.as_millis()
        ));
    }
    Ok(took_ms)
}

const fn settled(stop: Stop, status: &AgentStatus) -> bool {
    match stop {
        Stop::Close => matches!(status, AgentStatus::Closed),
        Stop::Cancel => matches!(
            status,
            AgentStatus::Interrupted | AgentStatus::Completed { .. } | AgentStatus::Failed { .. }
        ),
    }
}

async fn judge(
    run: &Run,
    shape: &Shape,
    ledger: &Ledger,
    retired: &[AgentId],
    hosted: u64,
) -> Result<(), String> {
    let turns = ledger.running_turns();
    if turns > 0 {
        return Err(format!(
            "{turns} children still hold a turn after {:?}",
            shape.stop
        ));
    }
    let open = ledger.open_agents();
    if shape.stop == Stop::Close && open > 0 {
        return Err(format!(
            "{open} children still hold a resident harness after Close"
        ));
    }
    let listed = run
        .registry
        .directory(ROOT_SESSION, true, false)
        .await
        .map_err(|error| {
            format!(
                "the directory did not answer after {:?}: {error}",
                shape.stop
            )
        })?;
    let count = u64::try_from(listed.len()).expect("a child count fits in u64");
    if count != shape.children + shape.pooled + hosted {
        return Err(format!(
            "the directory lists {count} of {} children, {} pooled and {hosted} hosted agents",
            shape.children, shape.pooled
        ));
    }
    for entry in listed {
        let closed = retired.contains(&entry.agent_id);
        if closed && entry.status != AgentStatus::Closed {
            return Err(format!(
                "the pool retired agent {} but it is {:?} after {:?}",
                entry.agent_id, entry.status, shape.stop
            ));
        }
        if !closed && !settled(shape.stop, &entry.status) {
            return Err(format!(
                "agent {} is {:?} after {:?}",
                entry.agent_id, entry.status, shape.stop
            ));
        }
    }
    if let Some(plane) = &run.plane {
        board_agrees(run, plane, true).await?;
        if let Some(error) = crate::boardagents::audit().await {
            return Err(error);
        }
    }
    Ok(())
}

async fn board_agrees(
    run: &Run,
    plane: &Arc<dyn Coordination>,
    settled: bool,
) -> Result<(), String> {
    let listed = run
        .registry
        .directory(ROOT_SESSION, true, false)
        .await
        .map_err(|error| format!("list_agents from the board failed: {error}"))?;
    let ids = listed
        .iter()
        .map(|entry| entry.agent_id)
        .collect::<Vec<_>>();
    let (waited, ..) = run
        .registry
        .wait(ROOT_SESSION, "board-agrees", &ids, Duration::ZERO)
        .await
        .map_err(|error| format!("wait_agent from the board failed: {error}"))?;
    run.registry.set_coordination(None);
    let registry = run.registry.directory(ROOT_SESSION, true, false).await;
    run.registry.set_coordination(Some(Arc::clone(plane)));
    let registry = registry.map_err(|error| format!("the registry did not list: {error}"))?;
    let board = plane
        .agents(ROOT_SESSION)
        .await
        .map_err(|error| format!("the board did not read: {error}"))?;
    let truth = |id| {
        registry
            .iter()
            .find(|entry| entry.agent_id == id)
            .map(|entry| &entry.status)
    };
    let finished = |status: &AgentStatus| {
        matches!(
            status,
            AgentStatus::Completed { .. } | AgentStatus::Failed { .. }
        )
    };
    if settled && listed.len() != registry.len() {
        return Err(format!(
            "list_agents from the board lists {} of the registry's {} children",
            listed.len(),
            registry.len()
        ));
    }
    let answers = listed
        .iter()
        .map(|entry| ("list_agents", entry.agent_id, &entry.status))
        .chain(
            waited
                .iter()
                .map(|summary| ("wait_agent", summary.agent_id, &summary.status)),
        );
    for entry in &registry {
        let read = board.get(&entry.agent_id);
        let agrees = match read {
            _ if !finished(&entry.status) => true,
            Some(Some(status)) => *status == entry.status,
            _ => !settled,
        };
        if !agrees {
            return Err(format!(
                "the board reads agent {} as {read:?}, the registry {:?}",
                entry.agent_id, entry.status
            ));
        }
    }
    for (tool, id, status) in answers {
        let expected = truth(id);
        let lagging = !settled && !finished(status);
        if expected != Some(status) && !lagging {
            return Err(format!(
                "{tool} from the board says agent {id} is {status:?}, the registry {expected:?}"
            ));
        }
    }
    Ok(())
}

fn pool_policy() -> Policy {
    Policy {
        roles: vec![Role {
            name: "worker".to_owned(),
            labels: [(POOL_KIND.to_owned(), POOL_WORK.to_owned())]
                .into_iter()
                .collect(),
            cost_nano_usd: 1,
            placement: "sim".to_owned(),
        }],
        member_label: POOL_MEMBER.to_owned(),
        project_label: POOL_PROJECT.to_owned(),
        intent_prefix: "dispatch/".to_owned(),
        budgets: Budgets {
            agents_per_member_max: POOLED_MAX,
            agents_per_project_max: POOLED_MAX,
            nano_usd_max: POOLED_MAX,
        },
        idle_retire_ms: POOL_IDLE_RETIRE_MS,
        start_timeout_ms: POOL_LEASE_MS,
        start_attempts_max: 1,
    }
}

fn shown(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn board_ms(clock: &Clock) -> u64 {
    POOL_CHARTER_MS + clock.now_ns() / 1_000_000
}

async fn pool_board(
    host: &Arc<dyn LogHost>,
    shape: &Shape,
    clock: &Clock,
) -> Result<Dispatcher, String> {
    let open = |actor: &str| Board::open(Arc::clone(host), POOL_SCOPE, identity(actor));
    open(POOL_OWNER)
        .await
        .map_err(shown)?
        .charter(POOL_CHARTER_MS)
        .await
        .map_err(shown)?;
    let mut poster = open(POOL_POSTER).await.map_err(shown)?;
    for index in 0..shape.pooled {
        let labels = [
            (POOL_KIND, POOL_WORK),
            (POOL_MEMBER, "member"),
            (POOL_PROJECT, "project"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        let task = NewTask {
            id: TaskId(format!("pooled-{index}")),
            parent: None,
            spec: format!("pooled task {index}"),
            labels,
            needs: Vec::new(),
            terms: Default::default(),
        };
        poster
            .submit(board_ms(clock), Op::Post { task })
            .await
            .map_err(|error| format!("the poster could not post pooled-{index}: {error:?}"))?;
    }
    let board = open(POOL_OWNER).await.map_err(shown)?;
    Ok(Dispatcher::new(board, pool_policy(), BRIEF))
}

async fn claim_work(
    host: &Arc<dyn LogHost>,
    worker: &str,
    task: &TaskId,
    at_ms: u64,
) -> Result<(), String> {
    let mut board = Board::open(Arc::clone(host), POOL_SCOPE, identity(worker))
        .await
        .map_err(shown)?;
    if !matches!(
        board.fold().task(task).map(|task| &task.phase),
        Some(Phase::Open)
    ) {
        return Ok(());
    }
    let claim = Op::Claim {
        task: task.clone(),
        lease_ms: POOL_LEASE_MS,
        fence: None,
        cap: None,
    };
    board
        .submit(at_ms, claim)
        .await
        .map_err(|error| format!("{worker} could not claim {task}: {error:?}"))?;
    Ok(())
}

async fn dispatch(
    dispatcher: &mut Dispatcher,
    pool: &SubagentPool,
    at_ms: u64,
) -> Result<(), String> {
    let pass = dispatcher
        .pass(pool, at_ms)
        .await
        .map_err(|error| format!("a dispatcher pass over the pool failed: {error:?}"))?;
    match pass.failures.first() {
        Some(failure) => Err(format!(
            "the dispatcher could not drive the pool: {failure:?}"
        )),
        None => Ok(()),
    }
}

async fn placed(
    host: &Arc<dyn LogHost>,
    dispatcher: &mut Dispatcher,
    pool: &SubagentPool,
    shape: &Shape,
    clock: &Clock,
) -> Result<(), String> {
    let policy = pool_policy();
    for _ in 0..POOL_PASSES_MAX {
        dispatch(dispatcher, pool, board_ms(clock)).await?;
        let intents = nanocode_dispatch::intents(dispatcher.board().fold(), &policy);
        let mut live = 0;
        for agent in pool.agents().await {
            let Some(intent) = intents
                .iter()
                .find(|intent| agent.intent.as_ref() == Some(&intent.id))
            else {
                continue;
            };
            let settled = IntentState::Live {
                agent: agent.id.clone(),
            };
            live += u64::from(intent.state == settled);
            let worker = dispatcher.worker_of(&agent.id);
            claim_work(host, &worker, &intent.task, board_ms(clock)).await?;
        }
        if live == shape.pooled {
            break;
        }
    }
    let intents = nanocode_dispatch::intents(dispatcher.board().fold(), &policy);
    let listed = pool.agents().await;
    if u64::try_from(intents.len()).expect("an intent count fits in u64") != shape.pooled {
        return Err(format!(
            "the dispatcher recorded {} intents for {} pooled tasks",
            intents.len(),
            shape.pooled
        ));
    }
    for intent in &intents {
        let IntentState::Live { agent } = &intent.state else {
            return Err(format!(
                "intent {} for {} is {:?} after {POOL_PASSES_MAX} passes",
                intent.id, intent.task, intent.state
            ));
        };
        let Some(listed) = listed.iter().find(|listed| listed.id == *agent) else {
            return Err(format!(
                "the board settled {} on {agent} but the pool does not list it",
                intent.id
            ));
        };
        if listed.intent.as_ref() != Some(&intent.id) {
            return Err(format!(
                "the pool lists {agent} under {:?}, the board settled it for {}",
                listed.intent, intent.id
            ));
        }
    }
    if listed.len() != intents.len() {
        return Err(format!(
            "the pool lists {} agents for {} intents",
            listed.len(),
            intents.len()
        ));
    }
    Ok(())
}

async fn pooled(run: &Run, shape: &Shape, clock: &Arc<Clock>) -> Result<Vec<AgentId>, String> {
    let now = Arc::clone(clock);
    let pool = SubagentPool::new(
        run.root.clone(),
        Arc::clone(&run.registry),
        ROOT_SESSION,
        Box::new(move || board_ms(&now)),
    );
    let host: Arc<dyn LogHost> = Arc::new(MemoryLog::new());
    let mut dispatcher = pool_board(&host, shape, clock).await?;
    placed(&host, &mut dispatcher, &pool, shape, clock).await?;
    let Some(first) = pool.agents().await.first().map(|agent| agent.id.clone()) else {
        return Err("the dispatcher placed no pooled agent".to_owned());
    };
    let Some(idled) = pool.agent_id(&first) else {
        return Err(format!("the pool forgot {first} before retiring it"));
    };
    run.registry
        .interrupt(ROOT_SESSION, idled)
        .await
        .map_err(|error| format!("interrupting {first} failed: {error}"))?;
    let idle = pool
        .agents()
        .await
        .into_iter()
        .filter_map(|agent| Some((pool.agent_id(&agent.id)?, agent.id)))
        .collect::<Vec<_>>();
    dispatch(
        &mut dispatcher,
        &pool,
        board_ms(clock) + POOL_IDLE_RETIRE_MS,
    )
    .await?;
    let kept = pool.agents().await;
    let gone = idle
        .iter()
        .filter(|(_, name)| !kept.iter().any(|agent| agent.id == *name))
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    if !gone.contains(&idled) {
        return Err(format!(
            "the dispatcher left {first} (agent {idled}) idle past idle_retire_ms"
        ));
    }
    let directory = run
        .registry
        .directory(ROOT_SESSION, true, false)
        .await
        .map_err(|error| format!("the directory did not answer after a retire: {error}"))?;
    for id in &gone {
        let status = directory
            .iter()
            .find(|entry| entry.agent_id == *id)
            .map(|entry| &entry.status);
        if status != Some(&AgentStatus::Closed) {
            return Err(format!(
                "the dispatcher retired agent {id} but the runtime has it {status:?}"
            ));
        }
    }
    Ok(gone)
}

/// Posts pooled work to the dispatcher the board hosts for the root, the
/// production path, and waits until it placed an agent on each task.
async fn hosted(shape: &Shape) -> Result<u64, String> {
    let Some(plane) = crate::boardagents::hosting_plane() else {
        return Ok(0);
    };
    if !plane.hosting().iter().any(|root| root == ROOT_SESSION) {
        return Err("the board hosts no dispatcher for the root session".to_owned());
    }
    for index in 0..shape.pooled {
        let labels = [
            (DISPATCH_LABEL, DISPATCH_ROLE),
            (POOL_MEMBER, "member"),
            (POOL_PROJECT, "project"),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        let task = NewTask {
            id: TaskId(format!("hosted-{index}")),
            parent: None,
            spec: format!("hosted task {index}"),
            labels,
            needs: Vec::new(),
            terms: Default::default(),
        };
        plane.post_dispatch(ROOT_SESSION, task).await?;
    }
    let mut waiting = "no pass yet".to_owned();
    for _ in 0..HOSTED_PASSES_MAX {
        nanocode_platform::sleep(HOSTED_POLL).await;
        let Some(view) = plane.hosted(ROOT_SESSION).await? else {
            return Err("the hosted dispatcher stopped before its work was placed".to_owned());
        };
        match hosted_placed(&view, shape.pooled)? {
            None => return Ok(shape.pooled),
            Some(reason) => waiting = reason,
        }
    }
    Err(format!(
        "the hosted dispatcher did not place its work after {HOSTED_PASSES_MAX} polls: {waiting}"
    ))
}

/// `Err` when the hosted pool and its board disagree, `Ok(Some(_))` while
/// placement is still under way, `Ok(None)` once every task has its agent.
fn hosted_placed(view: &HostedView, want: u64) -> Result<Option<String>, String> {
    for agent in &view.agents {
        let Some(intent) = &agent.intent else {
            return Err(format!(
                "the hosted pool lists {} without the intent it was placed for",
                agent.id
            ));
        };
        if !view.intents.iter().any(|known| known.id == *intent) {
            return Err(format!(
                "the hosted pool lists {} under {intent}, which {} never recorded",
                agent.id, view.scope
            ));
        }
    }
    if u64::try_from(view.intents.len()).expect("an intent count fits in u64") != want {
        return Ok(Some(format!(
            "{} intents for {want} hosted tasks",
            view.intents.len()
        )));
    }
    for intent in &view.intents {
        let phase = view.phases.get(&intent.task.0);
        // A worker that claimed its task and then ended it was placed. The
        // scripted harness never calls submit_result, so each worker's turn
        // ends Failed once it runs out of steps, and a slow placement (a
        // lagging board costs the dispatcher a pass) lets the first workers
        // end before the last one claims.
        if matches!(
            phase,
            Some(
                Phase::Done { .. }
                    | Phase::Failed {
                        worker: Some(_),
                        ..
                    }
            )
        ) {
            continue;
        }
        let IntentState::Live { agent } = &intent.state else {
            return Ok(Some(format!("intent {} is {:?}", intent.id, intent.state)));
        };
        let Some(listed) = view.agents.iter().find(|listed| listed.id == *agent) else {
            return Err(format!(
                "{} settled {} on {agent} but the hosted pool does not list it",
                view.scope, intent.id
            ));
        };
        if listed.intent.as_ref() != Some(&intent.id) {
            return Err(format!(
                "the hosted pool lists {agent} under {:?}, {} settled it for {}",
                listed.intent, view.scope, intent.id
            ));
        }
        match phase {
            Some(Phase::Claimed { worker, .. }) if worker.ends_with(&format!("+{agent}")) => {}
            Some(Phase::Claimed { worker, .. }) => {
                return Err(format!(
                    "{} is claimed by {worker}, not by {agent} that the dispatcher placed on it",
                    intent.task
                ));
            }
            other => return Ok(Some(format!("{} is {other:?}", intent.task))),
        }
    }
    Ok(None)
}

async fn steer_running(run: &Run) -> Result<(), String> {
    let listed = run
        .registry
        .directory(ROOT_SESSION, true, false)
        .await
        .map_err(|error| format!("the directory did not answer before steering: {error}"))?;
    for entry in listed {
        if entry.status == AgentStatus::Running {
            crate::boardagents::steer(ROOT_SESSION, entry.agent_id).await;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum WaitCarrier {
    Direct,
    Transferred,
    Discarded,
}

async fn waits_once(ledger: &Arc<Ledger>, scenario: WaitCarrier) -> Result<(), String> {
    let session = match scenario {
        WaitCarrier::Direct => "wait-direct",
        WaitCarrier::Transferred => "wait-transfer",
        WaitCarrier::Discarded => "wait-discard",
    };
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        session,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let start = || nanocode_subagents::start_agent(&root, &registry, session, tasks(1).remove(0));
    let first = start().await.map_err(shown)?.agent_id;
    let poll = Duration::from_millis(STEP_LATENCY_MS_MIN);
    loop {
        let listed = registry
            .directory(session, true, false)
            .await
            .map_err(shown)?;
        if listed
            .iter()
            .any(|child| child.agent_id == first && !child.status.is_active())
        {
            break;
        }
        nanocode_platform::sleep(poll).await;
    }
    let second = start().await.map_err(shown)?.agent_id;
    let (parent, events, publisher) = ledger.agent_with_publisher(session, simulated_model());
    registry.await_restored_root(&parent, session).await;
    publisher
        .publish_next(AgentEventKind::RunStarted, raw_run("cell", None)?)
        .map_err(shown)?;
    registry.set_parent_resolver(Arc::new(move |root| {
        (root == session).then(|| parent.clone())
    }));
    let ids = [first, second];
    let bound = poll / 4;
    nanocode_platform::sleep(bound).await;
    let mut discard = None;
    let carrier = if !matches!(scenario, WaitCarrier::Direct) {
        let tools =
            nanocode_subagents::install_tools(WaitTools::default(), root, Arc::clone(&registry))
                .map_err(shown)?;
        let tools = Arc::new(tools);
        let turn = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let runtime = CodeModeRuntime::new_with_turn(Arc::clone(&turn));
        let mut source = format!(
            "// @exec: {{\"yield_time_ms\": {}}}\nconsole.log(await tools.wait_agent({}));",
            bound.as_millis() / 4,
            serde_json::json!({"agent_ids": ids, "timeout_ms": bound.as_millis()})
        );
        if matches!(scenario, WaitCarrier::Discarded) {
            source.push_str("await tools.hold({});");
        }
        let context = OwnedToolContext::new("sim", session, "first", Arc::default(), 1000)
            .with_turn_id(Some(Arc::from("cell")));
        let yielded = runtime.execute(&source, tools.clone(), context).await;
        if !yielded.cell.is_some_and(|cell| cell.running) {
            return Err(format!(
                "exec did not yield before wait_agent returned: {:?}",
                yielded.output
            ));
        }
        if matches!(scenario, WaitCarrier::Discarded) {
            tools.gate.fire();
            tools.holding.wait().await;
        }
        publisher
            .publish_next(AgentEventKind::RunFailed, raw_run("cell", Some("failed"))?)
            .map_err(shown)?;
        runtime
            .control()
            .detach_turn(1, &mut |_| Box::new(QuietCellObserver))
            .await;
        turn.store(2, std::sync::atomic::Ordering::Release);
        runtime.control().begin_turn();
        publisher
            .publish_next(AgentEventKind::RunStarted, raw_run("observer", None)?)
            .map_err(shown)?;
        tools.gate.fire();
        if matches!(scenario, WaitCarrier::Discarded) {
            discard = Some(runtime);
        } else {
            let context = ToolContext::new("sim", session, "observe", &[], 1000)
                .with_turn_id(Some("observer"));
            let observed = runtime
                .wait(r#"{"cell_id":1,"yield_time_ms":50}"#, context)
                .await;
            if !observed.success || !observed.cell.is_some_and(|cell| !cell.running) {
                return Err(format!(
                    "the next turn did not collect the yielded cell: {:?}",
                    observed.output
                ));
            }
            if !observed.nested_calls.iter().any(|call| {
                call.success
                    && call.name == "wait_agent"
                    && call.structured_result["timed_out"] == false
                    && matches!(
                        call.structured_result["agents"][0]["status"]["state"].as_str(),
                        Some("completed" | "failed")
                    )
            }) {
                return Err(format!(
                    "the yielded cell did not report a terminal child: {:?}",
                    observed.output
                ));
            }
        }
        "observer"
    } else {
        let (agents, delivered, timed_out, receipt) = registry
            .wait(session, "first", &ids, bound)
            .await
            .map_err(shown)?;
        if timed_out || delivered.contains(&first) || !agents[1].status.is_active() {
            return Err(
                "the first cell wait did not deliver the completed child while the other ran"
                    .to_owned(),
            );
        }
        let _receipt = receipt.ok_or("the first cell wait has no receipt")?;
        "cell"
    };
    let started = nanocode_platform::now();
    let (agents, delivered, timed_out, receipt) = registry
        .wait(session, "repeat", &ids, bound)
        .await
        .map_err(shown)?;
    if !timed_out
        || nanocode_platform::elapsed(started) < bound
        || !delivered.contains(&first)
        || !agents[1].status.is_active()
        || receipt.is_some()
    {
        return Err(format!(
            "{scenario:?}: a repeated wait returned an unread child instead of timing out"
        ));
    }
    if matches!(scenario, WaitCarrier::Transferred) {
        for (kind, event) in [
            (
                AgentEventKind::ToolResult,
                serde_json::json!({"call_id": "observe", "turn_id": carrier}),
            ),
            (
                AgentEventKind::ModelCallStarted,
                serde_json::json!({"call_index": 1, "turn_id": carrier}),
            ),
        ] {
            publisher
                .publish_next(
                    kind,
                    serde_json::value::to_raw_value(&event)
                        .map_err(shown)?
                        .into(),
                )
                .map_err(shown)?;
        }
    }
    let started = nanocode_platform::now();
    let wait = Box::pin(registry.wait(session, "after-cell", &ids, bound));
    let timer = Box::pin(nanocode_platform::sleep(bound / 4));
    let wait = match nanocode_sync::future::select(wait, timer).await {
        nanocode_sync::future::Either::Left(_) => {
            return Err("wait returned before the carrier ended".into());
        }
        nanocode_sync::future::Either::Right((_, wait)) => wait,
    };
    if let Some(runtime) = discard {
        runtime.control().terminate_all(None).await;
    } else {
        let status = match scenario {
            WaitCarrier::Direct => "failed",
            _ => "cancelled",
        };
        publisher
            .publish_next(AgentEventKind::RunFailed, raw_run(carrier, Some(status))?)
            .map_err(shown)?;
    }
    let (agents, delivered, timed_out, _) = wait.await.map_err(shown)?;
    if timed_out
        || delivered.contains(&first)
        || !agents[1].status.is_active()
        || nanocode_platform::elapsed(started) >= bound
    {
        return Err(format!(
            "{scenario:?}: a blocked wait did not return the unread result when its carrier ended"
        ));
    }
    control.close_all(session).await.map_err(shown)?;
    drop((registry, updates, events));
    Ok(())
}

struct QuietCellObserver;

impl CodeModeObserver for QuietCellObserver {
    fn update(&mut self, _: nanocode_code_mode::code_mode::CodeModeUpdate<'_>) {}
}

#[derive(Default)]
struct WaitTools {
    inner: Vec<Arc<dyn Tool>>,
    gate: nanocode_sync::Signal,
    holding: nanocode_sync::Signal,
}

impl ToolCollection for WaitTools {
    type Error = std::convert::Infallible;

    fn add_shared_tool(mut self, tool: Arc<dyn Tool>) -> Result<Self, Self::Error> {
        self.inner.push(tool);
        Ok(self)
    }
}

impl CodeModeToolset for WaitTools {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![
            serde_json::json!({"kind": "function", "name": "wait_agent", "tool_name": "wait_agent"}),
            serde_json::json!({"kind": "function", "name": "hold", "tool_name": "hold"}),
        ]
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            if name == "hold" {
                self.holding.fire();
                return std::future::pending().await;
            }
            self.gate.wait().await;
            let tool = self
                .inner
                .iter()
                .find(|tool| tool.definition().name() == name)
                .unwrap();
            tool.execute(
                ToolInput::Function(serde_json::value::to_raw_value(&input).unwrap()),
                context,
            )
            .await
            .unwrap()
        })
    }
}

fn raw_run(
    turn: &str,
    status: Option<&str>,
) -> Result<nanocode_agent_core::events::EventPayload, String> {
    serde_json::value::to_raw_value(&serde_json::json!({"turn_id": turn, "status": status}))
        .map(Into::into)
        .map_err(shown)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitClaim {
    Read,
    Omitted,
    Unread,
    Listed,
    Truncated,
    Failed,
    OwnCancelled,
    OtherCancelled,
    Superseded,
    Drifted,
    Projected,
    Unclaimed,
    CodeModeDelivered,
    CodeModePostCell,
    CodeModeTruncated,
}

impl WaitClaim {
    const ALL: [Self; 15] = [
        Self::Read,
        Self::Omitted,
        Self::Unread,
        Self::Listed,
        Self::Truncated,
        Self::Failed,
        Self::OwnCancelled,
        Self::OtherCancelled,
        Self::Superseded,
        Self::Drifted,
        Self::Projected,
        Self::Unclaimed,
        Self::CodeModeDelivered,
        Self::CodeModePostCell,
        Self::CodeModeTruncated,
    ];

    const fn expects(self) -> (&'static str, usize, usize) {
        match self {
            Self::Read => ("wait-read", 0, 0),
            Self::Omitted => ("wait-omitted", 0, 1),
            Self::Unread => ("wait-unread", 0, 1),
            Self::Listed => ("wait-listed", 0, 1),
            Self::Truncated => ("wait-truncated", 1, 1),
            Self::Failed => ("wait-failed", 1, 1),
            Self::OwnCancelled => ("wait-own-cancelled", 0, 0),
            Self::OtherCancelled => ("wait-other-cancelled", 1, 1),
            Self::Superseded => ("wait-superseded", 1, 1),
            Self::Drifted => ("wait-drifted", 1, 1),
            Self::Projected => ("wait-projected", 1, 1),
            Self::Unclaimed => ("wait-unclaimed", 1, 1),
            Self::CodeModeDelivered => ("wait-cm-delivered", 0, 0),
            Self::CodeModePostCell => ("wait-cm-post-cell", 0, 1),
            Self::CodeModeTruncated => ("wait-cm-truncated", 0, 1),
        }
    }
}

const ADMITTED_TURN: &str = "admitted";
const ADMITTED_WAIT: &str = "wait";
const ADMITTED_EXEC: &str = "exec";
const ADMITTED_LIST: &str = "list";
const ADMITTED_OTHER: &str = "other";
const ADMITTED_RESULT: &str = "returned";
const ADMITTED_STALE: &str = "stale";

struct StaleBoard {
    agents: BoardAgents,
    read: nanocode_sync::Signal,
    changes: nanocode_sync::watch::Sender<u64>,
}

impl Coordination for StaleBoard {
    fn observe(&self, _: &str, _: &nanocode_subagents::AgentUpdate) {}

    fn changes(&self) -> nanocode_sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn agents<'a>(
        &'a self,
        _: &'a str,
    ) -> nanocode_sync::future::BoxFuture<'a, Result<BoardAgents, String>> {
        Box::pin(async move {
            self.read.wait().await;
            Ok(self.agents.clone())
        })
    }
}

struct Admitted {
    session: &'static str,
    registry: Arc<Registry>,
    control: SubagentControl,
    tools: Arc<WaitTools>,
    id: AgentId,
    revision: u64,
    bound: Duration,
}

impl Admitted {
    async fn open(
        shape: &Shape,
        ledger: &Arc<Ledger>,
        session: &'static str,
    ) -> Result<(Self, UnboundedReceiver<ScopedAgentUpdate>), String> {
        let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
        let root = AgentHandle::new(
            session,
            simulated_model(),
            Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
        );
        let tools = Arc::new(
            nanocode_subagents::install_tools(
                WaitTools::default(),
                root.clone(),
                Arc::clone(&registry),
            )
            .map_err(shown)?,
        );
        let child = format!("child-{}", ledger.counts().spawned);
        let id = nanocode_subagents::start_agent(&root, &registry, session, tasks(1).remove(0))
            .await
            .map_err(shown)?
            .agent_id;
        let bound = Duration::from_millis(STEP_LATENCY_MS_MIN) / 4;
        let turn = Duration::from_millis(shape.script.steps_max * shape.script.step_latency_ms_max);
        let mut this = Self {
            session,
            registry,
            control,
            tools,
            id,
            revision: 0,
            bound,
        };
        nanocode_platform::sleep(turn + bound).await;
        ledger.redraw(&child);
        this.delegate().await?;
        let (_, input) = ledger
            .pending_turn(&child)
            .ok_or("the re-delegated child has no running turn")?;
        let context = ToolContext::new("sim", &child, "submit", &[], 1000)
            .with_instruction_revision(input["instruction_revision"].as_u64());
        let output = serde_json::json!({"output": ADMITTED_RESULT});
        this.execute("submit_result", &output, context).await?;
        nanocode_platform::sleep(turn).await;
        let activity = this.control.activity(session).await;
        let ([], [(_, revision)]) = (&activity.active[..], &activity.pending_completions[..])
        else {
            return Err(format!(
                "the re-delegated child did not settle one result: {activity:?}"
            ));
        };
        this.revision = *revision;
        Ok((this, updates))
    }

    async fn execute(
        &self,
        name: &str,
        input: &Value,
        context: ToolContext<'_>,
    ) -> Result<ToolOutput, String> {
        let tool = self
            .tools
            .inner
            .iter()
            .find(|tool| tool.definition().name() == name)
            .ok_or_else(|| format!("the subagent tools have no {name}"))?;
        let input = serde_json::value::to_raw_value(input).map_err(shown)?;
        tool.execute(ToolInput::Function(input), context)
            .await
            .map_err(|error| format!("{name} failed: {error:?}"))
    }

    async fn call(
        &self,
        name: &str,
        call: &str,
        input: &Value,
        deferred: bool,
    ) -> Result<ToolOutput, String> {
        let context = ToolContext::new("sim", self.session, call, &[], 1000)
            .with_turn_id(Some(ADMITTED_TURN));
        let context = match deferred {
            true => context.with_deferred_output(),
            false => context,
        };
        self.execute(name, input, context).await
    }

    async fn delegate(&self) -> Result<(), String> {
        self.registry
            .send_message(
                self.session,
                None,
                self.id,
                MessagePriority::Deferred,
                MessagePurpose::Delegate,
                None,
                "again".to_owned(),
            )
            .await
            .map_err(shown)?;
        nanocode_platform::sleep(self.bound).await;
        Ok(())
    }

    async fn superseded(&self) -> Result<(), String> {
        self.delegate().await?;
        let activity = self.control.activity(self.session).await;
        match (&activity.active[..], &activity.pending_completions[..]) {
            ([], [(_, revision)]) if *revision > self.revision => Ok(()),
            _ => Err(format!(
                "the child did not settle a newer revision than {}: {activity:?}",
                self.revision
            )),
        }
    }

    async fn waited(&self, scenario: WaitClaim) -> Result<Option<ToolOutput>, String> {
        if scenario == WaitClaim::Unclaimed {
            let (_, delivered, timed_out, _) = self
                .registry
                .wait(self.session, ADMITTED_WAIT, &[self.id], self.bound)
                .await
                .map_err(shown)?;
            if timed_out || delivered.contains(&self.id) {
                return Err("a wait with no turn did not return the result".into());
            }
            return Ok(None);
        }
        if matches!(
            scenario,
            WaitClaim::CodeModeDelivered
                | WaitClaim::CodeModePostCell
                | WaitClaim::CodeModeTruncated
        ) {
            let runtime = CodeModeRuntime::new_with_turn(Arc::new(
                std::sync::atomic::AtomicU64::new(1),
            ));
            let wait_arg = serde_json::json!({
                "agent_ids": [self.id],
                "timeout_ms": self.bound.as_millis()
            });
            let source = match scenario {
                WaitClaim::CodeModeDelivered => {
                    self.tools.gate.fire();
                    format!("text(JSON.stringify(await tools.wait_agent({wait_arg})));")
                }
                WaitClaim::CodeModePostCell => {
                    format!("tools.wait_agent({wait_arg});")
                }
                WaitClaim::CodeModeTruncated => {
                    self.tools.gate.fire();
                    format!(
                        "// @exec: {{\"max_output_tokens\": 1}}\nconst r = await tools.wait_agent({wait_arg}); text(\"x\".repeat(4000) + JSON.stringify(r));"
                    )
                }
                _ => unreachable!(),
            };
            let context = OwnedToolContext::new(
                "sim",
                self.session,
                ADMITTED_EXEC,
                Arc::default(),
                1000,
            )
            .with_turn_id(Some(Arc::from(ADMITTED_TURN)));
            let execution = if scenario == WaitClaim::CodeModePostCell {
                let release = async {
                    nanocode_platform::sleep(self.bound / 4).await;
                    self.tools.gate.fire();
                };
                let (execution, ()) = nanocode_sync::join!(
                    runtime.execute(&source, self.tools.clone(), context),
                    release
                );
                execution
            } else {
                runtime
                    .execute(&source, self.tools.clone(), context)
                    .await
            };
            if !execution.success {
                return Err(format!(
                    "{scenario:?}: Code Mode cell failed: {:?}",
                    execution.output
                ));
            }
            if scenario == WaitClaim::CodeModeTruncated && !execution.truncated {
                return Err(format!(
                    "{scenario:?}: Code Mode cell did not report truncated=true"
                ));
            }
            if scenario == WaitClaim::CodeModePostCell
                && !execution
                    .nested_calls
                    .iter()
                    .any(|call| call.name == "wait_agent" && call.settled_after_script)
            {
                return Err(format!(
                    "{scenario:?}: nested wait_agent did not settle after script ended"
                ));
            }
            return Ok(None);
        }
        let input =
            serde_json::json!({"agent_ids": [self.id], "timeout_ms": self.bound.as_millis()});
        let deferred = matches!(
            scenario,
            WaitClaim::OwnCancelled | WaitClaim::OtherCancelled
        );
        let output = self
            .call("wait_agent", ADMITTED_WAIT, &input, deferred)
            .await?;
        let report = output.structured_result();
        let row = &report["agents"][0];
        let body = match scenario {
            WaitClaim::Projected => ADMITTED_STALE,
            _ => ADMITTED_RESULT,
        };
        if report["timed_out"] != false
            || row["status"]["output"] != body
            || row["completion_revision"] != self.revision
        {
            return Err(format!(
                "{scenario:?}: wait_agent did not return {body:?} at revision {}: {report}",
                self.revision
            ));
        }
        Ok(Some(output))
    }

    async fn claimed(
        &self,
        scenario: WaitClaim,
        parent: &nanocode_agent_core::Agent,
    ) -> Result<Option<ToolOutput>, String> {
        let agents = match scenario {
            WaitClaim::Projected => BoardAgents::from([(
                self.id,
                Some(AgentStatus::Completed {
                    output: ADMITTED_STALE.into(),
                }),
            )]),
            _ => BoardAgents::new(),
        };
        let board = Arc::new(StaleBoard {
            agents,
            read: nanocode_sync::Signal::new(),
            changes: nanocode_sync::watch::channel(0).0,
        });
        if matches!(scenario, WaitClaim::Drifted | WaitClaim::Projected) {
            self.control
                .set_coordination(Some(Arc::clone(&board) as Arc<dyn Coordination>));
        }
        let (session, parent) = (self.session, parent.clone());
        let observed = async {
            if scenario == WaitClaim::Drifted {
                nanocode_platform::sleep(self.bound).await;
                self.superseded().await?;
            }
            self.registry.set_parent_resolver(Arc::new(move |root| {
                (root == session).then(|| parent.clone())
            }));
            board.read.fire();
            Ok::<(), String>(())
        };
        let (observed, output) = nanocode_sync::join!(observed, self.waited(scenario));
        observed?;
        output
    }

    async fn followed(
        &self,
        scenario: WaitClaim,
        parent: &nanocode_agent_core::Agent,
        publisher: &nanocode_agent_core::events::AgentEventPublisher,
    ) -> Result<(), String> {
        match scenario {
            WaitClaim::Read => {
                let routed = self
                    .registry
                    .deliver_completions(parent, self.session)
                    .await;
                if !matches!(&routed[..], [(id, Ok(false))] if *id == self.id) {
                    return Err(format!(
                        "a dispatcher did not skip the one completion that the wait claimed: {routed:?}"
                    ));
                }
                read_by_model(publisher, ADMITTED_WAIT, "completed", false, true)
            }
            WaitClaim::Omitted => {
                read_by_model(publisher, ADMITTED_WAIT, "completed", false, false)
            }
            WaitClaim::CodeModeDelivered => {
                let routed = self
                    .registry
                    .deliver_completions(parent, self.session)
                    .await;
                if !matches!(&routed[..], [(id, Ok(false))] if *id == self.id) {
                    return Err(format!(
                        "a dispatcher did not skip the Code Mode claimed completion: {routed:?}"
                    ));
                }
                read_by_model(publisher, ADMITTED_EXEC, "completed", false, true)
            }
            WaitClaim::CodeModePostCell => {
                read_by_model(publisher, ADMITTED_EXEC, "completed", false, true)
            }
            WaitClaim::CodeModeTruncated => {
                read_by_model(publisher, ADMITTED_EXEC, "completed", true, true)
            }
            WaitClaim::Listed => {
                let input = serde_json::json!({"include_completed": true});
                drop(
                    self.call("list_agents", ADMITTED_LIST, &input, false)
                        .await?,
                );
                read_by_model(publisher, ADMITTED_LIST, "completed", false, true)
            }
            WaitClaim::Truncated => {
                read_by_model(publisher, ADMITTED_WAIT, "completed", true, true)
            }
            WaitClaim::Failed => read_by_model(publisher, ADMITTED_WAIT, "failed", false, true),
            WaitClaim::OwnCancelled | WaitClaim::OtherCancelled => {
                let turn = match scenario {
                    WaitClaim::OwnCancelled => ADMITTED_TURN,
                    _ => ADMITTED_OTHER,
                };
                let cancelled = serde_json::json!({"turn_id": turn, "status": "cancelled"});
                publish(publisher, AgentEventKind::RunFailed, &cancelled)
            }
            WaitClaim::Superseded => self.superseded().await,
            _ => Ok(()),
        }
    }
}

fn publish(
    publisher: &nanocode_agent_core::events::AgentEventPublisher,
    kind: AgentEventKind,
    event: &Value,
) -> Result<(), String> {
    let payload = serde_json::value::to_raw_value(event).map_err(shown)?;
    publisher
        .publish_next(kind, payload.into())
        .map(drop)
        .map_err(shown)
}

fn read_by_model(
    publisher: &nanocode_agent_core::events::AgentEventPublisher,
    call: &str,
    status: &str,
    truncated: bool,
    carried_in_request: bool,
) -> Result<(), String> {
    let mut result =
        serde_json::json!({"call_id": call, "turn_id": ADMITTED_TURN, "status": status});
    if truncated {
        result["truncated"] = true.into();
    }
    let started = serde_json::json!({"call_index": 1, "turn_id": ADMITTED_TURN});
    let completed = match carried_in_request {
        true => serde_json::json!({"call_index": 1, "turn_id": ADMITTED_TURN, "tool_results": [call]}),
        false => serde_json::json!({"call_index": 1, "turn_id": ADMITTED_TURN}),
    };
    publish(publisher, AgentEventKind::ToolResult, &result)?;
    publish(publisher, AgentEventKind::ModelCallStarted, &started)?;
    publish(publisher, AgentEventKind::ModelCallCompleted, &completed)
}

async fn waits_admitted(
    shape: &Shape,
    ledger: &Arc<Ledger>,
    scenario: WaitClaim,
) -> Result<(), String> {
    let (session, held, ended) = scenario.expects();
    let (fixture, updates) = Admitted::open(shape, ledger, session).await?;
    let (parent, events, publisher) = ledger.agent_with_publisher(session, simulated_model());
    let turn = parent
        .prompt(nanocode_agent_core::PromptRequest::new("root turn").request_id(ADMITTED_TURN))
        .await
        .map_err(shown)?;
    let output = fixture.claimed(scenario, &parent).await?;
    fixture.followed(scenario, &parent, &publisher).await?;
    let requests = || {
        let mut begun = ledger.requests(session);
        begun.retain(|request| request != ADMITTED_TURN);
        begun
    };
    nanocode_platform::sleep(fixture.bound).await;
    let routed = requests();
    if routed.len() != held {
        return Err(format!(
            "{scenario:?}: {} completion requests reached the parent while its admitted turn ran, not {held}: {routed:?}",
            routed.len()
        ));
    }
    let pending = fixture.control.activity(session).await.pending_completions;
    if matches!(scenario, WaitClaim::Read | WaitClaim::CodeModeDelivered)
        && pending.contains(&(fixture.id, fixture.revision))
    {
        return Err(format!(
            "{scenario:?}: a model call read the wait's output and its result is still pending: {pending:?}"
        ));
    }
    if let [request] = &routed[..] {
        if !pending
            .iter()
            .any(|(_, revision)| request.ends_with(&format!(":{revision}")))
        {
            return Err(format!(
                "{scenario:?}: the parent was sent {request}, not the pending result {pending:?}"
            ));
        }
        parent.shutdown().await.map_err(shown)?;
    }
    drop(turn.result().await);
    nanocode_platform::sleep(fixture.bound).await;
    let (routed, repeated) = (requests(), ledger.repeated_request(session));
    if routed.len() != ended || repeated.is_some() {
        return Err(format!(
            "{scenario:?}: by the end of its admitted turn the parent began completion requests {routed:?} (repeated: {repeated:?}), not {ended}, each once"
        ));
    }
    if scenario == WaitClaim::OwnCancelled {
        let prompt = serde_json::json!({"turn_id": ADMITTED_OTHER, "kind": "prompt", "request_id": ADMITTED_OTHER});
        publish(&publisher, AgentEventKind::InputAccepted, &prompt)?;
        nanocode_platform::sleep(fixture.bound).await;
        let routed = requests();
        if routed.len() != 1 {
            return Err(format!(
                "{scenario:?}: the next user turn began {routed:?}, not the one parked completion request"
            ));
        }
    }
    fixture.control.close_all(session).await.map_err(shown)?;
    drop((fixture, updates, output, events));
    Ok(())
}

const REDELIVER_SESSION: &str = "redeliver";

async fn handed_out(
    registry: &Arc<Registry>,
    call: &str,
    ids: &[AgentId],
    bound: Duration,
    handed: &mut std::collections::BTreeMap<AgentId, u64>,
) -> Result<bool, String> {
    let asked = ids.iter().chain(ids).copied().collect::<Vec<_>>();
    let (summaries, delivered, ..) = registry
        .wait(REDELIVER_SESSION, call, &asked, bound)
        .await
        .map_err(|error| format!("wait_agent {call} failed: {error}"))?;
    let mut listed = std::collections::BTreeSet::new();
    let mut fresh = false;
    for summary in summaries {
        if !listed.insert(summary.agent_id) {
            return Err(format!(
                "wait_agent {call} asked for each child twice and listed agent {} twice",
                summary.agent_id
            ));
        }
        if !summary.status.is_active() && !delivered.contains(&summary.agent_id) {
            *handed.entry(summary.agent_id).or_default() += 1;
            fresh = true;
        }
    }
    Ok(fresh)
}

async fn redelivered(shape: &Shape, ledger: &Arc<Ledger>) -> Result<(), String> {
    let store: Arc<dyn nanocode_subagents::SubagentStore> =
        Arc::new(ScriptedStore::new(Arc::clone(ledger)));
    let open = || {
        let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
        control.set_hibernation(true);
        control.set_max_resident(shape.resident_max);
        registry.set_store(Arc::clone(&store));
        (registry, control, updates)
    };
    let (registry, control, updates) = open();
    let root = AgentHandle::new(
        REDELIVER_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let ids = nanocode_subagents::start_agents(
        &root,
        &registry,
        REDELIVER_SESSION,
        tasks(shape.children),
    )
    .await
    .map_err(|error| format!("start_agents for the restart check failed: {error}"))?
    .into_iter()
    .map(|report| report.agent_id)
    .collect::<Vec<_>>();
    let turn = Duration::from_millis(shape.script.steps_max * shape.script.step_latency_ms_max);
    let mut before = std::collections::BTreeMap::new();
    handed_out(&registry, "before", &ids, turn, &mut before).await?;
    if let Some((id, times)) = before.iter().find(|(_, times)| **times > 1) {
        return Err(format!(
            "one wait_agent handed agent {id}'s result out {times} times"
        ));
    }
    let poll = Duration::from_millis(shape.script.step_latency_ms_min);
    loop {
        let listed = registry
            .directory(REDELIVER_SESSION, true, false)
            .await
            .map_err(|error| format!("the directory did not answer before the restart: {error}"))?;
        if listed.iter().all(|entry| !entry.status.is_active()) {
            break;
        }
        nanocode_platform::sleep(poll).await;
    }
    control
        .persist(REDELIVER_SESSION)
        .await
        .map_err(|error| format!("the journal did not persist before the restart: {error}"))?;
    ledger.trace("redeliver restart");
    drop((registry, control, updates, root));
    let (registry, control, updates) = open();
    let report = registry
        .restore(REDELIVER_SESSION)
        .await
        .map_err(|error| format!("the restart did not restore its children: {error}"))?;
    if report.restored != ids.len() {
        return Err(format!(
            "the restart restored {} of {} children",
            report.restored,
            ids.len()
        ));
    }
    let mut after = std::collections::BTreeMap::new();
    for call in ["after", "after-again", "after-idle"] {
        handed_out(&registry, call, &ids, turn, &mut after).await?;
    }
    for id in &ids {
        let times = after.get(id).copied().unwrap_or(0);
        if times != 1 {
            return Err(format!(
                "after a restart the root's waits handed agent {id}'s result out {times} times, not once (before the restart: {})",
                before.get(id).copied().unwrap_or(0)
            ));
        }
    }
    control
        .close_all(REDELIVER_SESSION)
        .await
        .map_err(|error| format!("close_all after the restart check failed: {error}"))?;
    drop((registry, updates));
    Ok(())
}

const ROUTE_SESSION: &str = "route-once";
const ROUTE_CHILDREN: u64 = 1;

async fn routed_once(shape: &Shape, ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        ROUTE_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let ids =
        nanocode_subagents::start_agents(&root, &registry, ROUTE_SESSION, tasks(ROUTE_CHILDREN))
            .await
            .map_err(|error| format!("start_agents for the route check failed: {error}"))?
            .into_iter()
            .map(|report| report.agent_id)
            .collect::<Vec<_>>();
    let poll = Duration::from_millis(shape.script.step_latency_ms_min);
    loop {
        let listed = registry
            .directory(ROUTE_SESSION, true, false)
            .await
            .map_err(|error| {
                format!("the directory did not answer before the route check: {error}")
            })?;
        if listed.iter().all(|entry| !entry.status.is_active()) {
            break;
        }
        nanocode_platform::sleep(poll).await;
    }
    let (parent, events) = ledger.agent(ROUTE_SESSION, simulated_model());
    let (first, second) = nanocode_sync::join!(
        registry.deliver_completions(&parent, ROUTE_SESSION),
        registry.deliver_completions(&parent, ROUTE_SESSION),
    );
    let mut routed = std::collections::BTreeMap::<AgentId, u64>::new();
    for (id, result) in first.into_iter().chain(second) {
        if matches!(result, Ok(true)) {
            *routed.entry(id).or_default() += 1;
        }
    }
    if let Some((id, times)) = routed.iter().find(|(_, times)| **times > 1) {
        return Err(format!(
            "two dispatchers racing over one completion routed agent {id}'s completion to the parent {times} times"
        ));
    }
    let turn = Duration::from_millis(shape.script.steps_max * shape.script.step_latency_ms_max);
    nanocode_platform::sleep(turn).await;
    if let Some((request, times)) = ledger.repeated_request(ROUTE_SESSION) {
        return Err(format!(
            "two dispatchers racing over one completion began the parent's turn {request} {times} times"
        ));
    }
    if let Some(id) = ids.iter().find(|id| !routed.contains_key(id)) {
        return Err(format!(
            "neither of two dispatchers routed agent {id}'s completion to the parent"
        ));
    }
    control
        .close_all(ROUTE_SESSION)
        .await
        .map_err(|error| format!("close_all after the route check failed: {error}"))?;
    drop((registry, updates, parent, events));
    Ok(())
}

const KEPT_SESSION: &str = "kept-once";

async fn kept_once(shape: &Shape, ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        KEPT_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let tools = nanocode_subagents::install_tools(
        WaitTools::default(),
        root.clone(),
        Arc::clone(&registry),
    )
    .map_err(shown)?;
    let child = format!("child-{}", ledger.counts().spawned);
    let [id] = nanocode_subagents::start_agents(&root, &registry, KEPT_SESSION, tasks(1))
        .await
        .map_err(|error| format!("start_agents for the kept result check failed: {error}"))?
        .into_iter()
        .map(|report| report.agent_id)
        .collect::<Vec<_>>()[..]
    else {
        return Err("start_agents started other than one agent for one task".to_owned());
    };
    let (_, input) = ledger
        .pending_turn(&child)
        .ok_or_else(|| format!("agent {id} has no running turn to submit from"))?;
    let revision = input["instruction_revision"].as_u64();
    let submit = tools
        .inner
        .iter()
        .find(|tool| tool.definition().name() == "submit_result")
        .ok_or("the subagent tools have no submit_result")?;
    let context =
        ToolContext::new("sim", &child, "submit", &[], 1000).with_instruction_revision(revision);
    submit
        .execute(
            ToolInput::Function(
                serde_json::value::to_raw_value(&serde_json::json!({"output": "kept"}))
                    .map_err(shown)?,
            ),
            context,
        )
        .await
        .map_err(|error| format!("agent {id}'s submit_result failed: {error:?}"))?;
    let poll = Duration::from_millis(shape.script.step_latency_ms_min);
    let settled = async || -> Result<AgentStatus, String> {
        loop {
            let listed = registry
                .directory(KEPT_SESSION, true, false)
                .await
                .map_err(shown)?;
            if let Some(entry) = listed.iter().find(|entry| entry.agent_id == id)
                && !entry.status.is_active()
            {
                return Ok(entry.status.clone());
            }
            nanocode_platform::sleep(poll).await;
        }
    };
    let status = settled().await?;
    if !matches!(status, AgentStatus::Completed { .. }) {
        return Err(format!(
            "agent {id} ended {status:?} after its submit_result was accepted"
        ));
    }
    let (parent, events) = ledger.agent(KEPT_SESSION, simulated_model());
    let first = registry.deliver_completions(&parent, KEPT_SESSION).await;
    if !first
        .iter()
        .any(|(routed, result)| *routed == id && matches!(result, Ok(true)))
    {
        return Err(format!(
            "agent {id}'s completion was not routed to the parent: {first:?}"
        ));
    }
    registry
        .send_message(
            KEPT_SESSION,
            None,
            id,
            MessagePriority::Deferred,
            MessagePurpose::Coordinate,
            None,
            "follow-up".to_owned(),
        )
        .await
        .map_err(|error| format!("a message to completed agent {id} failed: {error}"))?;
    nanocode_platform::sleep(poll).await;
    let status = settled().await?;
    if !matches!(status, AgentStatus::Completed { .. }) {
        return Err(format!(
            "agent {id} ended {status:?} after a follow-up turn that kept its result"
        ));
    }
    if ledger.pending_turn(KEPT_SESSION).is_none() {
        return Err(format!(
            "the parent read agent {id}'s completion before its follow-up turn ended"
        ));
    }
    let turn = Duration::from_millis(shape.script.steps_max * shape.script.step_latency_ms_max);
    nanocode_platform::sleep(turn).await;
    let again = registry.deliver_completions(&parent, KEPT_SESSION).await;
    if let Some((_, result)) = again.iter().find(|(routed, _)| *routed == id) {
        return Err(format!(
            "a follow-up turn of agent {id} that kept its result while the parent's run held its unread completion sent that result to the parent again: {result:?}"
        ));
    }
    control
        .close_all(KEPT_SESSION)
        .await
        .map_err(|error| format!("close_all after the kept result check failed: {error}"))?;
    drop((registry, updates, parent, events, root));
    Ok(())
}

const PLAIN_FINAL_SESSION: &str = "plain-final";

async fn plain_final_message_accepted(
    shape: &Shape,
    ledger: &Arc<Ledger>,
) -> Result<(), String> {
    let poll = Duration::from_millis(shape.script.step_latency_ms_min);
    let cases = [
        (
            "plain-final-string",
            serde_json::json!({ "type": "string" }),
            "plain answer",
            serde_json::json!("plain answer"),
        ),
        (
            "plain-final-object",
            serde_json::json!({
                "type": "object",
                "required": ["answer"],
                "properties": { "answer": { "type": "string" } }
            }),
            "Summary:\n{\"answer\": \"structured\"}",
            serde_json::json!({ "answer": "structured" }),
        ),
    ];
    for (session_id, output_schema, final_message, expected) in cases {
        let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
        let root = AgentHandle::new(
            session_id,
            simulated_model(),
            Arc::new(ScriptedFactory::with_final_message(
                Arc::clone(ledger),
                final_message,
            )),
        );
        let [id] = nanocode_subagents::start_agents(
            &root,
            &registry,
            session_id,
            vec![AgentTask {
                role: "worker".to_owned(),
                task: format!("{PLAIN_FINAL_SESSION} {session_id}"),
                output_schema,
            }],
        )
        .await
        .map_err(|error| format!("start_agents for {session_id} failed: {error}"))?
        .into_iter()
        .map(|report| report.agent_id)
        .collect::<Vec<_>>()[..]
        else {
            return Err(format!("start_agents for {session_id} returned unexpected count"));
        };
        let status = loop {
            let listed = registry
                .directory(session_id, true, false)
                .await
                .map_err(shown)?;
            if let Some(entry) = listed.iter().find(|entry| entry.agent_id == id)
                && !entry.status.is_active()
            {
                break entry.status.clone();
            }
            nanocode_platform::sleep(poll).await;
        };
        match status {
            AgentStatus::Completed { output } if output == expected => {}
            other => {
                return Err(format!(
                    "{session_id} agent {id} settled {other:?} instead of Completed({expected:?})"
                ));
            }
        }
        control
            .close_all(session_id)
            .await
            .map_err(|error| format!("close_all for {session_id} failed: {error}"))?;
        drop((registry, updates, root));
    }
    Ok(())
}

const DIRECTORY_SESSION: &str = "directory";
const DIRECTORY_CHILDREN: u64 = 3;

async fn call_subagent_tool(
    tools: &WaitTools,
    name: &str,
    args: Value,
    context: ToolContext<'_>,
) -> Result<ToolOutput, String> {
    let tool = tools
        .inner
        .iter()
        .find(|tool| tool.definition().name() == name)
        .ok_or_else(|| format!("the subagent tools have no {name}"))?;
    let args = serde_json::value::to_raw_value(&args).map_err(shown)?;
    let output = tool
        .execute(ToolInput::Function(args), context)
        .await
        .map_err(shown)?;
    if !output.success {
        return Err(format!("{name} failed: {:?}", output.output));
    }
    Ok(output)
}

async fn list_selection(shape: &Shape, ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        DIRECTORY_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let tools = nanocode_subagents::install_tools(
        WaitTools::default(),
        root.clone(),
        Arc::clone(&registry),
    )
    .map_err(shown)?;
    let child_start = ledger.counts().spawned;
    let started = nanocode_subagents::start_agents(
        &root,
        &registry,
        DIRECTORY_SESSION,
        tasks(DIRECTORY_CHILDREN),
    )
    .await
    .map_err(shown)?;
    let [_, second, third] = started.as_slice() else {
        return Err(format!(
            "start_agents started {} directory children",
            started.len()
        ));
    };
    let active = list_agents_tool(&tools, serde_json::json!({"agent_ids": [second.agent_id]}))
        .await?
        .structured_result();
    let Some([agent]) = active["agents"].as_array().map(Vec::as_slice) else {
        return Err(format!(
            "the active filter returned the wrong rows: {active}"
        ));
    };
    if agent["agent_id"] != serde_json::json!(second.agent_id)
        || agent["status"]["state"] != "running"
    {
        return Err(format!(
            "the active filter returned the wrong agent: {active}"
        ));
    }
    submit_directory_results(&tools, ledger, child_start, &started).await?;
    let turn = Duration::from_millis(shape.script.steps_max * shape.script.step_latency_ms_max);
    nanocode_platform::sleep(turn + Duration::from_millis(shape.script.step_latency_ms_min)).await;
    registry
        .close(DIRECTORY_SESSION, third.agent_id)
        .await
        .map_err(shown)?;
    let expected = registry
        .directory(DIRECTORY_SESSION, true, false)
        .await
        .map_err(shown)?;
    let [first, second, third] = expected.as_slice() else {
        return Err(format!(
            "the directory has {} rows after settling",
            expected.len()
        ));
    };
    check_list_pages(&tools, first, third).await?;
    check_listing_delivery(&registry, &tools, first, second).await?;
    check_default_listing(&tools, &expected).await?;
    control.close_all(DIRECTORY_SESSION).await.map_err(shown)?;
    drop((registry, updates));
    Ok(())
}

async fn submit_directory_results(
    tools: &WaitTools,
    ledger: &Arc<Ledger>,
    child_start: u64,
    started: &[AgentStartReport],
) -> Result<(), String> {
    for (offset, report) in started.iter().enumerate() {
        let child = format!(
            "child-{}",
            child_start + u64::try_from(offset).map_err(shown)?
        );
        let (_, input) = ledger
            .pending_turn(&child)
            .ok_or_else(|| format!("agent {} has no running turn", report.agent_id))?;
        let context = ToolContext::new("sim", &child, "submit", &[], DEFAULT_TOOL_OUTPUT_TOKENS)
            .with_instruction_revision(input["instruction_revision"].as_u64());
        let output = call_subagent_tool(
            tools,
            "submit_result",
            serde_json::json!({"output": report.agent_id}),
            context,
        )
        .await?
        .structured_result();
        if output["accepted"] != true {
            return Err(format!("the submitted result was rejected: {output}"));
        }
    }
    Ok(())
}

fn directory_context(call_id: &str) -> ToolContext<'_> {
    ToolContext::new(
        "sim",
        DIRECTORY_SESSION,
        call_id,
        &[],
        DEFAULT_TOOL_OUTPUT_TOKENS,
    )
}

async fn list_agents_tool(tools: &WaitTools, args: Value) -> Result<ToolOutput, String> {
    call_subagent_tool(tools, "list_agents", args, directory_context("list")).await
}

async fn check_default_listing(
    tools: &WaitTools,
    expected: &[AgentDirectoryEntry],
) -> Result<(), String> {
    use serde_json::json;
    let omitted = list_agents_tool(tools, json!({})).await?;
    let expected_default = ToolOutput::json(&json!({"agents": []}));
    if omitted.output.structured_result() != expected_default.output.structured_result() {
        return Err(format!("default listing changed: {:?}", omitted.output));
    }
    let full = list_agents_tool(tools, json!({"include_completed": true})).await?;
    let explicit = list_agents_tool(
        tools,
        json!({"include_completed": true, "include_output": true}),
    )
    .await?;
    let expected_full = ToolOutput::json(&json!({"agents": expected}));
    let text = full.output.structured_result();
    if text != expected_full.output.structured_result()
        || text != explicit.output.structured_result()
    {
        return Err("the full listing changed with output enabled".to_owned());
    }
    Ok(())
}

async fn check_list_pages(
    tools: &WaitTools,
    first: &AgentDirectoryEntry,
    third: &AgentDirectoryEntry,
) -> Result<(), String> {
    use serde_json::json;
    let list =
        async |args| Ok::<_, String>(list_agents_tool(tools, args).await?.structured_result());
    let ids = [
        third.agent_id,
        first.agent_id,
        third.agent_id,
        AgentId::new(u64::MAX),
    ];
    let page = list(json!({
        "agent_ids": ids, "include_completed": true, "include_output": false, "limit": 1,
    }))
    .await?;
    let mut first_status = serde_json::to_value(first).map_err(shown)?;
    if first_status["status"].get("output") != Some(&json!(first.agent_id)) {
        return Err(format!(
            "the completed fixture has no result: {first_status}"
        ));
    }
    first_status["status"]
        .as_object_mut()
        .ok_or("missing status object")?
        .remove("output");
    if page != json!({"agents": [first_status], "next_after_agent_id": first.agent_id}) {
        return Err(format!("the first filtered status page differs: {page}"));
    }
    let next = list(json!({
        "agent_ids": ids, "include_completed": true, "include_output": false,
        "limit": 1, "after_agent_id": first.agent_id,
    }))
    .await?;
    let mut third_status = serde_json::to_value(third).map_err(shown)?;
    if third_status.get("last_output") != Some(&json!(third.agent_id)) {
        return Err(format!(
            "the closed fixture has no prior result: {third_status}"
        ));
    }
    third_status
        .as_object_mut()
        .ok_or("missing directory row")?
        .remove("last_output");
    if next != json!({"agents": [third_status]}) {
        return Err(format!("the last filtered status page differs: {next}"));
    }
    for args in [
        json!({"agent_ids": [], "include_completed": true}),
        json!({"agent_ids": [first.agent_id]}),
    ] {
        let empty = list(args).await?;
        if empty != json!({"agents": []}) {
            return Err(format!("the filter listed excluded agents: {empty}"));
        }
    }
    Ok(())
}

async fn check_listing_delivery(
    registry: &Arc<Registry>,
    tools: &WaitTools,
    first: &AgentDirectoryEntry,
    second: &AgentDirectoryEntry,
) -> Result<(), String> {
    use serde_json::json;
    let full = list_agents_tool(
        tools,
        json!({"agent_ids": [second.agent_id], "include_completed": true, "limit": 1}),
    )
    .await?
    .structured_result();
    if full != json!({"agents": [second]}) {
        return Err(format!("the filtered output page differs: {full}"));
    }
    for invalid in [
        json!({"agent_ids": null, "include_completed": true}),
        json!({"include_output": null, "include_completed": true}),
        json!({"agent_ids": [0], "include_completed": true}),
    ] {
        if list_agents_tool(tools, invalid.clone()).await.is_ok() {
            return Err(format!("invalid list_agents input succeeded: {invalid}"));
        }
    }
    let pending = registry
        .activity(DIRECTORY_SESSION)
        .await
        .pending_completions;
    let revision = first
        .completion_revision
        .ok_or("the completed fixture has no revision")?;
    if pending != [(first.agent_id, revision)] {
        return Err(format!(
            "the listings changed which completion was unread: {pending:?}"
        ));
    }
    let wait = call_subagent_tool(
        tools,
        "wait_agent",
        json!({"agent_ids": [first.agent_id], "timeout_ms": STEP_LATENCY_MS_MIN}),
        directory_context("wait"),
    )
    .await?
    .structured_result();
    if wait["timed_out"] != false
        || wait["agents"][0]["status"].get("output") != Some(&json!(first.agent_id))
        || wait["agents"][0]["completion_revision"] != json!(revision)
    {
        return Err(format!("the wait did not return the unread result: {wait}"));
    }
    Ok(())
}

const ORDER_SESSION: &str = "scope-order";

async fn scoped_in_order(ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        ORDER_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let ids = nanocode_subagents::start_agents(&root, &registry, ORDER_SESSION, tasks(1))
        .await
        .map_err(|error| format!("start_agents for the scope order check failed: {error}"))?
        .into_iter()
        .map(|report| report.agent_id)
        .collect::<Vec<_>>();
    let [id] = ids[..] else {
        return Err(format!(
            "start_agents started {} agents for one task",
            ids.len()
        ));
    };
    let (closed, interrupted) = nanocode_sync::join!(
        registry.close(ORDER_SESSION, id),
        registry.interrupt(ORDER_SESSION, id),
    );
    closed.map_err(|error| format!("closing agent {id} failed: {error}"))?;
    if let Ok(summaries) = interrupted
        && let Some(summary) = summaries.iter().find(|summary| summary.agent_id == id)
        && summary.status != AgentStatus::Closed
    {
        return Err(format!(
            "an interrupt queued behind the close of agent {id} ran before the close finished: it reads the agent as {:?}",
            summary.status
        ));
    }
    control
        .close_all(ORDER_SESSION)
        .await
        .map_err(|error| format!("close_all after the scope order check failed: {error}"))?;
    drop((registry, updates, root));
    Ok(())
}

const RETRY_SESSION: &str = "restore-retry";
const RETRY_FAILED_LOADS: u64 = 1;

struct FailingJournal {
    loads: std::sync::atomic::AtomicU64,
}

impl nanocode_agent_core::backend::ChildJournalStore for FailingJournal {
    fn load(&self) -> nanocode_agent_core::backend::BackendFuture<std::io::Result<Option<String>>> {
        let load = self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if load < RETRY_FAILED_LOADS {
                return Err(std::io::Error::other(format!(
                    "journal load {load} stayed held past its bound"
                )));
            }
            Ok(None)
        })
    }

    fn save(
        &self,
        _payload: String,
        _records: Vec<(Arc<str>, Arc<str>)>,
    ) -> nanocode_agent_core::backend::BackendFuture<std::io::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn load_record(
        &self,
        key: String,
    ) -> nanocode_agent_core::backend::BackendFuture<std::io::Result<String>> {
        Box::pin(async move { Err(std::io::Error::other(format!("no journal record {key}"))) })
    }
}

async fn restore_retried(ledger: &Arc<Ledger>) -> Result<(), String> {
    let journal = Arc::new(FailingJournal {
        loads: std::sync::atomic::AtomicU64::new(0),
    });
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        RETRY_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    )
    .with_child_journal(Some(nanocode_agent_core::backend::ChildJournal::new(
        Arc::clone(&journal) as Arc<dyn nanocode_agent_core::backend::ChildJournalStore>,
    )));
    let start =
        || nanocode_subagents::start_agent(&root, &registry, RETRY_SESSION, tasks(1).remove(0));
    if let Ok(report) = start().await {
        return Err(format!(
            "a start whose journal restore failed started agent {}",
            report.agent_id
        ));
    }
    start().await.map_err(|error| {
        format!("a start after one failed journal restore answers the cached failure: {error}")
    })?;
    let loads = journal.loads.load(std::sync::atomic::Ordering::SeqCst);
    if loads != RETRY_FAILED_LOADS + 1 {
        return Err(format!(
            "a failed journal restore and its retry loaded the journal {loads} times, not {}",
            RETRY_FAILED_LOADS + 1
        ));
    }
    control
        .close_all(RETRY_SESSION)
        .await
        .map_err(|error| format!("close_all after the restore retry check failed: {error}"))?;
    drop((registry, updates, root));
    Ok(())
}

const QUEUED_SESSION: &str = "capacity-queued";
const QUEUED_LIMIT: u64 = 1;

async fn capacity_queued(ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    registry.set_max_concurrency(usize::try_from(QUEUED_LIMIT).expect("a sim limit fits"));
    let root = AgentHandle::new(
        QUEUED_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let wanted = QUEUED_LIMIT + 1;
    let batch = tasks(wanted);
    let refused =
        match nanocode_subagents::start_agents(&root, &registry, QUEUED_SESSION, batch).await {
            Ok(reports) => {
                return Err(format!(
                    "{} spawns past a concurrency limit of {QUEUED_LIMIT} all started",
                    reports.len()
                ));
            }
            Err(error) => error,
        };
    let queued = refused
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
        .and_then(|inner| inner.downcast_ref::<nanocode_subagents::SpawnQueued>())
        .copied();
    let expected = nanocode_subagents::SpawnQueued {
        limit: QUEUED_LIMIT,
        running: 0,
        wanted,
    };
    if queued != Some(expected) {
        return Err(format!(
            "a spawn batch past the concurrency limit answered {refused}, not a typed queued answer"
        ));
    }
    nanocode_subagents::start_agent(&root, &registry, QUEUED_SESSION, tasks(1).remove(0))
        .await
        .map_err(|error| format!("a spawn after a queued answer failed: {error}"))?;
    control
        .close_all(QUEUED_SESSION)
        .await
        .map_err(|error| format!("close_all after the capacity check failed: {error}"))?;
    drop((registry, updates, root));
    Ok(())
}

const CLAIM_SESSION: &str = "residency-claims";
const CLAIM_SENDS: usize = 4;
const CLAIM_SETTLE: Duration = Duration::from_secs(600);

async fn restored_once(ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    registry.set_max_resident(0);
    let root = AgentHandle::new(
        CLAIM_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let ids = nanocode_subagents::start_agents(&root, &registry, CLAIM_SESSION, tasks(1))
        .await
        .map_err(|error| format!("start_agents for the residency claim check failed: {error}"))?
        .into_iter()
        .map(|report| report.agent_id)
        .collect::<Vec<_>>();
    let [id] = ids[..] else {
        return Err(format!(
            "start_agents started {} agents for one task",
            ids.len()
        ));
    };
    nanocode_platform::sleep(CLAIM_SETTLE).await;
    let before = ledger.counts().restored;
    let sent = nanocode_sync::future::join_all((0..CLAIM_SENDS).map(|send| {
        registry.send_message(
            CLAIM_SESSION,
            None,
            id,
            MessagePriority::Deferred,
            MessagePurpose::Coordinate,
            None,
            format!("message {send}"),
        )
    }))
    .await;
    let restored = ledger.counts().restored - before;
    if restored > 1 {
        return Err(format!(
            "{CLAIM_SENDS} messages to evicted agent {id} restored it {restored} times: a restore ran while another held its residency claim"
        ));
    }
    if let Some(error) = sent.into_iter().find_map(Result::err) {
        return Err(format!("a message to evicted agent {id} failed: {error}"));
    }
    control
        .close_all(CLAIM_SESSION)
        .await
        .map_err(|error| format!("close_all after the residency claim check failed: {error}"))?;
    drop((registry, updates, root));
    Ok(())
}

const ASIDE_SESSION: &str = "scope-stops";
const ASIDE_QUEUED: Duration = Duration::from_millis(1);

async fn stopped_aside(ledger: &Arc<Ledger>) -> Result<(), String> {
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        ASIDE_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    );
    let ids = nanocode_subagents::start_agents(&root, &registry, ASIDE_SESSION, tasks(2))
        .await
        .map_err(|error| format!("start_agents for the scope stop check failed: {error}"))?
        .into_iter()
        .map(|report| report.agent_id)
        .collect::<Vec<_>>();
    let [closing, closed] = ids[..] else {
        return Err(format!(
            "start_agents started {} agents for two tasks",
            ids.len()
        ));
    };
    registry
        .close(ASIDE_SESSION, closed)
        .await
        .map_err(|error| format!("closing agent {closed} failed: {error}"))?;
    let ((close, close_at), (interrupt_from, interrupt_at)) = nanocode_sync::join!(
        async {
            let close = registry.close(ASIDE_SESSION, closing).await;
            (close, nanocode_platform::now())
        },
        async {
            nanocode_platform::sleep(ASIDE_QUEUED).await;
            let from = nanocode_platform::now();
            drop(registry.interrupt(ASIDE_SESSION, closed).await);
            (from, nanocode_platform::now())
        },
    );
    close.map_err(|error| format!("closing agent {closing} failed: {error}"))?;
    if close_at > interrupt_from && interrupt_at >= close_at {
        return Err(format!(
            "an interrupt of closed agent {closed} waited {}ms for the harness stop of agent {closing}",
            interrupt_at
                .saturating_duration_since(interrupt_from)
                .as_millis()
        ));
    }
    control
        .close_all(ASIDE_SESSION)
        .await
        .map_err(|error| format!("close_all after the scope stop check failed: {error}"))?;
    control.shutdown().await;
    let kept = registry.scope_locks_kept();
    if kept > 0 {
        return Err(format!(
            "the registry keeps the job state of {kept} scopes after it released them"
        ));
    }
    drop((registry, updates, root));
    Ok(())
}

struct Watched {
    inner: nanocode_gates::GateStateStore,
    writes: Arc<std::sync::atomic::AtomicU64>,
}

impl Watched {
    fn wrote(&self) {
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl StateStore for Watched {
    fn facts(&self) -> Option<Arc<dyn nanocode_durability_core::FactLogs>> {
        self.inner.facts()
    }

    fn facts_only(&self) -> bool {
        self.inner.facts_only()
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
        self.wrote();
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

struct Untooled;

impl nanocode_gates::Tools for Untooled {
    fn effect(&self, _tool: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::None
    }
}

fn facts_store(writes: &Arc<std::sync::atomic::AtomicU64>) -> Watched {
    let facts = nanocode_gates::GateFacts::new(nanocode_gates::GateConfig {
        store: Arc::new(nanocode_gatelog::MemoryGates::new()),
        policy: nanocode_gates::Policy {
            codec: nanocode_gatelog::Codec::Plain,
            at_risk: nanocode_gatelog::AtRisk { max: None },
            seen: nanocode_gates::Window::Turns(FACTS_SEEN_TURNS),
            thinking: nanocode_gatelog::ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(Untooled),
        workspace: None,
    });
    Watched {
        inner: nanocode_gates::GateStateStore::new(Arc::new(facts)),
        writes: Arc::clone(writes),
    }
}

async fn facts_unjournaled(ledger: &Arc<Ledger>) -> Result<(), String> {
    let writes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let session = nanocode_durability::DurableSession::open(facts_store(&writes), FACTS_SESSION)
        .await
        .map_err(|error| format!("opening a facts-only root session failed: {error}"))?;
    let opened = writes.load(std::sync::atomic::Ordering::Acquire);
    let (registry, control, updates) = nanocode_subagents::channel(DEFAULT_MAX_SUBAGENTS);
    let root = AgentHandle::new(
        FACTS_SESSION,
        simulated_model(),
        Arc::new(ScriptedFactory::new(Arc::clone(ledger))),
    )
    .with_child_journal(Some(session.child_journal()));
    nanocode_subagents::start_agents(&root, &registry, FACTS_SESSION, tasks(FACTS_CHILDREN))
        .await
        .map_err(|error| format!("start_agents for a facts-only root failed: {error}"))?;
    control
        .persist(FACTS_SESSION)
        .await
        .map_err(|error| format!("persisting a facts-only root's task tree failed: {error}"))?;
    control
        .close_all(FACTS_SESSION)
        .await
        .map_err(|error| format!("close_all for a facts-only root failed: {error}"))?;
    let wrote = writes.load(std::sync::atomic::Ordering::Acquire) - opened;
    if wrote > 0 {
        return Err(format!(
            "a facts-only root's task tree made {wrote} state store writes; its sessions' facts are its only record"
        ));
    }
    drop((registry, updates, root, session));
    Ok(())
}

async fn drive(shape: &Shape, ledger: &Arc<Ledger>, clock: &Arc<Clock>) -> Result<u64, String> {
    let run = build(ledger, shape);
    nanocode_subagents::start_agents(
        &run.root,
        &run.registry,
        ROOT_SESSION,
        tasks(shape.children),
    )
    .await
    .map_err(|error| format!("start_agents failed: {error}"))?;
    ledger.trace("started");
    let retired = pooled(&run, shape, clock).await?;
    ledger.trace("pooled");
    let hosted = hosted(shape).await?;
    if hosted > 0 {
        ledger.trace("hosted");
    }
    if run.plane.is_some() {
        steer_running(&run).await?;
        ledger.trace("steered");
    }
    nanocode_platform::sleep(shape.stop_after).await;
    if let Some(plane) = &run.plane {
        board_agrees(&run, plane, false).await?;
    }
    ledger.trace("stop");
    crate::boardagents::stop_hosting();
    let took_ms = stop(&run, shape, clock).await?;
    ledger.trace("stopped");
    nanocode_platform::sleep(RUNTIME_STOP_TIMEOUT).await;
    judge(&run, shape, ledger, &retired, hosted).await?;
    drop(run.updates);
    waits_once(ledger, WaitCarrier::Direct).await?;
    waits_once(ledger, WaitCarrier::Transferred).await?;
    waits_once(ledger, WaitCarrier::Discarded).await?;
    for scenario in WaitClaim::ALL {
        waits_admitted(shape, ledger, scenario).await?;
    }
    redelivered(shape, ledger).await?;
    ledger.trace("redelivered");
    routed_once(shape, ledger).await?;
    ledger.trace("routed once");
    kept_once(shape, ledger).await?;
    ledger.trace("kept once");
    plain_final_message_accepted(shape, ledger).await?;
    ledger.trace("plain final accepted");
    list_selection(shape, ledger).await?;
    scoped_in_order(ledger).await?;
    ledger.trace("scoped in order");
    restored_once(ledger).await?;
    ledger.trace("restored once");
    restore_retried(ledger).await?;
    ledger.trace("restore retried");
    capacity_queued(ledger).await?;
    ledger.trace("capacity queued");
    stopped_aside(ledger).await?;
    ledger.trace("stopped aside");
    facts_unjournaled(ledger).await?;
    ledger.trace("facts unjournaled");
    Ok(took_ms)
}

pub fn simulate(seed: u64, mutation: AgentsMutation) -> AgentOutcome {
    if mutation == AgentsMutation::BoardFailuresUnread {
        nanocode_board::sim::mutate(nanocode_board::sim::Mutation::SubagentFailuresUnread);
    }
    if mutation == AgentsMutation::PoolRetireKeepsAgent {
        nanocode_board::sim::mutate(nanocode_board::sim::Mutation::PoolRetireKeepsAgent);
    }
    if mutation == AgentsMutation::PoolForgetsIntent {
        nanocode_board::sim::mutate(nanocode_board::sim::Mutation::PoolForgetsIntent);
    }
    if mutation == AgentsMutation::WaitRepeatsIds {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitRepeatsIds);
    }
    if mutation == AgentsMutation::WaitRepeatsUnread {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitRepeatsUnread);
    }
    if mutation == AgentsMutation::WaitIgnoresCarrierRelease {
        nanocode_subagents::sim::mutate(
            nanocode_subagents::sim::Mutation::WaitIgnoresCarrierRelease,
        );
    }
    if mutation == AgentsMutation::WaitKeepsOriginTurn {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitKeepsOriginTurn);
    }
    if mutation == AgentsMutation::WaitForgetsDiscard {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitForgetsDiscard);
    }
    if mutation == AgentsMutation::RestoreRemembersWaits {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::RestoreRemembersWaits);
    }
    if mutation == AgentsMutation::RouteSkipsClaim {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::RouteSkipsClaim);
    }
    if mutation == AgentsMutation::ScopeJobsOverlap {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::ScopeJobsOverlap);
    }
    if mutation == AgentsMutation::RestoreSharesClaim {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::RestoreSharesClaim);
    }
    if mutation == AgentsMutation::ScopeJobsStopInline {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::ScopeJobsStopInline);
    }
    if mutation == AgentsMutation::ScopeLocksKept {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::ScopeLocksKept);
    }
    if mutation == AgentsMutation::RestoreFailureCached {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::RestoreFailureCached);
    }
    if mutation == AgentsMutation::CapacityUntyped {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::CapacityUntyped);
    }
    if mutation == AgentsMutation::KeptRedelivered {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::KeptRedelivered);
    }
    if mutation == AgentsMutation::FactsJournaled {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::FactsJournaled);
    }
    if mutation == AgentsMutation::DirectoryIgnoresIds {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::DirectoryIgnoresIds);
    }
    if mutation == AgentsMutation::DirectoryIncludesOutput {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::DirectoryIncludesOutput);
    }
    if mutation == AgentsMutation::DirectoryObservesStatus {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::DirectoryObservesStatus);
    }
    if mutation == AgentsMutation::WaitNeedsRootWatch {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitNeedsRootWatch);
    }
    if mutation == AgentsMutation::WaitKeepsRetiredClaim {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitKeepsRetiredClaim);
    }
    if mutation == AgentsMutation::WaitIgnoresReturnedRevision {
        nanocode_subagents::sim::mutate(
            nanocode_subagents::sim::Mutation::WaitIgnoresReturnedRevision,
        );
    }
    if mutation == AgentsMutation::WaitSharesAdmittedClaim {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitSharesAdmittedClaim);
    }
    if mutation == AgentsMutation::WaitReadsCutCarrier {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitReadsCutCarrier);
    }
    if mutation == AgentsMutation::WaitParksAnyCancel {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitParksAnyCancel);
    }
    if mutation == AgentsMutation::WaitReadsOmittedCarrier {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitReadsOmittedCarrier);
    }
    if mutation == AgentsMutation::WaitDropsUnread {
        nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::WaitDropsUnread);
    }
    if mutation == AgentsMutation::CodeModeBindsPostCell {
        nanocode_code_mode::sim::mutate(nanocode_code_mode::sim::Mutation::BindsPostCell);
    }
    if mutation == AgentsMutation::PlainFinalMessageRejected {
        nanocode_subagents::sim::mutate(
            nanocode_subagents::sim::Mutation::PlainFinalMessageRejected,
        );
    }
    let shape = Shape::of(seed, mutation);
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let ledger = Ledger::new(seed, shape.script, Arc::clone(&clock));
    let result = RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(&clock), Rng::derive(seed, "scheduler"));
    let task: Task<'_> = Box::pin(async {
        let outcome = drive(&shape, &ledger, &clock).await;
        result.replace(Some(outcome));
    });
    let ended = executor.run(vec![task], None);
    let outcome = match (ended, result.into_inner()) {
        (_, Some(outcome)) => outcome,
        (Ended::Stuck, None) => Err("every task waits and no timer is set".to_owned()),
        (ended, None) => Err(format!("the run ended {ended:?} without a verdict")),
    };
    let stop_ms = *outcome.as_ref().unwrap_or(&0);
    nanocode_board::sim::mutate(nanocode_board::sim::Mutation::None);
    nanocode_subagents::sim::mutate(nanocode_subagents::sim::Mutation::None);
    AgentOutcome {
        digest: ledger.digest(),
        wrong: outcome.err(),
        stats: AgentStats::of(&shape, ledger.counts(), stop_ms),
        shape: shape.describe(),
    }
}

pub fn run_seed(seed: u64, mutation: AgentsMutation) -> AgentOutcome {
    std::panic::catch_unwind(|| simulate(seed, mutation)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
            .unwrap_or_default();
        AgentOutcome {
            digest: 0,
            wrong: Some(format!("panic: {message}")),
            stats: AgentStats::default(),
            shape: String::new(),
        }
    })
}
