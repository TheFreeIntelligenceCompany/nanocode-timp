use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nanocode_code_mode::{
    CodeModeToolset, ToolContext, ToolOutput,
    code_mode::{CellJournal, CellJournalSink, CellJournalUpdate, CellJournals, CodeModeRuntime},
    contract::{CellGate, ToolCallFuture},
    embedded::{CodeModeExecution, HostFuture},
};
use nanocode_gates::cells::GateCells;
use serde_json::{Value, json};

use super::{Clock, cell_context, gate_journals, spin, stored_cells};

const READ: &str = "r";
const EXTERNAL: &str = "x";
const DOWN: &str = "the gate store is down";

#[derive(Default)]
struct Gate {
    fails: bool,
    passed: AtomicBool,
    gates: AtomicU64,
}

impl CellGate for Gate {
    fn needs_row(&self, tool: &str) -> bool {
        tool == EXTERNAL
    }

    fn gated(&self) -> bool {
        self.passed.load(Ordering::SeqCst)
    }

    fn gate(&self) -> ToolCallFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.gates.fetch_add(1, Ordering::SeqCst);
            if self.fails {
                return Err(DOWN.to_owned());
            }
            self.passed.store(true, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[derive(Default)]
struct Calls {
    reads: AtomicU64,
    externals: AtomicU64,
    ungated: AtomicU64,
    hang_first_read: bool,
    gate: Option<Arc<Gate>>,
}

struct Pair(Arc<Calls>);

impl CodeModeToolset for Pair {
    fn nested_tool_metadata(&self) -> Vec<Value> {
        [READ, EXTERNAL]
            .map(|name| json!({ "kind": "function", "name": name, "tool_name": name }))
            .to_vec()
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let calls = &self.0;
        if name == EXTERNAL {
            calls.externals.fetch_add(1, Ordering::SeqCst);
            if !calls.gate.as_ref().is_some_and(|gate| gate.gated()) {
                calls.ungated.fetch_add(1, Ordering::SeqCst);
            }
            return Box::pin(async { ToolOutput::text("external ran") });
        }
        let first = calls.reads.fetch_add(1, Ordering::SeqCst) == 0;
        if first && calls.hang_first_read {
            return Box::pin(std::future::pending());
        }
        Box::pin(async { ToolOutput::text("read result") })
    }
}

struct Counted {
    inner: Arc<GateCells>,
    saves: Arc<AtomicU64>,
    fails: bool,
}

impl CellJournalSink for Counted {
    fn save(&self, update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        if self.fails {
            return Box::pin(async { Err(DOWN.to_owned()) });
        }
        self.saves.fetch_add(1, Ordering::SeqCst);
        self.inner.save(update)
    }

    fn forget(&self, session_id: &str, cell_id: u64) -> HostFuture<'static, ()> {
        self.inner.forget(session_id, cell_id)
    }

    fn load(&self, session_id: &str) -> HostFuture<'static, Result<Vec<CellJournal>, String>> {
        self.inner.load(session_id)
    }
}

struct Opened {
    store: Arc<nanocode_gatelog::MemoryGates>,
    saves: Arc<AtomicU64>,
    runtime: CodeModeRuntime,
}

fn opened(store: &Arc<nanocode_gatelog::MemoryGates>, fails: bool) -> Opened {
    let saves = Arc::new(AtomicU64::new(0));
    let mut runtime = CodeModeRuntime::new_with_turn(Arc::new(AtomicU64::new(1)));
    runtime.set_journals(CellJournals::with_sink(Arc::new(Counted {
        inner: gate_journals(store),
        saves: Arc::clone(&saves),
        fails,
    })));
    Opened {
        store: Arc::clone(store),
        saves,
        runtime,
    }
}

fn run(
    opened: &Opened,
    source: &str,
    calls: &Arc<Calls>,
    (session, call): (&str, &str),
    clock: &Clock,
) -> Result<(CodeModeExecution, u64), String> {
    let mut spawned = Vec::new();
    let context = cell_context(session, call).with_cell_gate(
        calls
            .gate
            .as_ref()
            .map(|gate| Arc::clone(gate) as Arc<dyn CellGate>),
    );
    let exec = opened
        .runtime
        .execute(source, Arc::new(Pair(Arc::clone(calls))), context);
    let mut exec = std::pin::pin!(exec);
    let execution = spin(&mut exec, &mut spawned, clock)
        .ok_or_else(|| format!("lazy_gate: the cell {call} never finished"))?;
    let mut settled = std::pin::pin!(nanocode_platform::sleep(std::time::Duration::from_millis(5)));
    spin(&mut settled, &mut spawned, clock)
        .ok_or_else(|| "lazy_gate: the saves never settled".to_owned())?;
    Ok((execution, opened.saves.load(Ordering::SeqCst)))
}

