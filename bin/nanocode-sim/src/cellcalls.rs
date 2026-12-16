mod lazy;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use nanocode_code_mode::{
    CodeModeToolset, ToolContext, ToolDefinition, ToolOutput, ToolOutputBody,
    code_mode::{
        CELL_JOURNAL_VERSION, CellJournal, CellJournalSink, CellJournalUpdate, CellJournals,
        CodeModeRuntime,
    },
    embedded::{
        CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeNotification, CodeModeObserver,
        CodeModeUpdate, HostFuture, NestedToolCall, OwnedToolContext,
    },
    remote::{
        CodeModeExecutors, ExecutorOptions, HandActivity, HandBrain, HandCore, HandHost, HandRoute,
        HandSession, RemoteClient, RemoteDelivery, RemoteFrame, RemoteLink, RemoteOperation,
    },
    sim::{Mutation as CodeModeMutation, mutate as mutate_code_mode, nested_overlap},
};
use nanocode_code_mode_engine::{
    CellTools, EmbeddedHost, Interrupt, RuntimeEvent, embedded_snapshot_loads,
    sim::{Mutation as EngineMutation, mutate as mutate_engine},
};
use nanocode_sync::mpsc;
use nanocode_sync::watch;
use nanocode_tool_runtime::{SessionEnvironment, Tools, runtime::ToolRuntime};
use serde_json::{Value, json};

use crate::{
    executor::Clock,
    rng::{FNV_OFFSET, Rng, fnv},
};

const CALLS_MIN: u64 = 1_000;
const CALLS_MAX: u64 = 30_000;
const BATCH_MAX: u64 = 500;
const PAD_MAX: u64 = 64;
const OBSERVER_YIELD_MS: u64 = 10;
const OBSERVER_SPINS_MAX: u64 = 100_000;
const OVERLAP_CALLS_MAX: u64 = 8;
const OVERLAP_TICKS: u64 = 8;
const OVERLAP_TICK_NS: u64 = 1_000_000;
const IDLE_SESSIONS: Range<u64> = 1..9;
const CATALOG_TOOLS: Range<u64> = 1..400;
const CATALOG_FIELDS: Range<u64> = 1..12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellCallsMutation {
    None,
    CrossResults,
    RootRecoveryUnbound,
    AdmissionHeld,
    AdmitsStale,
    ObserverSaveHeld,
    NestedEndsFirst,
    NestedStartsFirst,
    ImageNotInflated,
    FinishedKeepsCell,
    TurnKeepsCatalog,
    TurnKeepsMetadata,
    HeldSkipsTools,
    UnsharedToolMetadata,
    FailureDropsDelivered,
    ForceRemote10sYield,
    CellsUngated,
}

impl CellCallsMutation {
    const ALL: [Self; 17] = [
        Self::None,
        Self::CrossResults,
        Self::RootRecoveryUnbound,
        Self::AdmissionHeld,
        Self::AdmitsStale,
        Self::ObserverSaveHeld,
        Self::NestedEndsFirst,
        Self::NestedStartsFirst,
        Self::ImageNotInflated,
        Self::FinishedKeepsCell,
        Self::TurnKeepsCatalog,
        Self::TurnKeepsMetadata,
        Self::HeldSkipsTools,
        Self::UnsharedToolMetadata,
        Self::FailureDropsDelivered,
        Self::ForceRemote10sYield,
        Self::CellsUngated,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CrossResults => "cross_results",
            Self::RootRecoveryUnbound => "root_recovery_unbound",
            Self::AdmissionHeld => "admission_held",
            Self::AdmitsStale => "admits_stale",
            Self::ObserverSaveHeld => "observer_save_held",
            Self::NestedEndsFirst => "nested_ends_first",
            Self::NestedStartsFirst => "nested_starts_first",
            Self::ImageNotInflated => "image_not_inflated",
            Self::FinishedKeepsCell => "finished_keeps_cell",
            Self::TurnKeepsCatalog => "turn_keeps_catalog",
            Self::TurnKeepsMetadata => "turn_keeps_metadata",
            Self::HeldSkipsTools => "held_skips_tools",
            Self::UnsharedToolMetadata => "unshared_tool_metadata",
            Self::FailureDropsDelivered => "failure_drops_delivered",
            Self::ForceRemote10sYield => "force_remote_10s_yield",
            Self::CellsUngated => "cells_ungated",
        }
    }

    pub fn names() -> String {
        Self::ALL[1..]
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CellCallsStats {
    pub seeds: u64,
    pub calls: u64,
    pub batches: u64,
}

impl CellCallsStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.calls += other.calls;
        self.batches += other.batches;
    }
}

pub struct CellCallsOutcome {
    pub digest: u64,
    pub shape: String,
    pub stats: CellCallsStats,
    pub wrong: Option<String>,
}

fn block<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}

fn drive(
    host: &mut EmbeddedHost,
    calls: u64,
    pad: &str,
    mutation: CellCallsMutation,
    digest: &mut u64,
) -> Result<(), String> {
    let mut seen = vec![false; usize::try_from(calls).expect("a call count fits in usize")];
    let mut received = 0_u64;
    let mut previous = 0_u64;

    loop {
        match block(host.read_event()).map_err(|error| format!("read_event: {error}"))? {
            RuntimeEvent::ToolCall { id, input, .. } => {
                let index = input.get("i").and_then(Value::as_u64).ok_or_else(|| {
                    format!("cell_call_once: call {id} carries no index: {input}")
                })?;
                let slot = usize::try_from(index)
                    .ok()
                    .and_then(|index| seen.get_mut(index))
                    .ok_or_else(|| {
                        format!("cell_call_once: call {id} names index {index} of {calls}")
                    })?;
                if *slot {
                    return Err(format!(
                        "cell_call_once: index {index} reached the host twice (call {id}, {received} received)"
                    ));
                }
                *slot = true;
                received += 1;
                *digest = fnv(*digest, &index.to_le_bytes());

                let answer = if mutation == CellCallsMutation::CrossResults && received > 1 {
                    previous
                } else {
                    index
                };
                previous = index;
                let encoded = json!({ "i": answer, "p": pad }).to_string();
                host.send_tool_result(1, id, encoded, true)
                    .map_err(|error| format!("send_tool_result: {error}"))?;
            }
            RuntimeEvent::Done { stored, .. } => {
                if received != calls {
                    return Err(format!(
                        "cell_call_once: {received} of {calls} calls reached the host"
                    ));
                }

                let expected = json!([calls, calls * (calls - 1) / 2]);
                let reported = stored
                    .get("done")
                    .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok());
                if reported.as_ref() != Some(&expected) {
                    return Err(format!(
                        "cell_call_once: the cell reported {reported:?}, not {expected}"
                    ));
                }
                return Ok(());
            }
            RuntimeEvent::Error { message, .. } => {
                return Err(format!("cell failed after {received} calls: {message}"));
            }
            _ => {}
        }
    }
}

