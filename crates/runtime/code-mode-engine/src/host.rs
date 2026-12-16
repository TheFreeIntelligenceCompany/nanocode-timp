use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use djs_embed::{CallId, Instance, Interrupt, Parked, Step, Value};
use nanocode_platform::Instant;
use serde_json::value::RawValue;

use crate::{
    cell::{
        BOOTSTRAP_MODULE, CellTools, ExecutionState, NEXT, Prepared, RUN_CELL, Replaying, Reply,
        RuntimeEvent, Unprepared, prepared,
    },
    CellJournaling, JournalEntry,
};

#[cfg(target_family = "wasm")]
pub const DEFAULT_INTERRUPT_CHECKS: u64 = 10_000;

const OUT_OF_MEMORY: &str = "Script stopped: the cell ran out of memory.";
const EXHAUSTED: &str = "Script stopped: one synchronous run exceeded this host's CPU budget for a cell. Split long loops with await (for example await new Promise((resolve) => setTimeout(resolve, 0))).";

#[cfg(target_family = "wasm")]
static INTERRUPT_CHECKS: AtomicU64 = AtomicU64::new(DEFAULT_INTERRUPT_CHECKS);

#[cfg(not(target_family = "wasm"))]
static INTERRUPT_CHECKS: AtomicU64 = AtomicU64::new(u64::MAX);

static TYPECHECK: AtomicBool = AtomicBool::new(false);

pub fn set_typecheck(enabled: bool) {
    TYPECHECK.store(enabled, Ordering::Relaxed);
}

pub fn typecheck_enabled() -> bool {
    TYPECHECK.load(Ordering::Relaxed)
}

pub fn set_interrupt_checks(checks: u64) {
    INTERRUPT_CHECKS.store(checks.max(1), Ordering::Relaxed);
}

fn random_seed() -> Result<u64, String> {
    static SEED_STATE: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
    let counter = if let Some(counter) = SEED_STATE.get() {
        counter
    } else {
        let mut seed = [0; size_of::<u64>()];
        nanocode_platform::fill_random(&mut seed)
            .map_err(|error| format!("embedded Code Mode has no randomness: {error}"))?;
        SEED_STATE.get_or_init(|| AtomicU64::new(u64::from_le_bytes(seed)))
    };
    let mut z = counter.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    Ok(z ^ (z >> 31))
}

#[cfg(not(target_family = "wasm"))]
fn cached_tz_offset_minutes() -> i32 {
    use std::sync::atomic::AtomicI64;
    static CACHED_MIN: AtomicI64 = AtomicI64::new(i64::MIN);
    static CACHED_OFFSET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    let now = nanocode_platform::system_time();
    let minute = now
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |d| (d.as_secs() / 60) as i64);
    if CACHED_MIN.load(Ordering::Relaxed) == minute {
        return CACHED_OFFSET.load(Ordering::Relaxed);
    }
    let offset = nanocode_platform::utc_offset_seconds(now) / SECONDS_PER_MINUTE;
    CACHED_OFFSET.store(offset, Ordering::Relaxed);
    CACHED_MIN.store(minute, Ordering::Relaxed);
    offset
}

#[cfg(not(target_family = "wasm"))]
const SECONDS_PER_MINUTE: i32 = 60;
const PARK_AFTER: Duration = Duration::from_millis(1);

#[derive(Clone, Copy)]
enum Phase {
    Running,
    Idle(Option<Instant>),
}

enum Body {
    Awake(Instance),
    Parked(Parked),
}

fn parked() -> String {
    "the embedded Code Mode cell is parked".to_owned()
}

#[derive(Clone, Copy)]
enum Settled {
    Checkpoint,
    Waiting,
}

enum Ran {
    Sliced,
    Idle,
    Finished,
    Interrupted,
}

enum ToolResultPayload {
    Json(String),
    Value(serde_json::Value),
}

fn write_value_to_builder(
    val: &serde_json::Value,
    b: &mut djs_embed::HeapBuilder<'_>,
) -> Result<(), djs_embed::HeapError> {
    match val {
        serde_json::Value::Null => {
            b.push_null();
            Ok(())
        }
        serde_json::Value::Bool(v) => {
            b.push_bool(*v);
            Ok(())
        }
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                b.push_i64(i);
            } else if let Some(u) = n.as_u64() {
                b.push_u64(u);
            } else {
                b.push_f64(n.as_f64().unwrap_or(0.0));
            }
            Ok(())
        }
        serde_json::Value::String(s) => b.push_str(s),
        serde_json::Value::Array(arr) => {
            b.start_array(arr.len());
            for item in arr {
                write_value_to_builder(item, b)?;
            }
            b.end_array()
        }
        serde_json::Value::Object(map) => {
            b.start_object(map.len());
            for (k, v) in map {
                b.key(k)?;
                write_value_to_builder(v, b)?;
            }
            b.end_object()
        }
    }
}