fn crashed_read(seed: u64, clock: &Clock) -> Result<(), String> {
    let session = format!("lazy-read-{seed}");
    let store = Arc::new(nanocode_gatelog::MemoryGates::new());
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(Calls {
        hang_first_read: true,
        gate: Some(Arc::clone(&gate)),
        ..Calls::default()
    });
    let source = "const a = await tools.r({}); text('got ' + a)";
    let exec_id = format!("{session}-exec");
    let first = opened(&store, false);
    let mut spawned = Vec::new();
    {
        let context = cell_context(&session, &exec_id)
            .with_cell_gate(Some(Arc::clone(&gate) as Arc<dyn CellGate>));
        let exec = first
            .runtime
            .execute(source, Arc::new(Pair(Arc::clone(&calls))), context);
        let mut exec = std::pin::pin!(exec);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..super::OBSERVER_SPINS_MAX {
            if calls.reads.load(Ordering::SeqCst) > 0 {
                break;
            }
            if exec.as_mut().poll(&mut cx).is_ready() {
                return Err("lazy_gate: the crashed read cell finished before its read".to_owned());
            }
            spawned.extend(crate::host::spawned().into_iter().map(|(future, _)| future));
            spawned.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
            clock.advance_to_next();
        }
        if calls.reads.load(Ordering::SeqCst) != 1 {
            return Err("lazy_gate: the read cell never reached its read".to_owned());
        }
    }
    spawned.clear();
    let (gates, saves) = (gate.gates.load(Ordering::SeqCst), first.saves.load(Ordering::SeqCst));
    drop(first);
    if gates != 0 || saves != 0 {
        return Err(format!(
            "lazy_gate: a read-only cell gated {gates} times and saved {saves} journal rows before its crash"
        ));
    }
    let kept = stored_cells(&store, &session, &mut spawned, clock)?;
    if !kept.is_empty() {
        return Err(format!("lazy_gate: a crashed read-only cell left {kept:?} to replay"));
    }
    let second = opened(&store, false);
    let mut observer = super::NullObserver;
    let mut recover = std::pin::pin!(second.runtime.recover_with_updates(
        Arc::new(Pair(Arc::clone(&calls))),
        cell_context(&session, &exec_id),
        &mut observer,
    ));
    let recovered = spin(&mut recover, &mut spawned, clock)
        .ok_or_else(|| "lazy_gate: recovering the crashed read cell never finished".to_owned())?;
    if recovered.is_some() {
        return Err(
            "lazy_gate: a crashed read-only cell recovered an outcome instead of a fresh model call"
                .to_owned(),
        );
    }
    let (rerun, _) = run(&second, source, &calls, (&session, &format!("{exec_id}-again")), clock)?;
    let output = format!("{:?}", rerun.output);
    if !rerun.success || output.matches("read result").count() != 1 {
        return Err(format!(
            "lazy_gate: the rerun read cell answered {output} (success {})",
            rerun.success
        ));
    }
    if gate.gates.load(Ordering::SeqCst) != 0 || second.saves.load(Ordering::SeqCst) != 0 {
        return Err("lazy_gate: the rerun read-only cell wrote a row".to_owned());
    }
    let _ = &second.store;
    Ok(())
}

fn rows(seed: u64, clock: &Clock, source: &str, (rows_today, reads_first): (u64, u64)) -> Result<(), String> {
    let session = format!("lazy-rows-{seed}-{reads_first}");
    let today = Arc::new(Calls::default());
    let before = opened(&Arc::new(nanocode_gatelog::MemoryGates::new()), false);
    let (old, eager) = run(&before, source, &today, (&session, "exec-eager"), clock)?;
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(Calls {
        gate: Some(Arc::clone(&gate)),
        ..Calls::default()
    });
    let after = opened(&Arc::new(nanocode_gatelog::MemoryGates::new()), false);
    let (new, lazy) = run(&after, source, &calls, (&session, "exec-lazy"), clock)?;
    if !old.success || !new.success {
        return Err(format!(
            "lazy_gate: the external cell failed (eager {}, lazy {})",
            old.success, new.success
        ));
    }
    let gates = gate.gates.load(Ordering::SeqCst);
    let ungated = calls.ungated.load(Ordering::SeqCst);
    if gates != 1 || ungated != 0 {
        return Err(format!(
            "lazy_gate: an external cell gated {gates} times and ran {ungated} external calls before its gate"
        ));
    }
    if eager != rows_today || lazy + reads_first != rows_today {
        return Err(format!(
            "lazy_gate: an external cell after {reads_first} reads saved {lazy} journal rows and the eager gate {eager}, not {rows_today} - {reads_first} and {rows_today}"
        ));
    }
    Ok(())
}