fn root_recovery(seed: u64, mutation: CellCallsMutation) -> Result<(), String> {
    let root = format!("cell-calls-{seed}");
    let child = format!("{root}.child");

    for session in [&root, &child] {
        let journals = CellJournals::new();
        let tools = Tools::builder()
            .without_defaults()
            .cell_journals(journals.clone())
            .build()
            .map_err(|error| format!("tools: {error}"))?;
        let tools = if mutation == CellCallsMutation::RootRecoveryUnbound {
            tools
        } else {
            tools.for_session(&SessionEnvironment::new(session, &root))
        };
        drop(ToolRuntime::new_with_tools(
            std::env::temp_dir(),
            Vec::new(),
            &tools,
        ));

        let preempts = journals.preempts_recovery(session);
        if preempts != (*session == root) {
            return Err(format!(
                "root_recovery_preemptible: session {session} of root {root} lets a steer cut its recovered observation short: {preempts}"
            ));
        }
    }
    Ok(())
}

struct StalledJournals {
    gate: watch::Sender<bool>,
    saves: Arc<AtomicU64>,
}

impl CellJournalSink for StalledJournals {
    fn save(&self, _update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn forget(&self, _session_id: &str, _cell_id: u64) -> HostFuture<'static, ()> {
        Box::pin(async {})
    }

    fn load(
        &self,
        _session_id: &str,
    ) -> HostFuture<'static, Result<Vec<nanocode_code_mode::code_mode::CellJournal>, String>> {
        let mut gate = self.gate.subscribe();
        Box::pin(async move {
            gate.wait_for(|open| *open)
                .await
                .map_err(|_| "the journal gate closed".to_owned())?;
            Ok(Vec::new())
        })
    }
}

struct NoTools;

impl CodeModeToolset for NoTools {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        Vec::new()
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        panic!("the admission check's cell has no tool {name}")
    }
}

const fn code_mode_mutation(mutation: CellCallsMutation) -> CodeModeMutation {
    match mutation {
        CellCallsMutation::AdmissionHeld => CodeModeMutation::AdmissionHeld,
        CellCallsMutation::AdmitsStale => CodeModeMutation::AdmitsStale,
        CellCallsMutation::ObserverSaveHeld => CodeModeMutation::ObserverSaveHeld,
        CellCallsMutation::NestedEndsFirst => CodeModeMutation::NestedEndsFirst,
        CellCallsMutation::NestedStartsFirst => CodeModeMutation::NestedStartsFirst,
        CellCallsMutation::FinishedKeepsCell => CodeModeMutation::FinishedKeepsCell,
        CellCallsMutation::TurnKeepsCatalog => CodeModeMutation::TurnKeepsCatalog,
        CellCallsMutation::HeldSkipsTools => CodeModeMutation::HeldSkipsTools,
        CellCallsMutation::UnsharedToolMetadata => CodeModeMutation::UnsharedToolMetadata,
        CellCallsMutation::FailureDropsDelivered => CodeModeMutation::FailureDropsDelivered,
        CellCallsMutation::ForceRemote10sYield => CodeModeMutation::ForceRemote10sYield,
        _ => CodeModeMutation::None,
    }
}

struct GatedSaves {
    gate: watch::Sender<bool>,
}

impl CellJournalSink for GatedSaves {
    fn save(&self, _update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        let mut gate = self.gate.subscribe();
        Box::pin(async move {
            gate.wait_for(|open| *open)
                .await
                .map_err(|_| "the journal gate closed".to_owned())?;
            Ok(())
        })
    }

    fn forget(&self, _session_id: &str, _cell_id: u64) -> HostFuture<'static, ()> {
        Box::pin(async {})
    }
}

struct PendingTool;

impl CodeModeToolset for PendingTool {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![json!({ "kind": "function", "name": "t", "tool_name": "t" })]
    }

    fn execute_nested<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(std::future::pending())
    }
}

fn cell_context(session: &str, call_id: &str) -> OwnedToolContext {
    OwnedToolContext {
        instruction_revision: None,
        model: String::new(),
        session_id: session.to_owned(),
        root_session_id: None,
        call_id: call_id.to_owned(),
        turn_id: None,
        history: Arc::default(),
        output_token_budget: nanocode_code_mode::contract::DEFAULT_TOOL_OUTPUT_TOKENS,
        host_context: None,
        tool_settings: Default::default(),
        cell_gate: None,
        deferred_output: false,
    }
}

fn spin<T>(
    future: &mut std::pin::Pin<&mut impl Future<Output = T>>,
    spawned: &mut Vec<nanocode_platform::HostFuture>,
    clock: &Clock,
) -> Option<T> {
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..OBSERVER_SPINS_MAX {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return Some(value);
        }
        spawned.extend(crate::host::spawned().into_iter().map(|(future, _)| future));
        spawned.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
        if !clock.advance_to_next() {
            std::thread::yield_now();
        }
    }
    None
}

fn observer_save(seed: u64, mutation: CellCallsMutation, clock: &Clock) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let session = format!("cell-observer-{seed}");
    let gate = watch::channel(true).0;
    let mut runtime = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
    runtime.set_journals(CellJournals::with_sink(Arc::new(GatedSaves {
        gate: gate.clone(),
    })));
    let mut spawned = Vec::new();
    let source =
        format!("// @exec: {{\"yield_time_ms\": {OBSERVER_YIELD_MS}}}\nawait tools.t({{}});");
    let exec = runtime.execute(
        &source,
        Arc::new(PendingTool),
        cell_context(&session, &format!("{session}-exec")),
    );
    let mut exec = std::pin::pin!(exec);
    let execution = spin(&mut exec, &mut spawned, clock)
        .ok_or_else(|| "observer_save: the exec never yielded".to_owned())?;
    if !execution.cell.is_some_and(|cell| cell.running) {
        return Err(
            "observer_save: a cell waiting on a tool that never answers stopped".to_owned(),
        );
    }
    gate.send_replace(false);
    let wait = format!("{{\"cell_id\": \"1\", \"yield_time_ms\": {OBSERVER_YIELD_MS}}}");
    let first_context = cell_context(&session, &format!("{session}-wait-1"));
    let mut first = std::pin::pin!(runtime.wait(&wait, first_context.as_context()));
    let first_done = spin(&mut first, &mut spawned, clock);
    if let Some(execution) = first_done {
        return Err(format!(
            "observer_save: a wait answered while its journal saves were stalled (running {:?})",
            execution.cell.map(|cell| cell.running)
        ));
    }
    let second_context = cell_context(&session, &format!("{session}-wait-2"));
    let mut second = std::pin::pin!(runtime.wait(&wait, second_context.as_context()));
    let refused = spin(&mut second, &mut spawned, clock)
        .is_some_and(|execution| !execution.success && execution.cell.is_none());
    gate.send_replace(true);
    if refused {
        return Err(
            "observer_unheld: a wait was refused as busy because a wait that had passed its yield kept the cell's observer claim while its journal save was stalled"
                .to_owned(),
        );
    }
    Ok(())
}

struct Forgets(Arc<AtomicU64>);