struct Machine {
    body: Body,
    prepared: Arc<Prepared>,
    interrupt: Interrupt,
    pump: Option<CallId>,
    phase: Phase,
    results: VecDeque<(u64, ToolResultPayload, bool)>,
    held: bool,
    blocked: Option<u64>,
    settled: Option<Settled>,
    slices: u64,
}

impl Machine {
    fn run(&mut self, state: &mut ExecutionState) -> Result<Ran, String> {
        let Body::Awake(instance) = &mut self.body else {
            return Err(parked());
        };
        let slice = instance.limits().slice;
        let started = instance.fuel_used();
        loop {
            let step = match instance.step() {
                Ok(step) => step,
                Err(djs_embed::Error::OutOfMemory) => {
                    let stored = state.take_written();
                    state.send(RuntimeEvent::Error {
                        cell_id: state.execution_id,
                        message: OUT_OF_MEMORY.to_owned(),
                        stored,
                    });
                    return Ok(Ran::Finished);
                }
                Err(djs_embed::Error::Interrupted) => return Ok(Ran::Interrupted),
                Err(error) => return Err(failure(error)),
            };
            match step {
                Step::Yield => return Ok(Ran::Sliced),
                Step::HostCall(id) => {
                    let mut call = instance.host_call(id).map_err(failure)?;
                    let reply = state.host_call(&call);
                    if let Ok(Reply::Block(tool)) = reply {
                        state.bind_tool(tool, call.id());
                        state.flush_text();
                        self.blocked = Some(tool);
                        self.phase = Phase::Idle(None);
                        return Ok(Ran::Idle);
                    }
                    if let Ok(Reply::Promise(tool)) = reply {
                        let promise = call.reply_promise().map_err(failure)?;
                        state.bind_tool(tool, promise);
                    } else {
                        if let Ok(Reply::Settle {
                            call: target,
                            fulfilled,
                            handled,
                        }) = reply
                        {
                            call.settle_with_arg(target, 1, fulfilled, handled)
                                .map_err(failure)?;
                        }
                        let reply = match &reply {
                            Ok(
                                Reply::Nothing
                                | Reply::Promise(_)
                                | Reply::Block(_)
                                | Reply::Settle { .. },
                            ) => Ok(Value::Undefined),
                            Ok(Reply::Number(number)) => Ok(Value::Number(*number)),
                            Ok(Reply::Text(text)) => Ok(Value::Str(text)),
                            Ok(Reply::Lossy(bytes)) => Ok(Value::Utf8(bytes)),
                            Ok(Reply::Bytes(bytes)) => Ok(Value::Bytes(bytes)),
                            Err(throw) => Err(throw.clone()),
                        };
                        call.reply(reply).map_err(failure)?;
                    }
                    if let Some(error) = state.exited() {
                        instance.abort();
                        return ended(state, error);
                    }
                    if instance.fuel_used().saturating_sub(started) >= slice {
                        return Ok(Ran::Sliced);
                    }
                }
                Step::Wait(started) => {
                    for id in started {
                        if instance.host_call(id).map_err(failure)?.fn_id() == NEXT {
                            self.pump = Some(id);
                        }
                    }
                    let pump = self.pump.ok_or_else(|| {
                        "the embedded Code Mode bootstrap is not waiting for input".to_owned()
                    })?;
                    if instance.resolve_unhandled(pump).map_err(failure)? > 0 {
                        self.pump = None;
                        continue;
                    }
                    if let Some(error) = state.settling() {
                        instance.abort();
                        return ended(state, error);
                    }
                    state.flush_text();
                    self.phase = Phase::Idle(None);
                    return Ok(Ran::Idle);
                }
                Step::Done => {
                    let result = instance.result().map_err(failure)?;
                    let mut error = if result.is_undefined() || result.is_null() {
                        None
                    } else {
                        Some(
                            result
                                .as_str()
                                .ok_or_else(|| {
                                    "embedded Code Mode returned a result that is not text"
                                        .to_owned()
                                })?
                                .into_owned(),
                        )
                    };
                    if error.is_none()
                        && let Some(unhandled) =
                            instance.take_unhandled_rejection().map_err(failure)?
                    {
                        error = Some(unhandled);
                    }
                    return ended(state, error);
                }
            }
        }
    }

    fn deliver(&mut self, value: Value<'_>, settled: Settled) -> Result<(), String> {
        let Body::Awake(instance) = &mut self.body else {
            return Err(parked());
        };
        let pump = self.pump.take().ok_or_else(|| {
            "the embedded Code Mode bootstrap is not waiting for input".to_owned()
        })?;
        instance.resolve(pump, Ok(value)).map_err(failure)?;
        self.phase = Phase::Running;
        self.settled = Some(settled);
        self.slices = 0;
        Ok(())
    }