fn refused(seed: u64, clock: &Clock, gate_fails: bool) -> Result<(), String> {
    let session = format!("lazy-refused-{seed}-{gate_fails}");
    let store = Arc::new(nanocode_gatelog::MemoryGates::new());
    let gate = Arc::new(Gate {
        fails: gate_fails,
        ..Gate::default()
    });
    let calls = Arc::new(Calls {
        gate: Some(Arc::clone(&gate)),
        ..Calls::default()
    });
    let source = "let r; try { r = await tools.x({}); } catch (error) { r = 'threw ' + error; } text('x: ' + JSON.stringify(r))";
    let first = opened(&store, !gate_fails);
    let (execution, _) = run(&first, source, &calls, (&session, "exec-refused"), clock)?;
    let output = format!("{:?}", execution.output);
    if calls.externals.load(Ordering::SeqCst) != 0 || !output.contains("recorded durably") {
        return Err(format!(
            "lazy_gate: a cell whose {} failed ran its external call {} times and answered {output}",
            if gate_fails { "gate" } else { "journal write" },
            calls.externals.load(Ordering::SeqCst)
        ));
    }
    drop(first);
    let mut spawned = Vec::new();
    let kept = stored_cells(&store, &session, &mut spawned, clock)?;
    if !kept.is_empty() {
        return Err(format!("lazy_gate: a refused cell left {kept:?} in the store"));
    }
    let healthy = Arc::new(Gate::default());
    let again = Arc::new(Calls {
        gate: Some(Arc::clone(&healthy)),
        ..Calls::default()
    });
    let reopened = opened(&store, false);
    let (next, _) = run(&reopened, "await tools.x({}); text('next')", &again, (&session, "exec-next"), clock)?;
    if !next.success || again.externals.load(Ordering::SeqCst) != 1 || healthy.gates.load(Ordering::SeqCst) != 1 {
        return Err(format!(
            "lazy_gate: the reopened session's next external cell answered {:?} (success {})",
            next.output, next.success
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Effects {
    passed: AtomicBool,
    execs: AtomicU64,
    ended: AtomicU64,
    externals: AtomicU64,
    ungated: AtomicU64,
}

impl nanocode_tool_runtime::effects::EffectGate for Effects {
    fn effect(&self, tool: &str) -> nanocode_tool_runtime::effects::EffectClass {
        if tool == READ {
            nanocode_tool_runtime::effects::EffectClass::None
        } else {
            nanocode_tool_runtime::effects::EffectClass::External
        }
    }

    fn before<'a>(
        &'a self,
        call: nanocode_tool_runtime::effects::EffectCall<'a>,
    ) -> HostFuture<'a, Result<(), String>> {
        if call.tool == "exec" {
            self.execs.fetch_add(1, Ordering::SeqCst);
            self.passed.store(true, Ordering::SeqCst);
        }
        Box::pin(async { Ok(()) })
    }

    fn after<'a>(&'a self, _call_id: &'a str, _output: &'a ToolOutput) -> HostFuture<'a, ()> {
        self.ended.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

struct Hosted(Arc<Effects>);

impl nanocode_tool_runtime::FunctionHandler for Hosted {
    fn call<'a>(
        &'a self,
        name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> HostFuture<'a, Result<Value, String>> {
        if name == EXTERNAL {
            self.0.externals.fetch_add(1, Ordering::SeqCst);
            if !self.0.passed.load(Ordering::SeqCst) {
                self.0.ungated.fetch_add(1, Ordering::SeqCst);
            }
        }
        Box::pin(async { Ok(json!("ran")) })
    }
}

fn hosted(seed: u64, clock: &Clock, (wrapped, routed): (bool, bool)) -> Result<(), String> {
    let effects = Arc::new(Effects::default());
    let tools = nanocode_tool_runtime::Tools::builder()
        .build()
        .map_err(|error| format!("lazy_gate: tools: {error:?}"))?;
    let tools = if routed {
        let executors = nanocode_code_mode::remote::CodeModeExecutors::new();
        let local: Arc<str> = Arc::from("local");
        executors.insert(
            Arc::clone(&local),
            Arc::new(nanocode_code_mode::code_mode::LocalCells::new())
                as Arc<dyn nanocode_code_mode::embedded::CodeModeHost>,
        );
        executors.set_default(Some(local));
        tools.code_mode_host(executors)
    } else {
        tools.code_mode_host(nanocode_code_mode::code_mode::LocalCells::new())
    };
    let label = match (wrapped, routed) {
        (true, false) => "native",
        (false, false) => "embedded",
        (true, true) => "native routed",
        (false, true) => "embedded routed",
    };
    let tools = tools
        .with_default_effect_gate(Arc::clone(&effects) as Arc<dyn nanocode_tool_runtime::effects::EffectGate>);
    let builtin = [READ, EXTERNAL]
        .map(|name| {
            Arc::new(nanocode_tool_runtime::FunctionTool::new(
                name,
                name,
                json!({"type": "object", "properties": {}}),
                Arc::new(Hosted(Arc::clone(&effects))),
            )) as Arc<dyn nanocode_tool_runtime::Tool>
        })
        .to_vec();
    let session = format!("lazy-hosted-{seed}-{wrapped}-{routed}");
    let mut spawned = Vec::new();
    let mut cell = |source: &str, call: &str| -> Result<CodeModeExecution, String> {
        let context = cell_context(&session, call);
        let execution = if wrapped {
            let runtime = nanocode_tool_runtime::runtime::ToolRuntime::new_with_tools(
                std::env::temp_dir(),
                builtin.clone(),
                &tools,
            );
            let exec = runtime.execute_code_owned(source, context);
            let mut exec = std::pin::pin!(exec);
            spin(&mut exec, &mut spawned, clock)
        } else {
            let runtime = nanocode_tool_runtime::embedded::EmbeddedToolRuntime::new_with_tools(
                std::env::temp_dir(),
                builtin.clone(),
                &tools,
            );
            let exec = runtime.execute_code_owned(source, context);
            let mut exec = std::pin::pin!(exec);
            spin(&mut exec, &mut spawned, clock)
        };
        execution
            .ok_or_else(|| format!("lazy_gate: the hosted cell {call} never finished"))?
            .map_err(|error| format!("lazy_gate: the hosted cell {call} failed: {error:?}"))
    };
    let read = cell("await tools.r({}); text('read')", "exec-hosted-read")?;
    let (execs, ended) = (effects.execs.load(Ordering::SeqCst), effects.ended.load(Ordering::SeqCst));
    if !read.success || execs != 0 || ended != 0 {
        return Err(format!(
            "lazy_gate: a read-only cell on the {} runtime gated exec {execs} times and ended {ended} gates (success {})",
            label,
            read.success
        ));
    }
    let external = cell("await tools.r({}); await tools.x({}); text('external')", "exec-hosted-external")?;
    let (execs, ended) = (effects.execs.load(Ordering::SeqCst), effects.ended.load(Ordering::SeqCst));
    let (externals, ungated) = (
        effects.externals.load(Ordering::SeqCst),
        effects.ungated.load(Ordering::SeqCst),
    );
    if !external.success || execs != 1 || ended != 1 || externals != 1 || ungated != 0 {
        return Err(format!(
            "lazy_gate: an external cell on the {} runtime gated exec {execs} times, ended {ended} gates and ran {externals} external calls, {ungated} before its gate (success {})",
            label,
            external.success
        ));
    }
    Ok(())
}

pub(super) fn lazy_gate(seed: u64, clock: &Clock, ungated: bool) -> Result<(), String> {
    nanocode_tool_runtime::sim::mutate(if ungated {
        nanocode_tool_runtime::sim::Mutation::CellsUngated
    } else {
        nanocode_tool_runtime::sim::Mutation::None
    });
    let hosts = [(false, false), (true, false), (false, true), (true, true)]
        .into_iter()
        .try_for_each(|host| hosted(seed, clock, host));
    nanocode_tool_runtime::sim::mutate(nanocode_tool_runtime::sim::Mutation::None);
    hosts?;
    crashed_read(seed, clock)?;
    rows(seed, clock, "await tools.x({}); await tools.r({}); await tools.x({}); text('done')", (4, 0))?;
    rows(seed, clock, "await tools.r({}); await tools.r({}); await tools.x({}); text('done')", (4, 2))?;
    refused(seed, clock, true)?;
    refused(seed, clock, false)
}