impl CellJournalSink for Forgets {
    fn save(&self, _update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn forget(&self, _session_id: &str, _cell_id: u64) -> HostFuture<'static, ()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

struct Catalog(Arc<[Arc<Value>]>);

impl CodeModeToolset for Catalog {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        self.0.iter().map(|tool| Value::clone(tool)).collect()
    }

    fn shared_nested_tool_metadata(&self) -> Arc<[Arc<Value>]> {
        Arc::clone(&self.0)
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        panic!("the idle catalog check's cell calls no tool, yet it called {name}")
    }
}

fn catalog(rng: &mut Rng, seed: u64, session: u64) -> Arc<[Value]> {
    let tools = rng.range(CATALOG_TOOLS.start, CATALOG_TOOLS.end);
    (0..tools)
        .map(|tool| {
            let name = format!("seed{seed}_s{session}_t{tool}");
            let properties = (0..rng.range(CATALOG_FIELDS.start, CATALOG_FIELDS.end))
                .map(|field| (format!("f{field}"), json!({ "type": "string" })))
                .collect::<serde_json::Map<_, _>>();
            json!({
                "kind": "function",
                "name": name,
                "tool_name": name,
                "input_schema": { "type": "object", "properties": properties },
            })
        })
        .collect()
}

fn idle_catalog(seed: u64, mutation: CellCallsMutation, clock: &Clock) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let mut rng = Rng::derive(seed, "cell_calls_idle_catalog");
    let forgets = Arc::new(AtomicU64::new(0));
    let mut runtime = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
    runtime.set_journals(CellJournals::with_sink(Arc::new(Forgets(Arc::clone(
        &forgets,
    )))));
    let control = runtime.control();
    let mut spawned = Vec::new();
    let sessions = rng.range(IDLE_SESSIONS.start, IDLE_SESSIONS.end);
    let mut catalogs = Vec::new();
    for index in 0..sessions {
        let session = format!("cell-idle-{seed}-{index}");
        let metadata: Arc<[Arc<Value>]> = catalog(&mut rng, seed, index)
            .iter()
            .cloned()
            .map(Arc::new)
            .collect();
        catalogs.push((Arc::downgrade(&metadata), metadata.len()));
        let exec = runtime.execute(
            "text('idle')",
            Arc::new(Catalog(metadata)),
            cell_context(&session, &format!("{session}-exec")),
        );
        let mut exec = std::pin::pin!(exec);
        let execution = spin(&mut exec, &mut spawned, clock)
            .ok_or_else(|| format!("idle_catalog: session {index}'s exec never finished"))?;
        if !execution.success || execution.cell.as_ref().is_some_and(|cell| cell.running) {
            return Err(format!(
                "idle_catalog: session {index}'s cell did not finish (success {}, running {:?})",
                execution.success,
                execution.cell.map(|cell| cell.running)
            ));
        }
    }
    let kept = |catalogs: &[(std::sync::Weak<[Arc<Value>]>, usize)]| {
        catalogs
            .iter()
            .filter(|(catalog, _)| catalog.strong_count() > 0)
            .map(|(_, tools)| *tools)
            .collect::<Vec<_>>()
    };
    let (earlier, latest) = catalogs.split_at(catalogs.len() - 1);
    let finished = kept(earlier);
    if !finished.is_empty() {
        return Err(format!(
            "finished_cell_catalog: {} of {sessions} idle sessions keep their finished cell's tool catalog ({finished:?} tools)",
            finished.len()
        ));
    }
    if kept(latest).is_empty() {
        return Err(
            "idle_catalog: the runtime dropped the catalog of the turn's latest cell".to_owned(),
        );
    }
    control.begin_turn();
    let turned = kept(&catalogs);
    if !turned.is_empty() {
        return Err(format!(
            "turn_catalog: the runtime keeps a {turned:?}-tool catalog after the next turn began"
        ));
    }
    let mut forgotten = std::pin::pin!(async {
        while forgets.load(Ordering::SeqCst) < sessions {
            nanocode_platform::sleep(std::time::Duration::from_millis(1)).await;
        }
    });
    if spin(&mut forgotten, &mut spawned, clock).is_none() {
        return Err(format!(
            "finished_cell_forgotten: the next turn forgot {} of {sessions} finished cells' journals",
            forgets.load(Ordering::SeqCst)
        ));
    }
    Ok(())
}

struct CountedTool(Arc<AtomicU64>);

impl CodeModeToolset for CountedTool {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![json!({ "kind": "function", "name": "t", "tool_name": "t" })]
    }

    fn execute_nested<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { ToolOutput::text("ran") })
    }
}

fn gate_journals(
    store: &Arc<nanocode_gatelog::MemoryGates>,
) -> Arc<nanocode_gates::cells::GateCells> {
    nanocode_gates::cells::GateCells::new_sync(
        Arc::clone(store) as Arc<dyn nanocode_gatelog::GateStore + Send + Sync>
    )
}

fn stored_cells(
    store: &Arc<nanocode_gatelog::MemoryGates>,
    session: &str,
    spawned: &mut Vec<nanocode_platform::HostFuture>,
    clock: &Clock,
) -> Result<Vec<(String, bool)>, String> {
    let sink = gate_journals(store);
    let mut load = std::pin::pin!(sink.load(session));
    let journals = spin(&mut load, spawned, clock)
        .ok_or_else(|| "finished_reopen: a journals load never finished".to_owned())??;
    Ok(journals
        .into_iter()
        .map(|journal| (journal.script, journal.finished))
        .collect())
}

fn finished_reopen(seed: u64, mutation: CellCallsMutation, clock: &Clock) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let session = format!("cell-reopen-{seed}");
    let store = Arc::new(nanocode_gatelog::MemoryGates::new());
    let calls = Arc::new(AtomicU64::new(0));
    let opened = || {
        let mut runtime = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
        runtime.set_journals(CellJournals::with_sink(gate_journals(&store)));
        runtime
    };
    let mut spawned = Vec::new();
    {
        let first = opened();
        let exec = first.execute(
            "await tools.t({}); text('first')",
            Arc::new(CountedTool(Arc::clone(&calls))),
            cell_context(&session, &format!("{session}-exec-1")),
        );
        let mut exec = std::pin::pin!(exec);
        let execution = spin(&mut exec, &mut spawned, clock)
            .ok_or_else(|| "finished_reopen: the first exec never finished".to_owned())?;
        if !execution.success || execution.cell.as_ref().is_some_and(|cell| cell.running) {
            return Err(format!(
                "finished_reopen: the first cell did not finish (success {})",
                execution.success
            ));
        }
        first.control().begin_turn();
        let mut settled = std::pin::pin!(nanocode_platform::sleep(
            std::time::Duration::from_millis(5)
        ));
        spin(&mut settled, &mut spawned, clock)
            .ok_or_else(|| "finished_reopen: the next turn's forgets never settled".to_owned())?;
        let kept = stored_cells(&store, &session, &mut spawned, clock)?;
        let [(script, true)] = &kept[..] else {
            return Err(format!(
                "finished_reopen: before the crash the store holds {kept:?}, not the first cell finished"
            ));
        };
        if !script.contains("'first'") {
            return Err(format!(
                "finished_reopen: before the crash the store holds {kept:?}, not the first cell"
            ));
        }
    }
    spawned.clear();
    let second = opened();
    let exec = second.execute(
        "await tools.t({}); text('second')",
        Arc::new(CountedTool(Arc::clone(&calls))),
        cell_context(&session, &format!("{session}-exec-2")),
    );
    let mut exec = std::pin::pin!(exec);
    let execution = spin(&mut exec, &mut spawned, clock)
        .ok_or_else(|| "finished_reopen: the reopened exec never finished".to_owned())?;
    let output = format!("{:?}", execution.output);
    if !execution.success || !output.contains("second") || output.contains("first") {
        return Err(format!(
            "finished_reopen: the reopened exec answered {output} (success {})",
            execution.success
        ));
    }
    let ran = calls.load(Ordering::SeqCst);
    if ran != 2 {
        return Err(format!(
            "finished_reopen: two cells ran their one tool call {ran} times across the crash"
        ));
    }
    let left = stored_cells(&store, &session, &mut spawned, clock)?;
    match left[..] {
        [(ref script, true)] if script.contains("'second'") => Ok(()),
        _ => Err(format!(
            "finished_reopen: after the reopened cell the store holds {left:?}, not only that cell finished"
        )),
    }
}