    fn deliver_result(
        &mut self,
        state: &mut ExecutionState,
        id: u64,
        encoded: &str,
        success: bool,
    ) -> Result<Idle, String> {
        let tool = state.resolve_tool(id, encoded, success)?;
        let call = tool
            .call
            .ok_or_else(|| format!("embedded Code Mode has no promise for tool call {id}"))?;
        if self.blocked == Some(id) {
            let Body::Awake(instance) = &mut self.body else {
                return Err(parked());
            };
            instance
                .resolve(
                    call,
                    Ok(Value::Object(&[
                        ("ok", Value::Bool(success)),
                        ("value", Value::Str(encoded)),
                    ])),
                )
                .map_err(failure)?;
            self.blocked = None;
            self.phase = Phase::Running;
            self.settled = Some(Settled::Waiting);
            self.slices = 0;
            return Ok(Idle::Busy);
        }
        if success {
            let Body::Awake(instance) = &mut self.body else {
                return Err(parked());
            };
            match instance.resolve_json(call, encoded) {
                Ok(true) => {
                    self.phase = Phase::Running;
                    self.settled = Some(Settled::Waiting);
                    self.slices = 0;
                    return Ok(Idle::Busy);
                }
                Ok(false) => {}
                Err(djs_embed::Error::OutOfMemory) => {
                    let stored = state.take_written();
                    state.send(RuntimeEvent::Error {
                        cell_id: state.execution_id,
                        message: OUT_OF_MEMORY.to_owned(),
                        stored,
                    });
                    return Ok(Idle::Finished);
                }
                Err(error) => return Err(failure(error)),
            }
        }
        state.settle_later(id, call, tool.host);
        self.deliver(
            Value::Object(&[
                ("id", Value::Number(id as f64)),
                ("ok", Value::Bool(success)),
                ("value", Value::Str(encoded)),
                ("name", Value::Str(&tool.name)),
            ]),
            Settled::Waiting,
        )?;
        Ok(Idle::Busy)
    }

    fn deliver_batch(&mut self, state: &mut ExecutionState) -> Result<Idle, String> {
        let mut delivered = false;
        while let Some((id, payload, success)) = self.results.pop_front() {
            match payload {
                ToolResultPayload::Value(val) if success && !state.journaling() => {
                    let tool = state.resolve_tool(id, "", true)?;
                    let call = tool.call.ok_or_else(|| {
                        format!("embedded Code Mode has no promise for tool call {id}")
                    })?;
                    let Body::Awake(instance) = &mut self.body else {
                        return Err(parked());
                    };
                    match instance.resolve_with_builder(call, |b| write_value_to_builder(&val, b)) {
                        Ok(()) => {
                            delivered = true;
                            continue;
                        }
                        Err(djs_embed::Error::OutOfMemory) => {
                            let stored = state.take_written();
                            state.send(RuntimeEvent::Error {
                                cell_id: state.execution_id,
                                message: OUT_OF_MEMORY.to_owned(),
                                stored,
                            });
                            return Ok(Idle::Finished);
                        }
                        Err(error) => return Err(failure(error)),
                    }
                }
                payload => {
                    let encoded = match payload {
                        ToolResultPayload::Json(s) => s,
                        ToolResultPayload::Value(v) => serde_json::to_string(&v)
                            .map_err(|e| format!("failed to serialize tool result: {e}"))?,
                    };
                    let tool = state.resolve_tool(id, &encoded, success)?;
                    let call = tool.call.ok_or_else(|| {
                        format!("embedded Code Mode has no promise for tool call {id}")
                    })?;
                    if success {
                        let Body::Awake(instance) = &mut self.body else {
                            return Err(parked());
                        };
                        match instance.resolve_json(call, &encoded) {
                            Ok(true) => {
                                delivered = true;
                                continue;
                            }
                            Ok(false) => {}
                            Err(djs_embed::Error::OutOfMemory) => {
                                let stored = state.take_written();
                                state.send(RuntimeEvent::Error {
                                    cell_id: state.execution_id,
                                    message: OUT_OF_MEMORY.to_owned(),
                                    stored,
                                });
                                return Ok(Idle::Finished);
                            }
                            Err(error) => return Err(failure(error)),
                        }
                    }
                    state.settle_later(id, call, tool.host);
                    self.deliver(
                        Value::Object(&[
                            ("id", Value::Number(id as f64)),
                            ("ok", Value::Bool(success)),
                            ("value", Value::Str(&encoded)),
                            ("name", Value::Str(&tool.name)),
                        ]),
                        Settled::Waiting,
                    )?;
                    return Ok(Idle::Busy);
                }
            }
        }
        if delivered {
            self.phase = Phase::Running;
            self.settled = Some(Settled::Waiting);
            self.slices = 0;
        }
        Ok(Idle::Busy)
    }