fn held_journal(rng: &mut Rng, seed: u64, index: u64, session: &str) -> CellJournal {
    CellJournal {
        version: CELL_JOURNAL_VERSION,
        cell_id: index,
        session_id: session.to_owned(),
        origin_call_id: format!("{session}-exec"),
        observer_call_id: None,
        observer_yield_ms: None,
        observer_since_ms: None,
        script: "text('held')".to_owned(),
        tools: catalog(rng, seed, index),
        stored: std::collections::BTreeMap::new(),
        started_at_ms: None,
        prelude: false,
        yield_time_ms: OBSERVER_YIELD_MS,
        max_output_tokens: None,
        content_returned: 0,
        entries: Vec::new(),
        calls: Vec::new(),
        finished: true,
        unloaded: false,
    }
}

fn held_journals(seed: u64, mutation: CellCallsMutation) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let mut rng = Rng::derive(seed, "cell_calls_held_journals");
    let journals = CellJournals::new();
    let empty = journals.held_bytes();
    if empty != 0 {
        return Err(format!(
            "held_journals: an empty journal set reports {empty} held bytes"
        ));
    }
    let sessions = rng.range(IDLE_SESSIONS.start, IDLE_SESSIONS.end);
    let mut restored = Vec::new();
    let mut kept = 0;
    let mut tools = 0;
    for index in 0..sessions {
        let session = format!("cell-held-{seed}-{index}");
        let journal = held_journal(&mut rng, seed, index, &session);
        let whole = serde_json::to_vec(&journal)
            .map_err(|error| format!("held_journals: a journal does not serialize: {error}"))?;
        let catalog = serde_json::to_vec(&journal.tools)
            .map_err(|error| format!("held_journals: a catalog does not serialize: {error}"))?;
        kept += session.len() + whole.len();
        tools += catalog.len();
        restored.push((session, vec![journal]));
    }
    journals.restore_sessions(restored);
    let held = journals.held_bytes();
    if held != kept {
        return Err(format!(
            "held_journals: {sessions} restored journals of {kept} bytes ({tools} of them tool catalogs) report {held} held bytes"
        ));
    }
    Ok(())
}

struct Uncalled;

impl nanocode_tool_runtime::FunctionHandler for Uncalled {
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Value, String>> {
        panic!("the idle registry check's cell calls no tool, yet it called {name}")
    }
}

fn registry_tool(name: &str, fields: u64) -> nanocode_tool_runtime::FunctionTool {
    let properties = (0..fields)
        .map(|field| (format!("f{field}"), json!({ "type": "string" })))
        .collect::<serde_json::Map<_, _>>();
    nanocode_tool_runtime::FunctionTool::new(
        name.to_owned(),
        format!("Tool {name}"),
        json!({ "type": "object", "properties": properties }),
        Arc::new(Uncalled),
    )
}

fn shared_registry(seed: u64, mutation: CellCallsMutation, clock: &Clock) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let mut rng = Rng::derive(seed, "cell_calls_shared_registry");
    let fields = (0..rng.range(CATALOG_TOOLS.start, CATALOG_TOOLS.end))
        .map(|_| rng.range(CATALOG_FIELDS.start, CATALOG_FIELDS.end))
        .collect::<Vec<_>>();
    let runs = rng.range(IDLE_SESSIONS.start, IDLE_SESSIONS.end);
    let mut spawned = Vec::new();
    let mut runtimes = Vec::new();
    for run in 0..runs {
        let mut builder = Tools::builder().without_defaults();
        for (tool, fields) in fields.iter().enumerate() {
            builder = builder.tool(registry_tool(
                &format!("seed{seed}_shared_t{tool}"),
                *fields,
            ));
        }
        builder = builder.tool(registry_tool(&format!("seed{seed}_shared_r{run}"), 1));
        let tools = builder.build().map_err(|error| format!("tools: {error}"))?;
        let runtime = ToolRuntime::new_with_tools(std::env::temp_dir(), Vec::new(), &tools);
        let session = format!("cell-shared-registry-{seed}-{run}");
        let execution = {
            let exec = runtime.execute_code_owned(
                "text('live')",
                cell_context(&session, &format!("{session}-exec")),
            );
            let mut exec = std::pin::pin!(exec);
            spin(&mut exec, &mut spawned, clock)
        }
        .ok_or_else(|| format!("shared_registry: run {run}'s exec never finished"))?
        .map_err(|error| format!("shared_registry: run {run}'s exec failed: {error}"))?;
        if !execution.success {
            return Err(format!("shared_registry: run {run}'s exec did not succeed"));
        }
        runtimes.push(runtime);
    }
    let held = runtimes
        .iter()
        .map(ToolRuntime::nested_tool_metadata)
        .collect::<Vec<_>>();
    let offered = held.first().map_or(0, |metadata| metadata.len());
    if offered <= fields.len() || held.iter().any(|metadata| metadata.len() != offered) {
        return Err(format!(
            "shared_registry: {runs} runs over {} equal tools and one of their own offer {:?} nested tools",
            fields.len(),
            held.iter()
                .map(|metadata| metadata.len())
                .collect::<Vec<_>>()
        ));
    }
    let distinct = held
        .iter()
        .flat_map(|metadata| metadata.iter().map(Arc::as_ptr))
        .collect::<HashSet<_>>();
    let want = offered - 1 + held.len();
    if distinct.len() != want {
        let bytes = held
            .iter()
            .flat_map(|metadata| metadata.iter())
            .map(|tool| tool.to_string().len())
            .sum::<usize>();
        return Err(format!(
            "shared_metadata: {runs} live runs over {} equal tools hold {} distinct nested metadata entries ({bytes} bytes in all), want {want}: each run copies the tools it shares",
            offered - 1,
            distinct.len()
        ));
    }
    drop(runtimes);
    Ok(())
}

struct TimedBashToolset {
    sleep_ms: u64,
    started: Arc<AtomicU64>,
    finished: Arc<AtomicU64>,
}

impl CodeModeToolset for TimedBashToolset {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        vec![
            json!({
                "kind": "function",
                "name": "Bash",
                "tool_name": "Bash",
                "description": "Timed Bash tool for remote yield DST"
            }),
            json!({
                "kind": "function",
                "name": "SlowOther",
                "tool_name": "SlowOther",
                "description": "Unbounded tool without returns_within"
            }),
        ]
    }

    fn returns_within(&self, name: &str, input: &Value) -> Option<Duration> {
        if name != "Bash" || input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        let ms = match input.get("timeout") {
            None => 120_000,
            Some(v) => v
                .as_u64()
                .or_else(|| {
                    v.as_f64()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .map(|n| n.round() as u64)
                })
                .filter(|ms| *ms > 0)?
                .min(600_000),
        };
        Some(Duration::from_millis(ms))
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        self.started.fetch_add(1, Ordering::SeqCst);
        if name == "SlowOther" {
            return Box::pin(std::future::pending());
        }
        let sleep_ms = input
            .get("sleep_ms")
            .and_then(Value::as_u64)
            .unwrap_or(self.sleep_ms);
        let tag = name.to_owned();
        let finished = Arc::clone(&self.finished);
        Box::pin(async move {
            nanocode_platform::sleep(Duration::from_millis(sleep_ms)).await;
            finished.fetch_add(1, Ordering::SeqCst);
            ToolOutput::text(format!("{tag}-done-{sleep_ms}ms"))
        })
    }
}

struct RemoteYieldSession {
    runtime: Arc<CodeModeRuntime>,
    tools: Arc<TimedBashToolset>,
}

impl HandSession for RemoteYieldSession {
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            Ok(self
                .runtime
                .execute_with_updates(
                    source,
                    Arc::clone(&self.tools) as Arc<dyn CodeModeToolset>,
                    context,
                    observer,
                )
                .await)
        })
    }

    fn wait<'a>(
        &'a self,
        input: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            Ok(self
                .runtime
                .wait_with_updates(input, context.as_context(), observer)
                .await)
        })
    }

    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: OwnedToolContext,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async { ToolOutput::text("unused") })
    }

    fn cancel<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        let _ = observer;
        Box::pin(async {})
    }

    fn cancel_turn<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        let _ = observer;
        Box::pin(async {})
    }

    fn detach_turn<'a>(
        &'a self,
        _observers: nanocode_code_mode::remote::DetachedObservers<'a>,
    ) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn begin_turn(&self) {}

    fn preempt(&self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }

    fn settle_preempt(&self) {}

    fn close(&self) -> HostFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct RemoteYieldHandHost {
    tools: Arc<TimedBashToolset>,
}

impl HandHost for RemoteYieldHandHost {
    fn definitions(&self) -> HostFuture<'_, Vec<ToolDefinition>> {
        Box::pin(async {
            vec![
                ToolDefinition::function(
                    "Bash",
                    "Timed Bash",
                    json!({
                        "type": "object",
                        "properties": {
                            "command": { "type": "string" },
                            "timeout": { "type": "number" },
                            "sleep_ms": { "type": "number" }
                        }
                    }),
                ),
                ToolDefinition::function(
                    "SlowOther",
                    "Unbounded tool",
                    json!({ "type": "object", "properties": {} }),
                ),
            ]
        })
    }

    fn workspace(&self) -> Option<String> {
        None
    }

    fn selects_tools(&self) -> bool {
        false
    }

    fn open(
        &self,
        _session_id: &str,
        _excluded: Vec<String>,
        _brain: HandBrain,
    ) -> Result<Arc<dyn HandSession>, CodeModeHostError> {
        Ok(Arc::new(RemoteYieldSession {
            runtime: Arc::new(CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)))),
            tools: Arc::clone(&self.tools),
        }))
    }

    fn end_turn<'a>(
        &'a self,
        _session_id: &'a str,
        _turn_id: &'a str,
        _hook_event_name: &'a str,
    ) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }

    fn spawn(&self, task: HostFuture<'static, ()>) {
        nanocode_platform::spawn(task);
    }
}

struct InMemoryRemoteLink {
    executor: HandCore,
    connection: u64,
    from_hand: nanocode_sync::Slot<mpsc::UnboundedReceiver<String>>,
    blackhole: Arc<AtomicBool>,
    injected_pragma_seen: Arc<AtomicBool>,
    await_ms_seen: Arc<AtomicU64>,
    extend_yield_seen: Arc<AtomicBool>,
}