    fn deliver_timeout(&mut self, state: &mut ExecutionState, id: u64) -> Result<(), String> {
        if !state.fire_timeout(id) {
            return Ok(());
        }
        self.deliver(Value::Number(id as f64), Settled::Checkpoint)
    }

    fn idle(&mut self, state: &mut ExecutionState) -> Result<Idle, String> {
        if matches!(self.body, Body::Parked(_)) && !self.held && !self.results.is_empty() {
            return Ok(Idle::Wake);
        }
        match state.replaying(false) {
            Replaying::Live => {}
            Replaying::Diverged(reason) => {
                state.send(RuntimeEvent::Diverged {
                    cell_id: state.execution_id,
                    reason,
                });
                return Ok(Idle::Finished);
            }
            Replaying::Input(JournalEntry::Result {
                id,
                encoded,
                success,
            }) => {
                let idle = self.deliver_result(state, id, &encoded, success)?;
                self.settled = Some(Settled::Checkpoint);
                return Ok(idle);
            }
            Replaying::Input(JournalEntry::Timer { id }) => {
                self.deliver_timeout(state, id)?;
                return Ok(Idle::Busy);
            }
            Replaying::Input(_) => return Ok(Idle::Busy),
        }
        if self.held {
            return Ok(if self.parks() {
                Idle::Park
            } else {
                Idle::Quiet {
                    timer: None,
                    park: None,
                }
            });
        }
        if let Some(blocked) = self.blocked {
            if let Some(at) = self.results.iter().position(|(id, ..)| *id == blocked) {
                let (id, payload, success) = self.results.remove(at).expect("positioned result");
                let encoded = match payload {
                    ToolResultPayload::Json(s) => s,
                    ToolResultPayload::Value(v) => serde_json::to_string(&v)
                        .map_err(|e| format!("failed to serialize tool result: {e}"))?,
                };
                return self.deliver_result(state, id, &encoded, success);
            }
        } else if !self.results.is_empty() {
            return self.deliver_batch(state);
        }
        match self.settled.take() {
            Some(Settled::Checkpoint) => state.send_checkpoint(),
            Some(Settled::Waiting) => state.send_waiting(),
            None => {}
        }
        if !state.events.is_empty() {
            return Ok(Idle::Busy);
        }
        if self.blocked.is_some() {
            return Ok(Idle::Quiet {
                timer: None,
                park: None,
            });
        }
        let parks = self.parks();
        let timer = state.next_timeout_wait();
        if parks && !state.awaits_tools() && timer.is_none_or(|timer| timer >= PARK_AFTER) {
            return Ok(Idle::Park);
        }
        let now = nanocode_platform::now();
        if matches!(self.phase, Phase::Idle(None)) {
            self.phase = Phase::Idle(Some(now));
        }
        Ok(Idle::Quiet {
            timer,
            park: self
                .park_due()
                .map(|due| due.saturating_duration_since(now)),
        })
    }

    fn parks(&self) -> bool {
        match &self.body {
            Body::Awake(instance) if self.blocked.is_none() => {
                let image = instance.snapshot().image_len();
                instance.heap_used().saturating_sub(image) < image
            }
            Body::Awake(_) | Body::Parked(_) => false,
        }
    }

    fn park_due(&self) -> Option<Instant> {
        match self.phase {
            Phase::Idle(Some(since)) if self.parks() => since.checked_add(PARK_AFTER),
            Phase::Idle(_) | Phase::Running => None,
        }
    }
}

enum Idle {
    Busy,
    Finished,
    Wake,
    Park,
    Quiet {
        timer: Option<Duration>,
        park: Option<Duration>,
    },
}

fn ended(state: &mut ExecutionState, error: Option<String>) -> Result<Ran, String> {
    if let Replaying::Diverged(reason) = state.replaying(true) {
        state.send(RuntimeEvent::Diverged {
            cell_id: state.execution_id,
            reason,
        });
        return Ok(Ran::Finished);
    }
    state.send_terminal(error)?;
    Ok(Ran::Finished)
}

fn failure(error: djs_embed::Error) -> String {
    format!("embedded Code Mode execution failed: {error}")
}

pub struct EmbeddedHost {
    state: ExecutionState,
    machine: Option<Machine>,
    failure: Option<String>,
    typecheck: bool,
}

impl EmbeddedHost {
    pub fn spawn() -> Result<Self, String> {
        Ok(Self {
            state: ExecutionState::new(),
            machine: None,
            failure: None,
            typecheck: typecheck_enabled(),
        })
    }

    pub const fn with_typecheck(mut self, enabled: bool) -> Self {
        self.typecheck = enabled;
        self
    }

    pub const fn set_typecheck(&mut self, enabled: bool) {
        self.typecheck = enabled;
    }