impl RemoteLink for InMemoryRemoteLink {
    fn send(
        &self,
        frames: Vec<RemoteFrame>,
        _delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        for frame in frames {
            if let RemoteFrame::Request {
                ref operation,
                extend_yield,
                ..
            } = frame
            {
                if extend_yield {
                    self.extend_yield_seen.store(true, Ordering::SeqCst);
                }
                match operation {
                    RemoteOperation::Execute { source, .. }
                        if source.starts_with("// @exec: {\"yield_time_ms\":10000}") =>
                    {
                        self.injected_pragma_seen.store(true, Ordering::SeqCst);
                    }
                    RemoteOperation::Wait { input, .. }
                        if input.contains("\"yield_time_ms\":10000") =>
                    {
                        self.injected_pragma_seen.store(true, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
            if !self.blackhole.load(Ordering::SeqCst) {
                self.executor.receive(self.connection, frame);
            }
        }
        Box::pin(async { Ok(()) })
    }

    fn receive(&self) -> HostFuture<'_, Result<Vec<RemoteFrame>, CodeModeHostError>> {
        Box::pin(async {
            let mut rx = self
                .from_hand
                .take()
                .ok_or_else(|| CodeModeHostError::new("remote receive already taken"))?;
            let next = rx.recv().await;
            let _ = self.from_hand.put(rx);
            let Some(text) = next else {
                return Err(CodeModeHostError::new("remote link closed"));
            };
            let frame: RemoteFrame = serde_json::from_str(&text)
                .map_err(|error| CodeModeHostError::new(error.to_string()))?;
            if let RemoteFrame::Update { ref update, .. } = frame
                && let Some(ms) = update.get("await_ms").and_then(Value::as_u64)
            {
                self.await_ms_seen.fetch_add(ms.max(1), Ordering::SeqCst);
            }
            Ok(vec![frame])
        })
    }

    fn close<'a>(&'a self, _reason: &'a str) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }
}

struct NullObserver;

impl CodeModeObserver for NullObserver {
    fn update(&mut self, _update: CodeModeUpdate<'_>) {}
}

fn spin_remote<T>(
    future: &mut (impl Future<Output = T> + Unpin),
    spawned: &mut Vec<nanocode_platform::HostFuture>,
    clock: &Clock,
    wait_for_start: Option<(&AtomicU64, u64)>,
    hold_after_finish: Option<(&AtomicU64, u64)>,
) -> Option<T> {
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..OBSERVER_SPINS_MAX {
        for _ in 0..8 {
            if let Poll::Ready(value) = std::pin::Pin::new(&mut *future).poll(&mut cx) {
                return Some(value);
            }
            spawned.extend(crate::host::spawned().into_iter().map(|(future, _)| future));
            spawned.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
        }
        let waiting_start =
            wait_for_start.is_some_and(|(counter, target)| counter.load(Ordering::SeqCst) < target);
        let finishing = hold_after_finish
            .is_some_and(|(counter, target)| counter.load(Ordering::SeqCst) >= target);
        if waiting_start || finishing || !clock.advance_to_next() {
            std::thread::yield_now();
        }
    }
    None
}

fn remote_default_yield(
    seed: u64,
    mutation: CellCallsMutation,
    clock: &Clock,
) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let bash_ms = 45_000 + (seed % 5) * 1_000;
    let long_bash_ms = 180_000 + (seed % 3) * 1_000;
    let started = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicU64::new(0));
    let tools = Arc::new(TimedBashToolset {
        sleep_ms: bash_ms,
        started: Arc::clone(&started),
        finished: Arc::clone(&finished),
    });
    let host = Arc::new(RemoteYieldHandHost {
        tools: Arc::clone(&tools),
    });
    let (executor, hand_driver) = HandCore::new(
        host,
        ExecutorOptions::default(),
        HandActivity::new(Vec::new()),
    );
    let (to_client, from_hand) = mpsc::unbounded_channel();
    let connection = executor.connect(to_client, 1_048_576);
    let connection_id = connection.id;
    let blackhole = Arc::new(AtomicBool::new(false));
    let injected_pragma_seen = Arc::new(AtomicBool::new(false));
    let await_ms_seen = Arc::new(AtomicU64::new(0));
    let extend_yield_seen = Arc::new(AtomicBool::new(false));
    let link = InMemoryRemoteLink {
        executor: executor.clone(),
        connection: connection_id,
        from_hand: nanocode_sync::Slot::new(Some(from_hand)),
        blackhole: Arc::clone(&blackhole),
        injected_pragma_seen: Arc::clone(&injected_pragma_seen),
        await_ms_seen: Arc::clone(&await_ms_seen),
        extend_yield_seen: Arc::clone(&extend_yield_seen),
    };
    let (client, client_driver) = RemoteClient::new(link, Some(Duration::from_secs(30)));
    let mut spawned: Vec<nanocode_platform::HostFuture> = vec![
        hand_driver,
        Box::pin(async move {
            let _ = client_driver.await;
        }),
    ];
    let remote_host = client.into_host(Vec::new());
    let session = format!("remote-yield-{seed}");
    let _keep_connection = connection;

    let run_result = (|| -> Result<(), String> {
        let exec1 = {
            let mut obs = NullObserver;
            let code = format!(
                "const r = await tools.Bash({{ command: 'pytest', sleep_ms: {bash_ms} }}); text(r);"
            );
            let ctx = cell_context(&session, "call-fg-default");
            let mut f = remote_host.execute_with_updates(&code, ctx.as_context(), &mut obs);
            spin_remote(
                &mut f,
                &mut spawned,
                clock,
                Some((&started, 1)),
                Some((&finished, 1)),
            )
            .ok_or_else(|| "fg default Bash did not settle".to_owned())?
            .map_err(|e| format!("fg default Bash failed: {e}"))?
        };
        if exec1.cell.as_ref().is_some_and(|c| c.running) || !exec1.success {
            return Err(format!(
                "fg default Bash yielded prematurely or failed: success={} cell={:?} output={:?}",
                exec1.success, exec1.cell, exec1.output
            ));
        }
        if injected_pragma_seen.load(Ordering::SeqCst) {
            return Err("RemoteClient injected yield_time_ms:10000 on default Execute".to_owned());
        }
        if !extend_yield_seen.load(Ordering::SeqCst) || await_ms_seen.load(Ordering::SeqCst) == 0 {
            return Err("Remote hand did not send await_ms yield extension".to_owned());
        }

        let exec2 = {
            let mut obs = NullObserver;
            let code = format!(
                "const r = await tools.Bash({{ command: 'cargo test', timeout: 240000.0, sleep_ms: {long_bash_ms} }}); text(r);"
            );
            let ctx = cell_context(&session, "call-fg-float");
            let mut f = remote_host.execute_with_updates(&code, ctx.as_context(), &mut obs);
            spin_remote(
                &mut f,
                &mut spawned,
                clock,
                Some((&started, 2)),
                Some((&finished, 2)),
            )
            .ok_or_else(|| "fg float-timeout Bash did not settle".to_owned())?
            .map_err(|e| format!("fg float-timeout Bash failed: {e}"))?
        };
        if exec2.cell.as_ref().is_some_and(|c| c.running) || !exec2.success {
            return Err(format!(
                "fg float-timeout Bash yielded prematurely or failed: success={} cell={:?}",
                exec2.success, exec2.cell
            ));
        }

        let exec3 = {
            let mut obs = NullObserver;
            let code = format!(
                "// @exec: {{\"yield_time_ms\": 5000}}\nconst r = await tools.Bash({{ command: 'slow', sleep_ms: {bash_ms} }}); text(r);"
            );
            let ctx = cell_context(&session, "call-explicit-5s");
            let mut f = remote_host.execute_with_updates(&code, ctx.as_context(), &mut obs);
            spin_remote(&mut f, &mut spawned, clock, Some((&started, 3)), None)
                .ok_or_else(|| "explicit 5s yield did not settle".to_owned())?
                .map_err(|e| format!("explicit 5s yield failed: {e}"))?
        };
        if !exec3.cell.as_ref().is_some_and(|c| c.running) {
            return Err(format!(
                "explicit 5s pragma did not yield: {:?}",
                exec3.cell
            ));
        }
        let exec3_text = format!("{:?}", exec3.output);
        let cell_id = exec3_text
            .split("cell ID ")
            .nth(1)
            .and_then(|rest| rest.split(|ch: char| !ch.is_ascii_alphanumeric()).next())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| format!("explicit 5s yield missing cell ID in {:?}", exec3.output))?
            .to_owned();

        let wait_input = json!({ "cell_id": cell_id }).to_string();
        let waited = {
            let mut obs = NullObserver;
            let ctx = cell_context(&session, "call-wait-default");
            let mut f = remote_host.wait_with_updates(&wait_input, ctx.as_context(), &mut obs);
            spin_remote(&mut f, &mut spawned, clock, None, Some((&finished, 3)))
                .ok_or_else(|| "default wait did not settle".to_owned())?
                .map_err(|e| format!("default wait failed: {e}"))?
        };
        if waited.cell.as_ref().is_some_and(|c| c.running) || !waited.success {
            return Err(format!(
                "default wait yielded prematurely instead of awaiting foreground Bash: {:?}",
                waited.cell
            ));
        }
        if injected_pragma_seen.load(Ordering::SeqCst) {
            return Err("RemoteClient injected yield_time_ms:10000 on default Wait".to_owned());
        }

        let exec4 = {
            let mut obs = NullObserver;
            let ctx = cell_context(&session, "call-unbounded");
            let mut f = remote_host.execute_with_updates(
                "await tools.SlowOther({}); text('late');",
                ctx.as_context(),
                &mut obs,
            );
            spin_remote(&mut f, &mut spawned, clock, Some((&started, 4)), None)
                .ok_or_else(|| "unbounded SlowOther did not settle".to_owned())?
                .map_err(|e| format!("unbounded SlowOther failed: {e}"))?
        };
        if !exec4.cell.as_ref().is_some_and(|c| c.running) {
            return Err("unbounded SlowOther script did not yield at default 10s".to_owned());
        }

        blackhole.store(true, Ordering::SeqCst);
        let stalled = {
            let mut obs = NullObserver;
            let ctx = cell_context(&session, "call-stalled");
            let mut f =
                remote_host.execute_with_updates("text('stalled');", ctx.as_context(), &mut obs);
            spin_remote(&mut f, &mut spawned, clock, None, None)
                .ok_or_else(|| "stalled hand did not time out".to_owned())?
        };
        match stalled {
            Err(err)
                if err
                    .to_string()
                    .contains("remote operation deadline elapsed") =>
            {
                Ok(())
            }
            other => Err(format!(
                "stalled hand should fail with remote operation deadline elapsed, got {other:?}"
            )),
        }
    })();
    mutate_code_mode(CodeModeMutation::None);
    run_result
}

fn idle_registry(seed: u64, mutation: CellCallsMutation, clock: &Clock) -> Result<(), String> {
    nanocode_tool_runtime::sim::mutate(if mutation == CellCallsMutation::TurnKeepsMetadata {
        nanocode_tool_runtime::sim::Mutation::TurnKeepsMetadata
    } else {
        nanocode_tool_runtime::sim::Mutation::None
    });
    let mut rng = Rng::derive(seed, "cell_calls_idle_registry");
    let session = format!("cell-idle-registry-{seed}");
    let mut builder = Tools::builder().without_defaults();
    for tool in 0..rng.range(CATALOG_TOOLS.start, CATALOG_TOOLS.end) {
        let fields = rng.range(CATALOG_FIELDS.start, CATALOG_FIELDS.end);
        builder = builder.tool(registry_tool(
            &format!("seed{seed}_registry_t{tool}"),
            fields,
        ));
    }
    let tools = builder.build().map_err(|error| format!("tools: {error}"))?;
    let runtime = ToolRuntime::new_with_tools(std::env::temp_dir(), Vec::new(), &tools);
    let mut spawned = Vec::new();
    let exec = runtime.execute_code_owned(
        "text('idle')",
        cell_context(&session, &format!("{session}-exec")),
    );
    let mut exec = std::pin::pin!(exec);
    let execution = spin(&mut exec, &mut spawned, clock)
        .ok_or_else(|| "idle_registry: the exec never finished".to_owned())?
        .map_err(|error| format!("idle_registry: the exec failed: {error}"))?;
    if !execution.success {
        return Err("idle_registry: the exec did not succeed".to_owned());
    }
    if !runtime.holds_nested_metadata() {
        return Err("idle_registry: the turn's registry built no nested tool metadata".to_owned());
    }
    runtime.control().begin_turn();
    if runtime.holds_nested_metadata() {
        return Err(
            "registry_metadata: an idle session's registry keeps its nested tool metadata after the next turn began"
                .to_owned(),
        );
    }
    Ok(())
}

fn nested_call(start: u64, ticks: u64) -> NestedToolCall {
    NestedToolCall {
        call_id: String::new(),
        name: "t".to_owned(),
        input: Value::Null,
        output: ToolOutputBody::Text(String::new()),
        structured_result: Value::Null,
        success: true,
        started_after_ns: start * OVERLAP_TICK_NS,
        duration_ns: ticks * OVERLAP_TICK_NS,
        metadata: None,
        settled_after_script: false,
    }
}

fn nested_concurrency(seed: u64, mutation: CellCallsMutation) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let mut rng = Rng::derive(seed, "cell_calls nested overlap");
    let count = rng.range(1, OVERLAP_CALLS_MAX);
    let spans: Vec<(u64, u64)> = (0..count)
        .map(|_| (rng.below(OVERLAP_TICKS), rng.below(OVERLAP_TICKS / 2)))
        .collect();
    let calls: Vec<NestedToolCall> = spans
        .iter()
        .map(|&(start, ticks)| nested_call(start, ticks))
        .collect();
    let running_at = |tick: u64| {
        spans
            .iter()
            .filter(|&&(start, ticks)| start <= tick && tick < start + ticks.max(1))
            .count()
    };
    let max_concurrent = spans
        .iter()
        .map(|&(start, _)| running_at(start))
        .max()
        .expect("a nested overlap check has at least one call");
    let busy_ticks = (0..OVERLAP_TICKS * 2)
        .filter(|&tick| {
            spans
                .iter()
                .any(|&(start, ticks)| start <= tick && tick < start + ticks)
        })
        .count();
    let expected = (
        u64::try_from(busy_ticks).expect("a tick count fits in u64") * OVERLAP_TICK_NS,
        u64::try_from(max_concurrent).expect("a call count fits in u64"),
    );
    let measured = nested_overlap(&calls);
    if measured != expected {
        return Err(format!(
            "nested_overlap: calls (start, ticks) {spans:?} measured (busy_ns, max_concurrent) {measured:?}, expected {expected:?}"
        ));
    }
    Ok(())
}

fn admission(seed: u64, mutation: CellCallsMutation) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let session = format!("cell-admission-{seed}");
    let gate = watch::channel(false).0;
    let saves = Arc::new(AtomicU64::new(0));
    let mut runtime = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
    runtime.set_journals(CellJournals::with_sink(Arc::new(StalledJournals {
        gate: gate.clone(),
        saves: Arc::clone(&saves),
    })));
    let control = runtime.control();
    let context = OwnedToolContext {
        instruction_revision: None,
        model: String::new(),
        session_id: session.clone(),
        root_session_id: None,
        call_id: format!("{session}-exec"),
        turn_id: None,
        history: Arc::default(),
        output_token_budget: nanocode_code_mode::contract::DEFAULT_TOOL_OUTPUT_TOKENS,
        host_context: None,
        tool_settings: Default::default(),
        cell_gate: None,
        deferred_output: false,
    };
    let mut cx = Context::from_waker(Waker::noop());
    let mut exec = std::pin::pin!(runtime.execute("store('x', 1)", Arc::new(NoTools), context));
    if exec.as_mut().poll(&mut cx).is_ready() {
        return Err("admission: the exec finished while its journal load was stalled".to_owned());
    }
    let mut terminate = std::pin::pin!(control.terminate_turn(1, None));
    if terminate.as_mut().poll(&mut cx).is_pending() {
        return Err(
            "admission_unblocked: a terminate waited on another exec's stalled journal load"
                .to_owned(),
        );
    }
    gate.send_replace(true);
    let mut spawned = Vec::new();
    let execution = loop {
        if let Poll::Ready(execution) = exec.as_mut().poll(&mut cx) {
            break execution;
        }
        spawned.extend(crate::host::spawned().into_iter().map(|(future, _)| future));
        spawned.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
        if saves.load(Ordering::SeqCst) != 0 || !control.quiet() {
            return Err(
                "admission_fenced: an exec admitted before a terminate moved the epoch started a cell"
                    .to_owned(),
            );
        }
        std::thread::yield_now();
    };
    let saved = saves.load(Ordering::SeqCst);
    if execution.cell.is_some() || saved != 0 || !control.quiet() {
        return Err(format!(
            "admission_fenced: an exec admitted before a terminate moved the epoch left a cell (cell {:?}, {saved} journal saves, quiet {})",
            execution.cell.map(|cell| cell.running),
            control.quiet()
        ));
    }
    Ok(())
}

const SEVERED_CALLS_MAX: u64 = 4;
const SEVERED_ERRORS: [&str; 2] = [
    "runner disconnected; the dispatched operation has an unknown outcome and was not retried",
    "remote operation deadline elapsed; outcome unknown; cancellation requested; no retry",
];

struct Severed {
    returned: Vec<NestedToolCall>,
    running: Vec<String>,
    printed: Option<String>,
    error: &'static str,
}

impl CodeModeHost for Severed {
    fn tool_definitions(
        &self,
        _session_id: &str,
    ) -> Result<Vec<nanocode_code_mode::ToolDefinition>, CodeModeHostError> {
        Ok(Vec::new())
    }

    fn execute<'a>(
        &'a self,
        _source: &'a str,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async { Err(CodeModeHostError::new(self.error)) })
    }

    fn execute_with_local_tools<'a>(
        &'a self,
        _source: &'a str,
        context: ToolContext<'a>,
        _tools: Vec<Arc<dyn nanocode_code_mode::Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            if let Some(observer) = observer {
                if let Some(printed) = &self.printed {
                    observer.update(CodeModeUpdate::Notification(&CodeModeNotification::new(
                        context.call_id(),
                        printed.clone(),
                    )));
                }
                for call in &self.returned {
                    observer.update(CodeModeUpdate::NestedCallStarted {
                        call_id: &call.call_id,
                        name: &call.name,
                        input: &call.input,
                    });
                    observer.update(CodeModeUpdate::NestedCallCompleted(call));
                }
                for (index, name) in self.running.iter().enumerate() {
                    observer.update(CodeModeUpdate::NestedCallStarted {
                        call_id: &format!("running-{index}"),
                        name,
                        input: &Value::Null,
                    });
                }
            }
            Err(CodeModeHostError::new(self.error))
        })
    }
}