    pub const fn typecheck(&self) -> bool {
        self.typecheck
    }

    pub async fn spawn_available() -> Result<Self, String> {
        Self::spawn()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_cell(
        &mut self,
        execution_id: u64,
        source: &str,
        stored: HashMap<String, Arc<RawValue>>,
        tools: Arc<CellTools>,
        prelude: Option<Arc<str>>,
        journaling: Option<CellJournaling>,
        interrupt: Interrupt,
    ) -> Result<(), String> {
        self.machine = None;
        if let Err(message) = crate::precheck::precheck_source(source, &tools) {
            self.state.begin(execution_id, stored, tools, journaling);
            self.state.send(RuntimeEvent::Error {
                cell_id: execution_id,
                message,
                stored: HashMap::new(),
            });
            return Ok(());
        }
        if self.typecheck
            && let Err(type_error) = crate::typecheck::typecheck_source(source, &tools)
        {
            let message = match prepared(&tools, prelude.as_ref())
                .ok()
                .and_then(|prepared| prepared.instance().ok())
                .and_then(|mut instance| instance.check_async_body_syntax(source).err())
            {
                Some(syntax_error) => syntax_error,
                None => type_error,
            };
            self.state.begin(execution_id, stored, tools, journaling);
            self.state.send(RuntimeEvent::Error {
                cell_id: execution_id,
                message,
                stored: HashMap::new(),
            });
            return Ok(());
        }
        let prepared = prepared(&tools, prelude.as_ref());
        self.state.begin(execution_id, stored, tools, journaling);
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(Unprepared::Prelude(message)) => {
                self.state.send(RuntimeEvent::Error {
                    cell_id: execution_id,
                    message,
                    stored: HashMap::new(),
                });
                return Ok(());
            }
            Err(Unprepared::Bootstrap(message)) => return Err(message),
        };
        let seed = random_seed()?;
        let mut instance = prepared.instance().map_err(failure)?;
        instance.set_interrupt(Some(&interrupt)).map_err(failure)?;
        instance.seed_random(seed).map_err(failure)?;
        #[cfg(not(target_family = "wasm"))]
        {
            let tz = cached_tz_offset_minutes();
            if tz != 0 {
                instance.set_time_zone_offset(tz).map_err(failure)?;
            }
        }
        instance
            .start_export_with_checked_async_body(
                BOOTSTRAP_MODULE,
                RUN_CELL,
                source,
                prepared.check_unbound_globals(),
            )
            .map_err(failure)?;
        self.machine = Some(Machine {
            body: Body::Awake(instance),
            prepared,
            interrupt,
            pump: None,
            phase: Phase::Running,
            results: VecDeque::new(),
            held: false,
            blocked: None,
            settled: Some(Settled::Checkpoint),
            slices: 0,
        });
        Ok(())
    }