struct Counted(u64);

impl CodeModeObserver for Counted {
    fn update(&mut self, _update: CodeModeUpdate<'_>) {
        self.0 += 1;
    }
}

fn severed_cell(seed: u64, mutation: CellCallsMutation) -> Result<(), String> {
    mutate_code_mode(code_mode_mutation(mutation));
    let mut rng = Rng::derive(seed, "cell_calls severed");
    let returned = (0..rng.below(SEVERED_CALLS_MAX))
        .map(|index| NestedToolCall {
            call_id: format!("returned-{index}"),
            name: format!("tool_{index}"),
            input: Value::Null,
            output: ToolOutputBody::Text(format!("DELIVERED-{seed}-{index}")),
            structured_result: Value::Null,
            success: rng.below(2) == 0,
            started_after_ns: 0,
            duration_ns: rng.below(OVERLAP_TICK_NS),
            metadata: None,
            settled_after_script: false,
        })
        .collect::<Vec<_>>();
    let running = (0..rng.below(SEVERED_CALLS_MAX))
        .map(|index| format!("pending_{index}"))
        .collect::<Vec<_>>();
    let printed = (rng.below(2) == 0).then(|| format!("PRINTED-{seed}"));
    let error = SEVERED_ERRORS[usize::try_from(rng.below(2)).expect("an index fits in usize")];
    let updates =
        u64::try_from(returned.len() * 2 + running.len() + usize::from(printed.is_some()))
            .expect("an update count fits in u64");
    let expected = returned
        .iter()
        .map(|call| match &call.output {
            ToolOutputBody::Text(text) => text.clone(),
            ToolOutputBody::Content(_) => String::new(),
        })
        .chain(running.iter().cloned())
        .chain(printed.iter().cloned())
        .collect::<Vec<_>>();
    let host: Arc<dyn CodeModeHost> = Arc::new(Severed {
        returned,
        running,
        printed,
        error,
    });
    let context = cell_context(&format!("cell-severed-{seed}"), "severed-exec");
    let mut counted = Counted(0);
    let execution = block(CodeModeExecutors::new().execute_on(
        HandRoute {
            name: Arc::from("severed"),
            host: Some(host),
        },
        Vec::new(),
        "text(1)",
        context.as_context(),
        Some(&mut counted),
    ));
    let ToolOutputBody::Text(text) = &execution.output else {
        return Err("severed_cell: a failed cell answered content instead of text".to_owned());
    };
    if execution.success || !text.contains(error) {
        return Err(format!(
            "severed_cell: the cell lost to {error:?} answered success={} {text:?}",
            execution.success
        ));
    }
    if counted.0 != updates {
        return Err(format!(
            "severed_cell: the observer saw {} of {updates} updates",
            counted.0
        ));
    }
    if let Some(missing) = expected.iter().find(|mark| !text.contains(mark.as_str())) {
        return Err(format!(
            "failed_cell_keeps_delivered: the cell lost to {error:?} dropped {missing:?}, which reached the brain before it: {text:?}"
        ));
    }
    Ok(())
}

fn simulate(seed: u64, mutation: CellCallsMutation) -> CellCallsOutcome {
    let mut rng = Rng::derive(seed, "cell_calls");
    let calls = rng.range(CALLS_MIN, CALLS_MAX);
    let batch = rng.range(1, BATCH_MAX);
    let pad = "x".repeat(usize::try_from(rng.below(PAD_MAX)).expect("a pad fits in usize"));
    let shape = format!("calls={calls} batch={batch} pad={}", pad.len());

    let code = format!(
        "const n = {calls}, b = {batch}; let c = 0, s = 0; for (let i = 0; i < n; i += b) {{ const r = await Promise.all(Array.from({{ length: Math.min(b, n - i) }}, (_, j) => tools.t({{ i: i + j }}))); for (const v of r) {{ const o = typeof v === 'string' ? JSON.parse(v) : v; c += 1; s += o.i; }} }} store('done', [c, s]);"
    );
    let tools = CellTools::encode(&[json!({ "kind": "function", "name": "t", "tool_name": "t" })])
        .expect("the cell tool encodes");
    mutate_engine(if mutation == CellCallsMutation::ImageNotInflated {
        EngineMutation::ImageNotInflated
    } else {
        EngineMutation::None
    });
    let embedded = embedded_snapshot_loads()
        .map_err(|error| format!("the embedded Code Mode image does not load: {error}"));
    let admitted = crate::host::entered(seed, &Clock::new(), || admission(seed, mutation));
    let observed = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || observer_save(seed, mutation, &clock))
    };
    let overlapped = nested_concurrency(seed, mutation);
    let idle = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || idle_catalog(seed, mutation, &clock))
    };
    let reopened = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || finished_reopen(seed, mutation, &clock))
    };
    let registry = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || idle_registry(seed, mutation, &clock))
    };
    let shared = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || shared_registry(seed, mutation, &clock))
    };
    let lazy = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || {
            lazy::lazy_gate(seed, &clock, mutation == CellCallsMutation::CellsUngated)
        })
    };
    let remote_yield = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || {
            remote_default_yield(seed, mutation, &clock)
        })
    };
    crate::host::enter(seed, &Clock::new());
    let mut host = EmbeddedHost::spawn().expect("the embedded host starts");
    let mut digest = fnv(FNV_OFFSET, shape.as_bytes());

    let wrong = embedded
        .and_then(|()| admitted)
        .and_then(|()| observed)
        .and_then(|()| overlapped)
        .and_then(|()| idle)
        .and_then(|()| reopened)
        .and_then(|()| registry)
        .and_then(|()| shared)
        .and_then(|()| remote_yield)
        .and_then(|()| lazy)
        .and_then(|()| root_recovery(seed, mutation))
        .and_then(|()| held_journals(seed, mutation))
        .and_then(|()| severed_cell(seed, mutation))
        .and_then(|()| {
            host.start_cell(
                1,
                &code,
                HashMap::new(),
                Arc::new(tools),
                None,
                None,
                Interrupt::new(),
            )
            .map_err(|error| format!("start_cell: {error}"))
        })
        .and_then(|()| drive(&mut host, calls, &pad, mutation, &mut digest))
        .err();

    CellCallsOutcome {
        digest,
        shape,
        stats: CellCallsStats {
            seeds: 1,
            calls,
            batches: calls.div_ceil(batch),
        },
        wrong,
    }
}

pub fn judge(
    seed: u64,
    mutation: CellCallsMutation,
    twice: bool,
    verbose: bool,
    totals: &mut CellCallsStats,
) -> Option<String> {
    let first = simulate(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!("seed {seed} digest {:016x} {}", first.digest, first.shape);
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = simulate(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: trace digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: CellCallsMutation) -> String {
    let mut command = format!("nanocode-sim --scenario cell_calls --seed {seed}");
    if mutation != CellCallsMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: CellCallsMutation,
    totals: &CellCallsStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=cell_calls mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        CellCallsMutation::None if failed == 0 => ExitCode::SUCCESS,
        CellCallsMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