    pub async fn read_event(&mut self) -> Result<RuntimeEvent, String> {
        loop {
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }
            if let Some(failure) = self.failure.take() {
                return Err(failure);
            }
            let Some(machine) = self.machine.as_mut() else {
                return std::future::pending().await;
            };
            let quiet = match machine.phase {
                Phase::Running => match machine.run(&mut self.state) {
                    Ok(Ran::Sliced) => {
                        self.sliced().await;
                        continue;
                    }
                    Ok(Ran::Idle) => continue,
                    Ok(Ran::Interrupted) => {
                        self.stop();
                        continue;
                    }
                    Ok(Ran::Finished) => Ok(Idle::Finished),
                    Err(error) => Err(error),
                },
                Phase::Idle(_) => machine.idle(&mut self.state),
            };
            let rested = match quiet {
                Ok(Idle::Busy) => Ok(()),
                Ok(Idle::Finished) => {
                    self.finish();
                    Ok(())
                }
                Ok(Idle::Wake) => self.wake(),
                Ok(Idle::Park) => self.park(),
                Ok(Idle::Quiet { timer, park }) => {
                    let wait = match (timer, park) {
                        (None, None) => return std::future::pending().await,
                        (Some(wait), None) | (None, Some(wait)) => wait,
                        (Some(timer), Some(park)) => timer.min(park),
                    };
                    nanocode_platform::sleep(wait).await;
                    self.rested()
                }
                Err(error) => Err(error),
            };
            if let Err(error) = rested {
                self.fail(error);
            }
        }
    }

    fn rested(&mut self) -> Result<(), String> {
        let now = nanocode_platform::now();
        if let Some(id) = self.state.next_due_timeout(now) {
            self.wake()?;
            return match self.machine.as_mut() {
                Some(machine) => machine.deliver_timeout(&mut self.state, id),
                None => Ok(()),
            };
        }
        let due = self.machine.as_ref().and_then(Machine::park_due);
        if due.is_some_and(|due| due <= now) {
            self.park()?;
        }
        Ok(())
    }

    fn park(&mut self) -> Result<(), String> {
        let Some(machine) = self.machine.take() else {
            return Ok(());
        };
        let body = match machine.body {
            Body::Awake(instance) => {
                let (parked, spare) = instance.park().map_err(failure)?;
                if let Some(spare) = spare {
                    machine.prepared.keep(spare);
                }
                Body::Parked(parked)
            }
            body @ Body::Parked(_) => body,
        };
        self.machine = Some(Machine { body, ..machine });
        Ok(())
    }

    fn wake(&mut self) -> Result<(), String> {
        let Some(machine) = self.machine.take() else {
            return Ok(());
        };
        let body = match machine.body {
            Body::Parked(parked) => {
                let mut instance = match machine.prepared.spare() {
                    Some(spare) => parked.resume_in(spare),
                    None => parked.resume(),
                }
                .map_err(failure)?;
                instance
                    .set_interrupt(Some(&machine.interrupt))
                    .map_err(failure)?;
                Body::Awake(instance)
            }
            body @ Body::Awake(_) => body,
        };
        self.machine = Some(Machine { body, ..machine });
        Ok(())
    }

    async fn sliced(&mut self) {
        if self.machine.as_mut().is_some_and(|machine| {
            machine.slices += 1;
            machine.slices >= INTERRUPT_CHECKS.load(Ordering::Relaxed)
        }) {
            let stored = self.state.take_written();
            self.state.send(RuntimeEvent::Error {
                cell_id: self.state.execution_id,
                message: EXHAUSTED.to_owned(),
                stored,
            });
            self.stop();
        }
        #[cfg(not(target_family = "wasm"))]
        nanocode_executor::yield_now().await;
    }

    fn stop(&mut self) {
        self.machine = None;
        self.state.clear();
    }

    fn finish(&mut self) {
        if let Some(Machine {
            body: Body::Awake(instance),
            prepared,
            ..
        }) = self.machine.take()
        {
            prepared.recycle(instance);
        }
        self.state.clear();
    }

    fn fail(&mut self, error: String) {
        nanocode_trace::error!(
            target: "nanocode_code_mode",
            %error,
            "an embedded Code Mode cell stopped"
        );
        self.stop();
        self.failure = Some(error);
    }

    pub fn send_tool_result(
        &mut self,
        execution_id: u64,
        id: u64,
        encoded: String,
        success: bool,
    ) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = self.machine.as_mut()
        {
            machine
                .results
                .push_back((id, ToolResultPayload::Json(encoded), success));
        }
        Ok(())
    }

    pub fn send_tool_result_value(
        &mut self,
        execution_id: u64,
        id: u64,
        value: serde_json::Value,
        success: bool,
    ) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = self.machine.as_mut()
        {
            machine
                .results
                .push_back((id, ToolResultPayload::Value(value), success));
        }
        Ok(())
    }

    pub fn hold(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = self.machine.as_mut()
            && !machine.held
        {
            machine.held = true;
            self.state.send(RuntimeEvent::Held {
                cell_id: execution_id,
            });
        }
        Ok(())
    }

    pub const fn release(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = self.machine.as_mut()
            && machine.held
        {
            machine.held = false;
            machine.settled = Some(Settled::Waiting);
        }
        Ok(())
    }

    pub async fn terminate(&mut self) {
        self.stop();
    }

    pub fn take_stored(&mut self) -> HashMap<String, Arc<RawValue>> {
        self.state.take_written()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanocode_tool_contracts::ToolOutputContent;

    fn poll_ready<F: std::future::Future>(fut: F) -> F::Output {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(out) => return out,
                std::task::Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn run_cell(source: &str, prelude: Option<&str>) -> (Vec<String>, Vec<String>, Option<String>) {
        let mut host = EmbeddedHost::spawn().expect("spawn host");
        let tools = Arc::new(
            CellTools::encode(&[serde_json::json!({
                "name": "Ping",
                "description": "ping",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "cmd": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            })])
            .expect("encode tools"),
        );
        let interrupt = Interrupt::default();
        host.start_cell(
            1,
            source,
            HashMap::new(),
            tools,
            prelude.map(Arc::from),
            None,
            interrupt,
        )
        .expect("start_cell");

        let mut called = Vec::new();
        let mut texts = Vec::new();
        let error = poll_ready(async {
            loop {
                match host.read_event().await.expect("read_event") {
                    RuntimeEvent::ToolCall { id, name, .. } => {
                        called.push(name);
                        host.send_tool_result(1, id, r#""ok""#.into(), true)
                            .expect("send_tool_result");
                    }
                    RuntimeEvent::Content {
                        content: ToolOutputContent::InputText { text },
                        ..
                    } => texts.push(text),
                    RuntimeEvent::Content { .. }
                    | RuntimeEvent::Notify { .. }
                    | RuntimeEvent::Yielded { .. }
                    | RuntimeEvent::Held { .. }
                    | RuntimeEvent::Waiting { .. }
                    | RuntimeEvent::Replayed { .. } => {}
                    RuntimeEvent::Done { .. } => break None,
                    RuntimeEvent::Error { message, .. } => break Some(message),
                    RuntimeEvent::Diverged { reason, .. } => break Some(reason),
                }
            }
        });
        (called, texts, error)
    }

    #[test]
    fn unbound_identifiers_fail_before_side_effects() {
        let cases = [
            (
                "await tools.Ping({}); sh('ls');",
                "ReferenceError: 'sh' is not defined",
            ),
            (
                "await tools.Ping({}); text(W);",
                "ReferenceError: 'W' is not defined",
            ),
            (
                "await tools.Ping({}); [1, 2].map(x => dt + x);",
                "ReferenceError: 'dt' is not defined",
            ),
            (
                "await tools.Ping({ cmd: `echo ${BASH_SOURCE}` });",
                "ReferenceError: 'BASH_SOURCE' is not defined",
            ),
            (
                "await tools.Ping({ cmd: `echo ${PIPESTATUS}` });",
                "ReferenceError: 'PIPESTATUS' is not defined",
            ),
            (
                "await tools.Ping({ cmd: `echo ${ALL_CHAINS}` });",
                "ReferenceError: 'ALL_CHAINS' is not defined",
            ),
            (
                "await tools.Ping({}); undeclaredVar = 1;",
                "ReferenceError: 'undeclaredVar' is not defined",
            ),
            (
                "const c = globalThis.crypto; await tools.Ping({}); text(missingAfterGlobalRead);",
                "ReferenceError: 'missingAfterGlobalRead' is not defined",
            ),
        ];

        for (source, expected) in cases {
            let (called, _, error) = run_cell(source, None);
            assert!(
                called.is_empty(),
                "tool side effect ran despite unbound global in: {source}"
            );
            assert_eq!(
                error.as_deref(),
                Some(expected),
                "unexpected error for: {source}"
            );
        }
    }

    #[test]
    fn valid_js_ts_globals_scopes_and_guards_pass() {
        let source = r#"
            const globalsOk = [
                typeof tools,
                typeof text,
                typeof image,
                typeof audio,
                typeof generatedImage,
                typeof ALL_TOOLS,
                typeof Buffer,
                typeof process,
                typeof require,
                typeof URL,
                typeof crypto,
                typeof structuredClone,
                typeof setTimeout,
                typeof clearTimeout,
                typeof Math,
                typeof JSON,
                typeof Promise,
                typeof Object,
                typeof toString,
                typeof valueOf,
                typeof hasOwnProperty,
                typeof store,
                typeof load,
                typeof notify,
                typeof yield_control,
                typeof exit,
                typeof globalThis,
                typeof global,
            ].every(t => t !== "undefined");

            const res = hoisted(1);
            function hoisted(x: number): number { return x + 1; }

            type Pair = { a: number; b?: string };
            interface Box<T> { value: T }
            enum Kind { A = 1, B = 2 }
            namespace Ns { export const v = 3; }

            const { a: renamed, b = "def", ...restObj } = { a: 1, c: 2 } as Pair & { c: number };
            const [first, ...restArr] = [10, 20, 30] satisfies number[];
            let total = renamed + first + restArr.length + Object.keys(restObj).length + Kind.A + Ns.v + res;
            var legacy = b.length;
            const fnExpr = function namedFn(n: number): number { return n > 0 ? namedFn(n - 1) : 0; };
            const Cls = class NamedCls { get id() { return NamedCls.name.length; } };
            total += legacy + fnExpr(2) + new Cls().id;

            outer: for (const item of [1, 2]) {
                for (const key in { propKey: item }) {
                    if (key === "propKey") break outer;
                }
            }

            const t = typeof totallyUndeclaredTypeofTarget;
            if (typeof window !== "undefined") {
                total += window.innerWidth;
            }

            const obj: Box<number> = { value: total };
            text(JSON.stringify({ globalsOk, t, value: obj.value }));
        "#;

        let (_, texts, error) = run_cell(source, None);
        assert_eq!(error, None);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains(r#""globalsOk":true"#), "got {}", texts[0]);
        assert!(texts[0].contains(r#""t":"undefined""#), "got {}", texts[0]);
    }

    #[test]
    fn try_blocks_and_dynamic_global_mutations_do_not_false_positive() {
        let cases = [
            "try { missingInTry(); } catch (e) { text(e.name); }",
            "function helper() { return missingInHelper; } try { helper(); } catch (e) { text(e.name); }",
            "globalThis.dynX = 42; text(String(dynX));",
            "global.dynY = 43; text(String(dynY));",
            "Object.assign(globalThis, { dynZ: 44 }); text(String(dynZ));",
            "eval('globalThis.dynE = 45'); text(String(dynE));",
            "Function('globalThis.dynF = 46')(); text(String(dynF));",
        ];

        for source in cases {
            let (_, texts, error) = run_cell(source, None);
            assert_eq!(error, None, "false positive on: {source}");
            assert_eq!(texts.len(), 1, "missing output on: {source}");
        }
    }

    #[test]
    fn prelude_globals_and_lexical_preludes_work_without_false_positives() {
        let (_, texts, error) = run_cell(
            "text(PRELUDE_FN());",
            Some("globalThis.PRELUDE_FN = () => 'from-prelude';"),
        );
        assert_eq!(error, None);
        assert_eq!(texts, vec!["from-prelude"]);

        let (called, _, error) = run_cell(
            "await tools.Ping({}); text(missingAfterPrelude);",
            Some("globalThis.PRELUDE_FN = () => 'from-prelude';"),
        );
        assert!(called.is_empty());
        assert_eq!(
            error.as_deref(),
            Some("ReferenceError: 'missingAfterPrelude' is not defined")
        );

        let (_, texts, error) = run_cell(
            "text(String(PRELUDE_CONST));",
            Some("globalThis.PRELUDE_CONST = 7;"),
        );
        assert_eq!(error, None);
        assert_eq!(texts, vec!["7"]);

        let (called, _, error) = run_cell(
            "await tools.Ping({}); text(String(LOCAL_ONLY));",
            Some("const LOCAL_ONLY = 7;"),
        );
        assert!(called.is_empty());
        assert_eq!(
            error.as_deref(),
            Some("ReferenceError: 'LOCAL_ONLY' is not defined")
        );

        let (_, texts, error) = run_cell(
            "text(String(IN_CELL_PRELUDE));",
            Some("globalThis.IN_CELL_PRELUDE = load('k') ?? 9;"),
        );
        assert_eq!(error, None);
        assert_eq!(texts, vec!["9"]);
    }

    #[test]
    fn stringify_formats_process_results_unescaped_and_keeps_arbitrary_json() {
        let (_, formatted, error) = run_cell(
            r#"
const proc = {
  chunk_id: "abc123",
  wall_time_seconds: 0.412,
  exit_code: 0,
  original_token_count: 42,
  output: "line1\n\"quoted\"\tcol\nline2",
};
text(proc);
"#,
            None,
        );
        assert_eq!(error, None);
        assert_eq!(
            formatted,
            vec!["exit_code: 0\nline1\n\"quoted\"\tcol\nline2"]
        );

        let (_, json_raw, error) = run_cell(
            r#"
const proc = {
  chunk_id: "abc123",
  wall_time_seconds: 0.412,
  exit_code: 0,
  original_token_count: 42,
  output: "line1\n\"quoted\"\tcol\nline2",
};
text(JSON.stringify(proc));
"#,
            None,
        );
        assert_eq!(error, None);
        assert!(formatted[0].len() < json_raw[0].len());

        let cases = [
            (
                r#"text({ session_id: 7, wall_time_seconds: 5.0, output: "still running\n" });"#,
                "session_id: 7\nstill running\n",
            ),
            (r#"text({ exit_code: 1, output: "" });"#, "exit_code: 1"),
            (
                r#"text({ wall_time_seconds: 0.2, output: "plain output" });"#,
                "plain output",
            ),
            (
                r#"text({ output: "plain only" });"#,
                r#"{"output":"plain only"}"#,
            ),
            (
                r#"text({ output: "extra key", exit_code: 0, extra: true });"#,
                r#"{"output":"extra key","exit_code":0,"extra":true}"#,
            ),
            (r#"text({ a: 1, b: "x\ny" });"#, r#"{"a":1,"b":"x\ny"}"#),
        ];
        for (source, expected) in cases {
            let (_, texts, error) = run_cell(source, None);
            assert_eq!(error, None, "source={source}");
            assert_eq!(texts, vec![expected], "source={source}");
        }
    }

    #[test]
    fn syntax_error_beats_typecheck_error_on_broken_template_literal() {
        let mut host = EmbeddedHost::spawn().unwrap().with_typecheck(true);
        let tools = Arc::new(CellTools::encode(&[]).unwrap());
        let src = "const s = String.raw`hello `world`.The`;";
        host.start_cell(1, src, HashMap::new(), tools, None, None, Interrupt::new())
            .unwrap();
        let event = nanocode_sync::block_on(host.read_event()).unwrap();
        match event {
            RuntimeEvent::Error { message, .. } => {
                assert!(
                    message.starts_with("SyntaxError:"),
                    "expected SyntaxError, got: {message}"
                );
            }
            _ => panic!("expected Error event"),
        }
    }
}
