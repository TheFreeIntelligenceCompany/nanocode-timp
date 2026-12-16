use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, LazyLock, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use djs_embed::{
    Builder, CallId, HostCall, Instance, JsonSink, Limits, Snapshot, Source, StringifyError, Throw,
    ValueRef,
};
use nanocode_platform::Instant;
use nanocode_sync::{Atom, Slot};
use serde::{Serialize, Serializer};
use serde_json::{Value, value::RawValue};

use nanocode_tool_contracts::ToolOutputContent;

use nanocode_cell_journal::{CellJournaling, JournalEntry, JournalWriter};
pub(crate) use crate::setup::{BOOTSTRAP_MODULE, NEXT, RUN_CELL};
use crate::setup::{
    CATALOG, CLEAR_TIMEOUT, CONTENT, Definitions, EXIT, LOAD, NOTIFY, SET_TIMEOUT, SETTLE, SETTLED,
    STORE, SYNC_TOOL, TEXT, TOOL, VALUE, YIELD,
};

pub enum RuntimeEvent {
    ToolCall {
        cell_id: u64,
        id: u64,
        name: String,
        input: Value,
        host: bool,
    },
    Notify {
        cell_id: u64,
        text: String,
    },
    Content {
        cell_id: u64,
        content: ToolOutputContent,
    },
    Yielded {
        cell_id: u64,
    },
    Done {
        cell_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Error {
        cell_id: u64,
        message: String,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Held {
        cell_id: u64,
    },
    Waiting {
        cell_id: u64,
    },
    Replayed {
        cell_id: u64,
    },
    Diverged {
        cell_id: u64,
        reason: String,
    },
}

impl RuntimeEvent {
    pub const fn cell_id(&self) -> u64 {
        match self {
            Self::ToolCall { cell_id, .. }
            | Self::Notify { cell_id, .. }
            | Self::Content { cell_id, .. }
            | Self::Yielded { cell_id, .. }
            | Self::Done { cell_id, .. }
            | Self::Error { cell_id, .. }
            | Self::Held { cell_id }
            | Self::Waiting { cell_id }
            | Self::Replayed { cell_id }
            | Self::Diverged { cell_id, .. } => *cell_id,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
static PER_CELL_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/code-mode.snap.deflate"));

#[cfg(target_arch = "wasm32")]
static BASE_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/djs-base.deflate"));

const PRELUDE_SCRIPT: &str = "nanocode:prelude";

#[derive(Clone)]
pub(crate) enum Unprepared {
    Prelude(String),
    Bootstrap(String),
}

#[derive(Clone, Copy, PartialEq)]
enum PreludeRuns {
    AtSetup,
    InCell,
}

fn build(
    tools: &CellTools,
    prelude: Option<&str>,
    runs: PreludeRuns,
) -> Result<Snapshot, Unprepared> {
    let Some(source) = prelude else {
        return per_cell_snapshot();
    };
    let defs = tools.definitions().map_err(bootstrap_error)?;
    stored(|| {
        let definitions = Definitions::AtSetup(defs);
        let builder = crate::setup::builder(&definitions, runs == PreludeRuns::AtSetup)
            .source(Source::script(
                PRELUDE_SCRIPT,
                format!("globalThis.__nanocodePrelude = function (tools, call, callSync) {{\n{source}\n}};\n"),
            ))
            .source(crate::setup::bootstrap(&definitions).map_err(bootstrap_error)?);
        Ok(crate::setup::node(builder))
    })
}

fn per_cell_snapshot() -> Result<Snapshot, Unprepared> {
    static SHARED: OnceLock<Snapshot> = OnceLock::new();
    if let Some(snapshot) = SHARED.get() {
        return Ok(snapshot.clone());
    }
    let builder = crate::setup::per_cell().map_err(bootstrap_error)?;
    let snapshot = match embedded(builder) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            nanocode_trace::warn!(%error, "the build-time Code Mode snapshot did not load; building it");
            stored(|| crate::setup::per_cell().map_err(bootstrap_error))?
        }
    };
    Ok(SHARED.get_or_init(|| snapshot).clone())
}

#[cfg(not(target_arch = "wasm32"))]
fn per_cell_image() -> Result<&'static [u8], String> {
    static IMAGE: OnceLock<Box<[u8]>> = OnceLock::new();
    if crate::sim::mutated(crate::sim::Mutation::ImageNotInflated) {
        return Ok(PER_CELL_IMAGE);
    }
    if let Some(image) = IMAGE.get() {
        return Ok(image);
    }
    let image = crate::image::unpack(PER_CELL_IMAGE)?;
    Ok(IMAGE.get_or_init(|| image.into_boxed_slice()))
}

#[cfg(not(target_arch = "wasm32"))]
fn embedded(builder: Builder) -> Result<Snapshot, String> {
    Snapshot::from_static(builder, per_cell_image()?).map_err(|error| error.to_string())
}

#[cfg(target_arch = "wasm32")]
fn embedded(_builder: Builder) -> Result<Snapshot, String> {
    Err("embedded snapshot disabled on wasm32".to_owned())
}

pub fn embedded_snapshot_loads() -> Result<(), String> {
    embedded(crate::setup::per_cell()?).map(drop)
}

fn bootstrap_error(message: String) -> Unprepared {
    Unprepared::Bootstrap(format!(
        "failed to compile the embedded Code Mode bootstrap: {message}"
    ))
}

fn stored(make: impl Fn() -> Result<Builder, Unprepared>) -> Result<Snapshot, Unprepared> {
    let builder = make()?;
    let Some(store) = SNAPSHOT_STORE.read(Clone::clone) else {
        return compile(builder);
    };
    let setup = builder.setup_hash();
    let load: djs_embed::StoreLoad = {
        let store = Arc::clone(&store);
        Arc::new(move || store.load(setup))
    };
    if let Some(bytes) = store.load(setup) {
        match Snapshot::from_store(builder, bytes, Arc::clone(&load)) {
            Ok(snapshot) => return Ok(snapshot),
            Err(error) => {
                nanocode_trace::warn!(%error, setup, "a stored Code Mode snapshot did not load; building it");
            }
        }
        let snapshot = compile(make()?)?;
        store.save(setup, snapshot.to_bytes());
        return Ok(snapshot.stored(load));
    }
    let snapshot = compile(builder)?;
    store.save(setup, snapshot.to_bytes());
    Ok(snapshot.stored(load))
}

fn compile(builder: Builder) -> Result<Snapshot, Unprepared> {
    #[cfg(target_arch = "wasm32")]
    let built = {
        let base = crate::image::unpack(BASE_IMAGE).map_err(bootstrap_error)?;
        builder.build_with_base(base)
    };
    #[cfg(not(target_arch = "wasm32"))]
    let built = builder.build();
    built.map_err(|error| match error {
        djs_embed::Error::Syntax { source, message } if source == PRELUDE_SCRIPT => {
            Unprepared::Prelude(format!(
                "failed to compile the Code Mode prelude: {message}"
            ))
        }
        error => Unprepared::Bootstrap(format!(
            "failed to compile the embedded Code Mode bootstrap: {error}"
        )),
    })
}

pub(crate) struct Prepared {
    tools: Weak<CellTools>,
    definitions: Box<str>,
    prelude: Option<Arc<str>>,
    prelude_in_cell: bool,
    snapshot: Snapshot,
    spares: Box<[Slot<Instance>]>,
}

static CELL_MEMORY: LazyLock<AtomicUsize> =
    LazyLock::new(|| AtomicUsize::new(crate::memory::machine_cell_memory()));

pub trait SnapshotStore: Send + Sync {
    fn load(&self, setup: u64) -> Option<Vec<u8>>;
    fn save(&self, setup: u64, bytes: Vec<u8>);
}

static SNAPSHOT_STORE: LazyLock<Atom<Option<Arc<dyn SnapshotStore>>>> =
    LazyLock::new(Atom::default);

pub fn set_snapshot_store(store: Option<Arc<dyn SnapshotStore>>) {
    SNAPSHOT_STORE.set(store);
}

pub fn set_cell_memory(bytes: usize) {
    CELL_MEMORY.store(bytes, Ordering::Relaxed);
}

pub fn cell_memory() -> usize {
    CELL_MEMORY.load(Ordering::Relaxed)
}

impl Prepared {
    pub(crate) fn check_unbound_globals(&self) -> bool {
        !self.prelude_in_cell
    }

    pub(crate) fn instance(&self) -> Result<Instance, djs_embed::Error> {
        let memory = CELL_MEMORY.load(Ordering::Relaxed);
        match self.spare().filter(|spare| spare.limits().memory == memory) {
            Some(instance) => Ok(instance),
            None => self.snapshot.instantiate(Limits {
                memory,
                fuel: u64::MAX,
                ..Limits::default()
            }),
        }
    }

    pub(crate) fn spare(&self) -> Option<Instance> {
        self.spares.iter().find_map(Slot::take)
    }

    pub(crate) fn recycle(&self, mut instance: Instance) {
        if !self.spares.is_empty() && matches!(instance.reset_written(), Ok(true)) {
            self.keep(instance);
        }
    }

    pub(crate) fn keep(&self, mut instance: Instance) {
        for slot in &self.spares {
            if slot.is_empty() {
                match slot.put(instance) {
                    Some(displaced) => instance = displaced,
                    None => return,
                }
            }
        }
    }
}

fn with_prelude(
    tools: &CellTools,
    prelude: Option<&Arc<str>>,
) -> Result<(Snapshot, bool), Unprepared> {
    static IN_CELL: OnceLock<Atom<Vec<Weak<str>>>> = OnceLock::new();
    let Some(prelude) = prelude else {
        return build(tools, None, PreludeRuns::InCell).map(|snapshot| (snapshot, false));
    };
    let in_cell = IN_CELL.get_or_init(Atom::default);
    let known = in_cell.read(|preludes| {
        preludes
            .iter()
            .filter_map(Weak::upgrade)
            .any(|known| Arc::ptr_eq(&known, prelude) || *known == **prelude)
    });
    if !known {
        match build(tools, Some(prelude), PreludeRuns::AtSetup) {
            Ok(snapshot) => return Ok((snapshot, false)),
            Err(Unprepared::Prelude(message)) => return Err(Unprepared::Prelude(message)),
            Err(Unprepared::Bootstrap(_)) => in_cell.update(|preludes| {
                preludes.retain(|known| known.strong_count() > 0);
                preludes.push(Arc::downgrade(prelude));
            }),
        }
    }
    build(tools, Some(prelude), PreludeRuns::InCell).map(|snapshot| (snapshot, true))
}

pub(crate) fn prepared(
    tools: &Arc<CellTools>,
    prelude: Option<&Arc<str>>,
) -> Result<Arc<Prepared>, Unprepared> {
    if prelude.is_none() {
        static SHARED_PREPARED: OnceLock<Arc<Prepared>> = OnceLock::new();
        if let Some(prepared) = SHARED_PREPARED.get() {
            return Ok(Arc::clone(prepared));
        }
        let snapshot = per_cell_snapshot()?;
        let spares = if snapshot.is_stored() {
            0
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
        };
        let prepared = Arc::new(Prepared {
            tools: Weak::new(),
            definitions: Box::from(""),
            prelude: None,
            prelude_in_cell: false,
            snapshot,
            spares: (0..spares).map(|_| Slot::default()).collect(),
        });
        return Ok(Arc::clone(SHARED_PREPARED.get_or_init(|| prepared)));
    }
    type Snapshots = Vec<Arc<Prepared>>;
    static SNAPSHOTS: OnceLock<Atom<Snapshots>> = OnceLock::new();
    let snapshots = SNAPSHOTS.get_or_init(Atom::default);
    let defs = tools.definitions().map_err(bootstrap_error)?;
    let find = |list: &Snapshots| {
        list.iter().position(|prepared| {
            (std::ptr::eq(prepared.tools.as_ptr(), Arc::as_ptr(tools))
                || &*prepared.definitions == defs)
                && prepared.prelude.as_deref() == prelude.map(|prelude| &**prelude)
        })
    };
    let found =
        snapshots.read(|list| find(list).map(|at| (at + 1 == list.len(), Arc::clone(&list[at]))));
    match found {
        Some((true, prepared)) => return Ok(prepared),
        Some((false, _)) => {
            let recent = snapshots.update(|list| {
                find(list).map(|at| {
                    let prepared = list.remove(at);
                    list.push(Arc::clone(&prepared));
                    prepared
                })
            });
            if let Some(prepared) = recent {
                return Ok(prepared);
            }
        }
        None => {}
    }
    let (snapshot, prelude_in_cell) = with_prelude(tools, prelude)?;
    let spares = if snapshot.is_stored() {
        0
    } else {
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
    };
    let prepared = Arc::new(Prepared {
        tools: Arc::downgrade(tools),
        definitions: defs.to_owned().into_boxed_str(),
        prelude: prelude.cloned(),
        prelude_in_cell,
        snapshot,
        spares: (0..spares).map(|_| Slot::default()).collect(),
    });
    Ok(snapshots.update(|list| match find(list) {
        Some(at) => Arc::clone(&list[at]),
        None => {
            let recent = list.pop();
            list.retain(|prepared| prepared.tools.strong_count() > 0);
            list.extend(recent);
            list.push(Arc::clone(&prepared));
            Arc::clone(&prepared)
        }
    }))
}

pub(crate) enum Reply<'a> {
    Nothing,
    Number(f64),
    Text(Cow<'a, str>),
    Lossy(Vec<u8>),
    Bytes(Vec<u8>),
    Promise(u64),
    Block(u64),
    Settle {
        call: CallId,
        fulfilled: bool,
        handled: bool,
    },
}

pub(crate) struct PendingTool {
    pub(crate) call: Option<CallId>,
    pub(crate) host: bool,
    pub(crate) name: String,
}

pub(crate) struct ExecutionState {
    pub(crate) execution_id: u64,
    pub(crate) events: VecDeque<RuntimeEvent>,
    stored: HashMap<String, Arc<RawValue>>,
    written: HashMap<String, Arc<RawValue>>,
    tools: Option<Arc<CellTools>>,
    pending_tools: HashMap<u64, PendingTool>,
    settles: HashMap<u64, (CallId, bool)>,
    pending_timeouts: HashMap<u64, PendingTimeout>,
    timeout_order: BTreeSet<(Instant, u64)>,
    next_tool_id: u64,
    next_timeout_id: u64,
    pending_text: Option<String>,
    journal: Option<JournalWriter>,
    replay: Option<Replay>,
    settling: Option<Option<String>>,
    exited: Option<Option<String>>,
    started: Instant,
    monotonic_base: f64,
    monotonic_floor: f64,
}

struct Replay {
    entries: Vec<JournalEntry>,
    pos: usize,
    diverged: Option<String>,
}

enum Expectation {
    Live(JournalEntry),
    Replayed(JournalEntry),
    Diverged,
}

pub(crate) enum Replaying {
    Live,
    Input(JournalEntry),
    Diverged(String),
}

const PENDING_TEXT_BYTES: usize = 64 * 1024;

impl ExecutionState {
    pub(crate) fn new() -> Self {
        Self {
            execution_id: 0,
            events: VecDeque::new(),
            stored: HashMap::new(),
            written: HashMap::new(),
            tools: None,
            pending_tools: HashMap::new(),
            settles: HashMap::new(),
            pending_timeouts: HashMap::new(),
            timeout_order: BTreeSet::new(),
            next_tool_id: 1,
            next_timeout_id: 1,
            pending_text: None,
            journal: None,
            replay: None,
            settling: None,
            exited: None,
            started: nanocode_platform::now(),
            monotonic_base: 0.0,
            monotonic_floor: 0.0,
        }
    }

    pub(crate) fn begin(
        &mut self,
        execution_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
        tools: Arc<CellTools>,
        journaling: Option<CellJournaling>,
    ) {
        let (journal, replay, monotonic_base) =
            journaling.map_or((None, None, 0.0), |journaling| {
                let monotonic_base = journaling
                    .started_at_ms
                    .filter(|_| journaling.replay.is_some())
                    .map_or(0.0, |started_at_ms| {
                        wall_since(started_at_ms).as_secs_f64() * 1000.0
                    });
                (
                    Some(journaling.journal.writer()),
                    journaling.replay.map(|entries| Replay {
                        entries,
                        pos: 0,
                        diverged: None,
                    }),
                    monotonic_base,
                )
            });
        self.execution_id = execution_id;
        self.stored = stored;
        self.written.clear();
        self.tools = Some(tools);
        self.pending_tools.clear();
        self.settles.clear();
        self.pending_timeouts.clear();
        self.timeout_order.clear();
        self.next_tool_id = 1;
        self.next_timeout_id = 1;
        self.pending_text = None;
        self.journal = journal;
        self.replay = replay;
        self.settling = None;
        self.exited = None;
        self.started = nanocode_platform::now();
        self.monotonic_base = monotonic_base;
        self.monotonic_floor = 0.0;
    }

    pub(crate) fn clear(&mut self) {
        self.tools = None;
        self.pending_tools.clear();
        self.settles.clear();
        self.pending_timeouts.clear();
        self.timeout_order.clear();
        self.journal = None;
        self.replay = None;
    }

    pub(crate) const fn journaling(&self) -> bool {
        self.journal.is_some() || self.replay.is_some()
    }

    fn record(&mut self, entry: JournalEntry, weight: usize) {
        if let Some(journal) = &mut self.journal {
            journal.record(entry, weight);
        }
    }

    fn expect(&mut self, wanted: JournalEntry, weight: usize) -> Expectation {
        if self
            .replay
            .as_ref()
            .is_some_and(|replay| replay.diverged.is_none() && replay.pos >= replay.entries.len())
        {
            self.finish_replay();
        }
        let Some(replay) = self.replay.as_mut() else {
            if self.journal.is_some() {
                self.record(wanted.clone(), weight);
            }
            return Expectation::Live(wanted);
        };
        if replay.diverged.is_some() {
            return Expectation::Diverged;
        }
        match replay.entries.get(replay.pos).cloned() {
            Some(found) if found.same_step(&wanted) => {
                replay.pos += 1;
                self.record(found.clone(), weight);
                Expectation::Replayed(found)
            }
            found => {
                replay.diverged = Some(divergence(replay.pos, found.as_ref(), &wanted));
                Expectation::Diverged
            }
        }
    }

    fn finish_replay(&mut self) {
        if self.replay.take().is_none() {
            return;
        }
        let now = nanocode_platform::now();
        let mut scheduled = Vec::new();
        for (id, timeout) in &mut self.pending_timeouts {
            let Some((at_ms, delay_ms)) = timeout.planned.take() else {
                continue;
            };
            let due =
                Duration::from_millis(delay_ms.saturating_add(1)).saturating_sub(wall_since(at_ms));
            timeout.deadline = now.checked_add(due);
            if let Some(deadline) = timeout.deadline {
                scheduled.push((deadline, *id));
            }
        }
        self.timeout_order.extend(scheduled);
        self.send(RuntimeEvent::Replayed {
            cell_id: self.execution_id,
        });
    }

    pub(crate) fn replaying(&mut self, finished: bool) -> Replaying {
        let Some(replay) = self.replay.as_ref() else {
            return Replaying::Live;
        };
        if let Some(reason) = &replay.diverged {
            return Replaying::Diverged(reason.clone());
        }
        let position = replay.pos;
        let Some(entry) = replay.entries.get(position).cloned() else {
            self.finish_replay();
            return Replaying::Live;
        };
        if finished {
            return Replaying::Diverged(format!(
                "the script finished before journal entry {position} ({})",
                entry.describe()
            ));
        }
        let known = match &entry {
            JournalEntry::Result { id, .. } => self.pending_tools.contains_key(id),
            JournalEntry::Timer { id } => self.pending_timeouts.contains_key(id),
            _ => false,
        };
        if !known {
            return Replaying::Diverged(format!(
                "the script did not reach {} that the journal recorded at entry {position}",
                entry.describe()
            ));
        }
        if let Some(replay) = self.replay.as_mut() {
            replay.pos += 1;
        }
        Replaying::Input(entry)
    }

    pub(crate) fn random_bytes(&mut self, live: Vec<u8>) -> Vec<u8> {
        if !self.journaling() {
            return live;
        }
        let length = live.len();
        match self.expect(JournalEntry::Bytes { data: live }, length) {
            Expectation::Live(JournalEntry::Bytes { data })
            | Expectation::Replayed(JournalEntry::Bytes { data }) => data,
            _ => vec![0; length],
        }
    }

    pub(crate) fn send(&mut self, event: RuntimeEvent) {
        self.flush_text();
        if let Some(journal) = &mut self.journal {
            journal.publish();
        }
        self.events.push_back(event);
    }

    pub(crate) fn flush_text(&mut self) {
        let Some(text) = self.pending_text.take() else {
            return;
        };
        self.events.push_back(RuntimeEvent::Content {
            cell_id: self.execution_id,
            content: ToolOutputContent::InputText { text },
        });
    }

    fn push_text(&mut self, text: String) {
        let text = without_data_urls(text);
        match self.pending_text.as_mut() {
            Some(buffered) => {
                buffered.push('\n');
                buffered.push_str(&text);
            }
            None => self.pending_text = Some(text),
        }
        if self
            .pending_text
            .as_ref()
            .is_some_and(|buffered| buffered.len() >= PENDING_TEXT_BYTES)
        {
            self.flush_text();
        }
    }

    pub(crate) fn settling(&mut self) -> Option<Option<String>> {
        self.settling.take()
    }

    pub(crate) const fn exited(&mut self) -> Option<Option<String>> {
        self.exited.take()
    }

    pub(crate) fn host_call(&mut self, call: &HostCall<'_>) -> Result<Reply<'_>, Throw> {
        match call.fn_id() {
            TOOL => {
                let name = call
                    .arg(0)
                    .as_str()
                    .ok_or_else(|| Throw::type_error("argument 0 must be a string".to_owned()))?;
                let host = call.arg(2).as_bool().unwrap_or(false);
                let preencoded = call.arg(3).as_bool().unwrap_or(false);
                let Some((input, weight_hint)) = decode_tool_arg(call.arg(1), preencoded)? else {
                    return Ok(Reply::Nothing);
                };
                self.tool(&name, input, weight_hint, host)
                    .map(Reply::Promise)
            }
            SYNC_TOOL => {
                let name = call
                    .arg(0)
                    .as_str()
                    .ok_or_else(|| Throw::type_error("argument 0 must be a string".to_owned()))?;
                let host = call.arg(2).as_bool().unwrap_or(false);
                let preencoded = call.arg(3).as_bool().unwrap_or(false);
                let Some((input, weight_hint)) = decode_tool_arg(call.arg(1), preencoded)? else {
                    return Ok(Reply::Nothing);
                };
                self.tool(&name, input, weight_hint, host).map(Reply::Block)
            }
            CONTENT => self.content(&text(call, 0)?).map(|()| Reply::Nothing),
            TEXT => {
                self.push_text(text(call, 0)?);
                Ok(Reply::Nothing)
            }
            LOAD => {
                let key = text(call, 0)?;
                Ok(self.stored.get(&key).map_or(Reply::Nothing, |value| {
                    Reply::Text(Cow::Borrowed(value.get()))
                }))
            }
            STORE => {
                let key = text(call, 0)?;
                let encoded = text(call, 1)?;
                let value = serde_json::from_str::<Value>(&encoded)
                    .and_then(|_| RawValue::from_string(encoded))
                    .map_err(|error| {
                        Throw::type_error(format!(
                            "Unable to store {}: {error}",
                            Value::from(key.as_str())
                        ))
                    })?;
                self.written.insert(key, Arc::from(value));
                Ok(Reply::Nothing)
            }
            NOTIFY => {
                let text = without_data_urls(text(call, 0)?);
                self.send(RuntimeEvent::Notify {
                    cell_id: self.execution_id,
                    text,
                });
                Ok(Reply::Nothing)
            }
            YIELD => {
                self.send(RuntimeEvent::Yielded {
                    cell_id: self.execution_id,
                });
                Ok(Reply::Nothing)
            }
            SET_TIMEOUT => {
                let delay_ms = normalize_delay_ms(call.arg(0).as_number().unwrap_or(0.0));
                Ok(Reply::Number(self.set_timeout(delay_ms) as f64))
            }
            CLEAR_TIMEOUT => {
                let id = normalize_delay_ms(call.arg(0).as_number().unwrap_or(0.0));
                if let Some(deadline) = self
                    .pending_timeouts
                    .remove(&id)
                    .and_then(|timeout| timeout.deadline)
                {
                    self.timeout_order.remove(&(deadline, id));
                }
                Ok(Reply::Nothing)
            }
            VALUE => {
                let kind = call.arg(0).as_number().unwrap_or(0.0) as u8;
                let live = match kind {
                    0 => wall_ms() as f64,
                    1 => {
                        self.monotonic_base
                            + nanocode_platform::elapsed(self.started).as_secs_f64() * 1000.0
                    }
                    _ => call.arg(1).as_number().unwrap_or(0.0),
                };
                Ok(Reply::Number(self.value(kind, live)))
            }
            SETTLED => {
                let arg = call.arg(0);
                let error = if arg.is_undefined() || arg.is_null() {
                    None
                } else {
                    Some(text(call, 0)?)
                };
                self.settling = Some(error);
                Ok(Reply::Nothing)
            }
            EXIT => {
                let arg = call.arg(0);
                let error = if arg.is_undefined() || arg.is_null() {
                    None
                } else {
                    Some(text(call, 0)?)
                };
                self.exited = Some(error);
                Ok(Reply::Nothing)
            }
            SETTLE => {
                let id = call.arg(0).as_number().unwrap_or(0.0) as u64;
                let fulfilled = call.arg(2).as_bool().unwrap_or(false);
                Ok(self
                    .settles
                    .remove(&id)
                    .map_or(Reply::Nothing, |(call, host)| Reply::Settle {
                        call,
                        fulfilled,
                        handled: !host && !fulfilled,
                    }))
            }
            CATALOG => {
                let kind = call.arg(0).as_number().unwrap_or(0.0) as u8;
                let Some(tools) = self.tools.as_ref() else {
                    return Ok(Reply::Nothing);
                };
                if kind == 2 {
                    let defs = tools.definitions().map_err(Throw::type_error)?;
                    return Ok(Reply::Text(Cow::Borrowed(defs)));
                }
                let encoded = if kind == 1 {
                    tools.schemas()
                } else {
                    tools.descriptions()
                };
                Ok(Reply::Text(Cow::Owned(encoded.map_err(Throw::type_error)?)))
            }
            _ => crate::bytes::host_call(self, call),
        }
    }

    fn tool(
        &mut self,
        name: &str,
        decoded: Option<Value>,
        weight_hint: usize,
        host: bool,
    ) -> Result<u64, Throw> {
        let (name, input) = if !host && let Some(tools) = self.tools.as_ref() {
            if let Some(meta) = tools.by_name.get(name) {
                let input = match decoded {
                    Some(v) => v,
                    None if meta.is_function => Value::Object(serde_json::Map::new()),
                    None => Value::Null,
                };
                if let Some(schema) = meta.schema(&tools.tools)
                    && let Err(reason) = schema.validate_root(&input)
                {
                    return Err(Throw::type_error(format!(
                        "Invalid arguments for tool {name}: {reason}"
                    )));
                }
                (meta.tool_name.clone(), input)
            } else if let Some((prefix, method)) = split_mcp_deferred(name)
                && let Some(caller) = tools.mcp_callers.get(prefix)
            {
                let args = match decoded {
                    Some(v) if !v.is_null() => v,
                    _ => Value::Object(serde_json::Map::new()),
                };
                let mut map = serde_json::Map::with_capacity(2);
                map.insert("name".to_owned(), Value::String(method.to_owned()));
                map.insert("arguments".to_owned(), args);
                (caller.clone(), Value::Object(map))
            } else {
                (name.to_owned(), decoded.unwrap_or(Value::Null))
            }
        } else {
            (name.to_owned(), decoded.unwrap_or(Value::Null))
        };
        let id = self.next_tool_id;
        self.next_tool_id = self.next_tool_id.saturating_add(1);
        self.pending_tools.insert(
            id,
            PendingTool {
                call: None,
                host,
                name: name.clone(),
            },
        );
        let cell_id = self.execution_id;
        if !self.journaling() {
            self.send(RuntimeEvent::ToolCall {
                cell_id,
                id,
                name,
                input,
                host,
            });
            return Ok(id);
        }
        let weight = name.len().saturating_add(weight_hint);
        match self.expect(
            JournalEntry::Call {
                id,
                name,
                input,
                host,
            },
            weight,
        ) {
            Expectation::Live(JournalEntry::Call {
                id,
                name,
                input,
                host,
            }) => self.send(RuntimeEvent::ToolCall {
                cell_id,
                id,
                name,
                input,
                host,
            }),
            Expectation::Live(_) | Expectation::Replayed(_) => self.flush_text(),
            Expectation::Diverged => {}
        }
        Ok(id)
    }

    fn content(&mut self, content_json: &str) -> Result<(), Throw> {
        let content: ToolOutputContent = serde_json::from_str(content_json)
            .map_err(|error| Throw::type_error(format!("invalid output content: {error}")))?;
        let content = match content {
            ToolOutputContent::InputAudio { ref audio_url }
                if crate::audio::wav_duration_seconds(audio_url)
                    .is_some_and(|duration| duration < 0.025) =>
            {
                ToolOutputContent::InputText {
                    text: "Audio output omitted because the clip is shorter than 25 ms; use a longer clip.".to_owned(),
                }
            }
            content => content,
        };
        match content {
            ToolOutputContent::InputText { text } => self.push_text(text),
            content => self.send(RuntimeEvent::Content {
                cell_id: self.execution_id,
                content,
            }),
        }
        Ok(())
    }

    fn set_timeout(&mut self, delay_ms: u64) -> u64 {
        let id = self.next_timeout_id;
        self.next_timeout_id = self.next_timeout_id.saturating_add(1);
        let mut deadline = nanocode_platform::now().checked_add(Duration::from_millis(delay_ms));
        let mut planned = None;
        if self.journaling() {
            let wanted = JournalEntry::Timeout {
                id,
                delay_ms,
                at_ms: wall_ms(),
            };
            match self.expect(wanted, 0) {
                Expectation::Replayed(JournalEntry::Timeout { at_ms, .. }) => {
                    planned = Some((at_ms, delay_ms));
                    deadline = None;
                }
                Expectation::Diverged => deadline = None,
                Expectation::Live(_) | Expectation::Replayed(_) => {}
            }
        }
        if let Some(deadline) = deadline {
            self.timeout_order.insert((deadline, id));
        }
        self.pending_timeouts
            .insert(id, PendingTimeout { deadline, planned });
        id
    }

    fn value(&mut self, kind: u8, live: f64) -> f64 {
        if !self.journaling() {
            return live;
        }
        let wanted = match kind {
            0 => JournalEntry::Clock { value: live },
            1 => JournalEntry::Monotonic {
                value: live.max(self.monotonic_floor),
            },
            _ => JournalEntry::Random { value: live },
        };
        match self.expect(wanted, 0) {
            Expectation::Replayed(JournalEntry::Monotonic { value })
            | Expectation::Live(JournalEntry::Monotonic { value }) => {
                self.monotonic_floor = value;
                value
            }
            Expectation::Replayed(
                JournalEntry::Clock { value } | JournalEntry::Random { value },
            ) => value,
            _ => live,
        }
    }

    pub(crate) fn bind_tool(&mut self, id: u64, call: CallId) {
        if let Some(tool) = self.pending_tools.get_mut(&id) {
            tool.call = Some(call);
        }
    }

    pub(crate) fn settle_later(&mut self, id: u64, call: CallId, host: bool) {
        self.settles.insert(id, (call, host));
    }

    pub(crate) fn resolve_tool(
        &mut self,
        id: u64,
        encoded: &str,
        success: bool,
    ) -> Result<PendingTool, String> {
        let Some(tool) = self.pending_tools.remove(&id) else {
            return Err(format!(
                "embedded Code Mode received a result for unknown tool call {id}"
            ));
        };
        if self.journal.is_some() {
            self.record(
                JournalEntry::Result {
                    id,
                    encoded: encoded.to_owned(),
                    success,
                },
                encoded.len(),
            );
        }
        Ok(tool)
    }

    pub(crate) fn awaits_tools(&self) -> bool {
        !self.pending_tools.is_empty()
    }

    pub(crate) fn fire_timeout(&mut self, id: u64) -> bool {
        let Some(timeout) = self.pending_timeouts.remove(&id) else {
            return false;
        };
        if let Some(deadline) = timeout.deadline {
            self.timeout_order.remove(&(deadline, id));
        }
        self.record(JournalEntry::Timer { id }, 0);
        true
    }

    pub(crate) fn next_timeout_wait(&self) -> Option<Duration> {
        let now = nanocode_platform::now();
        self.timeout_order
            .first()
            .map(|(deadline, _)| deadline.saturating_duration_since(now))
    }

    pub(crate) fn next_due_timeout(&self, at: Instant) -> Option<u64> {
        self.timeout_order
            .first()
            .filter(|(deadline, _)| *deadline <= at)
            .map(|(_, id)| *id)
    }

    pub(crate) fn send_terminal(&mut self, error: Option<String>) -> Result<(), String> {
        let cell_id = self.execution_id;
        let stored = self.take_written();
        let event = match error {
            None => RuntimeEvent::Done { cell_id, stored },
            Some(message) => RuntimeEvent::Error {
                cell_id,
                message,
                stored,
            },
        };
        self.send(event);
        Ok(())
    }

    pub(crate) fn take_written(&mut self) -> HashMap<String, Arc<RawValue>> {
        std::mem::take(&mut self.written)
    }

    pub(crate) fn send_waiting(&mut self) {
        if self.journal.is_some() {
            self.send(RuntimeEvent::Waiting {
                cell_id: self.execution_id,
            });
        }
    }

    pub(crate) fn send_checkpoint(&mut self) {
        if self.replay.is_none()
            && self
                .journal
                .as_ref()
                .is_some_and(JournalWriter::unpublished)
        {
            self.send(RuntimeEvent::Waiting {
                cell_id: self.execution_id,
            });
        }
    }
}

struct PendingTimeout {
    deadline: Option<Instant>,
    planned: Option<(u64, u64)>,
}

const DATA_SCHEME: &str = "data:";
const BASE64_MARK: &str = ";base64,";
const MEDIA_NAME_BYTES: usize = 127;

fn media_type(text: &str) -> bool {
    let name = |part: &str| {
        !part.is_empty()
            && part.len() <= MEDIA_NAME_BYTES
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    };
    text.split_once('/')
        .is_some_and(|(kind, subtype)| name(kind) && name(subtype))
}

fn without_data_urls(text: String) -> String {
    let mut out = String::new();
    let mut from = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find(DATA_SCHEME) {
        let media = search + found + DATA_SCHEME.len();
        let window_end = text.floor_char_boundary(
            (media + MEDIA_NAME_BYTES + 1 + MEDIA_NAME_BYTES + BASE64_MARK.len()).min(text.len()),
        );
        let window = &text[media..window_end];
        let Some(mark) = window
            .find(BASE64_MARK)
            .filter(|mark| media_type(&window[..*mark]))
        else {
            search = media;
            continue;
        };
        let kind = window[..mark].to_ascii_lowercase();
        let start = media + mark + BASE64_MARK.len();
        let length = text.as_bytes()[start..]
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
            })
            .count();
        let advice = if kind.starts_with("image/") {
            "pass the value to image() to see it"
        } else if kind.starts_with("audio/") {
            "pass the value to audio() to hear it"
        } else {
            "write it to a file to use it"
        };
        let note = format!("[{length} base64 characters not printed as text; {advice}]");
        if length > note.len() {
            out.push_str(&text[from..start]);
            out.push_str(&note);
            from = start + length;
        }
        search = start + length;
    }
    if from == 0 {
        return text;
    }
    out.push_str(&text[from..]);
    out
}

pub(crate) fn text(call: &HostCall<'_>, index: usize) -> Result<String, Throw> {
    call.arg(index)
        .as_str()
        .map(Cow::into_owned)
        .ok_or_else(|| Throw::type_error(format!("argument {index} must be a string")))
}

fn wall_since(at_ms: u64) -> Duration {
    nanocode_platform::UNIX_EPOCH
        .checked_add(Duration::from_millis(at_ms))
        .and_then(|at| nanocode_platform::system_time().duration_since(at).ok())
        .unwrap_or_default()
}

fn wall_ms() -> u64 {
    nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn divergence(position: usize, found: Option<&JournalEntry>, wanted: &JournalEntry) -> String {
    match found {
        Some(found) => format!(
            "at journal entry {position} the script reached {} where the journal recorded {}",
            wanted.describe(),
            found.describe()
        ),
        None => format!(
            "the script reached {} past the journal's end",
            wanted.describe()
        ),
    }
}

struct ToolMeta {
    tool_name: String,
    is_function: bool,
    raw_index: usize,
    input_schema: OnceLock<Option<Box<crate::schema::CompiledSchema>>>,
    output_schema: OnceLock<Option<Box<crate::schema::CompiledSchema>>>,
}

impl ToolMeta {
    #[inline]
    fn schema(&self, tools: &[Arc<Value>]) -> Option<&crate::schema::CompiledSchema> {
        if !self.is_function {
            return None;
        }
        self.input_schema
            .get_or_init(|| {
                tools
                    .get(self.raw_index)
                    .and_then(|tool| tool.get("input_schema"))
                    .and_then(crate::schema::CompiledSchema::compile)
                    .map(Box::new)
            })
            .as_deref()
    }

    #[inline]
    fn output_schema(&self, tools: &[Arc<Value>]) -> Option<&crate::schema::CompiledSchema> {
        self.output_schema
            .get_or_init(|| {
                tools
                    .get(self.raw_index)
                    .and_then(|tool| tool.get("output_schema"))
                    .and_then(crate::schema::CompiledSchema::compile)
                    .map(Box::new)
            })
            .as_deref()
    }
}

fn split_mcp_deferred(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let sep = rest.find("__")?;
    if sep == 0 {
        return None;
    }
    let split = 5 + sep + 2;
    (split < name.len()).then_some((&name[..split], &name[split..]))
}

pub struct CellTools {
    definitions: OnceLock<String>,
    tools: Arc<[Arc<Value>]>,
    by_name: HashMap<String, ToolMeta>,
    mcp_callers: HashMap<String, String>,
}

const DESCRIPTION_FIELD: &str = "description";
const SCHEMA_FIELDS: [&str; 2] = ["input_schema", "output_schema"];

impl CellTools {
    pub fn encode(tools: &[Value]) -> Result<Self, String> {
        Self::shared(tools.iter().cloned().map(Arc::new).collect())
    }

    pub fn shared(tools: Arc<[Arc<Value>]>) -> Result<Self, String> {
        let mut by_name = HashMap::with_capacity(tools.len());
        let mut mcp_callers = HashMap::new();
        for (raw_index, tool) in tools.iter().enumerate() {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let tool_name = tool
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_owned();
            let is_function = tool.get("kind").and_then(Value::as_str) == Some("function");
            if let Some(prefix) = name.strip_suffix("call_tool")
                && prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && prefix.len() > 7
            {
                mcp_callers.insert(prefix.to_owned(), tool_name.clone());
            }
            by_name.insert(
                name.to_owned(),
                ToolMeta {
                    tool_name,
                    is_function,
                    raw_index,
                    input_schema: OnceLock::new(),
                    output_schema: OnceLock::new(),
                },
            );
        }
        Ok(Self {
            definitions: OnceLock::new(),
            tools,
            by_name,
            mcp_callers,
        })
    }

    pub(crate) fn schema_for(&self, name: &str) -> Option<(&crate::schema::CompiledSchema, bool)> {
        let meta = self.by_name.get(name)?;
        let schema = meta.schema(&self.tools)?;
        Some((schema, meta.is_function))
    }

    pub(crate) fn output_schema_for(&self, name: &str) -> Option<&crate::schema::CompiledSchema> {
        let meta = self.by_name.get(name)?;
        meta.output_schema(&self.tools)
    }

    fn definitions(&self) -> Result<&str, String> {
        if let Some(defs) = self.definitions.get() {
            return Ok(defs.as_str());
        }
        struct Definition<'a>(&'a Value);

        impl Serialize for Definition<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self.0 {
                    Value::Object(fields) => {
                        serializer.collect_map(fields.iter().filter(|(key, _)| {
                            *key != DESCRIPTION_FIELD && !SCHEMA_FIELDS.contains(&key.as_str())
                        }))
                    }
                    other => other.serialize(serializer),
                }
            }
        }

        let definitions = serde_json::to_string(
            &self
                .tools
                .iter()
                .map(|tool| Definition(tool))
                .collect::<Vec<_>>(),
        )
        .map_err(|error| format!("failed to encode Code Mode tool metadata: {error}"))?;
        Ok(self.definitions.get_or_init(|| definitions).as_str())
    }

    fn descriptions(&self) -> Result<String, String> {
        serde_json::to_string(
            &self
                .tools
                .iter()
                .map(|tool| tool.get(DESCRIPTION_FIELD).unwrap_or(&Value::Null))
                .collect::<Vec<_>>(),
        )
        .map_err(|error| format!("failed to encode Code Mode tool descriptions: {error}"))
    }

    fn schemas(&self) -> Result<String, String> {
        serde_json::to_string(
            &self
                .tools
                .iter()
                .map(|tool| SCHEMA_FIELDS.map(|field| tool.get(field).unwrap_or(&Value::Null)))
                .collect::<Vec<_>>(),
        )
        .map_err(|error| format!("failed to encode Code Mode tool schemas: {error}"))
    }
}

fn normalize_delay_ms(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else {
        value.trunc() as u64
    }
}

enum SinkFrame {
    Array(Vec<Value>),
    Object(serde_json::Map<String, Value>, Option<String>),
}

struct ValueSink {
    stack: Vec<SinkFrame>,
    root: Option<Value>,
    weight: usize,
}

impl ValueSink {
    fn new() -> Self {
        Self {
            stack: Vec::with_capacity(8),
            root: None,
            weight: 0,
        }
    }

    #[inline]
    fn push_val(&mut self, v: Value) {
        match self.stack.last_mut() {
            Some(SinkFrame::Array(arr)) => arr.push(v),
            Some(SinkFrame::Object(map, key)) => {
                if let Some(k) = key.take() {
                    map.insert(k, v);
                }
            }
            None => self.root = Some(v),
        }
    }

    #[inline]
    fn decode_latin1(bytes: &[u8]) -> String {
        if let Ok(s) = std::str::from_utf8(bytes)
            && bytes.is_ascii()
        {
            s.to_owned()
        } else {
            let mut s = String::with_capacity(bytes.len() * 2);
            for &b in bytes {
                s.push(b as char);
            }
            s
        }
    }

    fn decode_utf16(bytes: &[u8]) -> String {
        let units = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]));
        char::decode_utf16(units)
            .map(|r| r.unwrap_or('�'))
            .collect()
    }
}

impl JsonSink for ValueSink {
    #[inline]
    fn null(&mut self) {
        self.weight += 4;
        self.push_val(Value::Null);
    }

    #[inline]
    fn bool(&mut self, v: bool) {
        self.weight += if v { 4 } else { 5 };
        self.push_val(Value::Bool(v));
    }

    #[inline]
    fn int(&mut self, v: i32) {
        self.weight += 6;
        self.push_val(Value::Number(v.into()));
    }

    #[inline]
    fn float(&mut self, v: f64) {
        self.weight += 12;
        let val = serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number);
        self.push_val(val);
    }

    #[inline]
    fn str_latin1(&mut self, bytes: &[u8]) {
        self.weight += bytes.len() + 2;
        self.push_val(Value::String(Self::decode_latin1(bytes)));
    }

    #[inline]
    fn str_utf8(&mut self, s: &str) {
        self.weight += s.len() + 2;
        self.push_val(Value::String(s.to_owned()));
    }

    #[inline]
    fn str_utf16(&mut self, bytes: &[u8]) {
        self.weight += bytes.len() + 2;
        self.push_val(Value::String(Self::decode_utf16(bytes)));
    }

    #[inline]
    fn start_array(&mut self, len_hint: usize) {
        self.weight += 2;
        self.stack
            .push(SinkFrame::Array(Vec::with_capacity(len_hint)));
    }

    #[inline]
    fn end_array(&mut self) {
        if let Some(SinkFrame::Array(arr)) = self.stack.pop() {
            self.push_val(Value::Array(arr));
        }
    }

    #[inline]
    fn start_object(&mut self, len_hint: usize) {
        self.weight += 2;
        self.stack.push(SinkFrame::Object(
            serde_json::Map::with_capacity(len_hint),
            None,
        ));
    }

    #[inline]
    fn key_latin1(&mut self, bytes: &[u8]) {
        self.weight += bytes.len() + 3;
        if let Some(SinkFrame::Object(_, key)) = self.stack.last_mut() {
            *key = Some(Self::decode_latin1(bytes));
        }
    }

    #[inline]
    fn key_utf16(&mut self, bytes: &[u8]) {
        self.weight += bytes.len() + 3;
        if let Some(SinkFrame::Object(_, key)) = self.stack.last_mut() {
            *key = Some(Self::decode_utf16(bytes));
        }
    }

    #[inline]
    fn end_object(&mut self) {
        if let Some(SinkFrame::Object(map, _)) = self.stack.pop() {
            self.push_val(Value::Object(map));
        }
    }
}

/// Returns Ok(None) when the caller should fall back to JS JSON.stringify (slow path).
fn decode_tool_arg(
    arg: ValueRef<'_>,
    preencoded: bool,
) -> Result<Option<(Option<Value>, usize)>, Throw> {
    if arg.is_undefined() {
        return Ok(Some((None, 4)));
    }
    if preencoded {
        let json = arg
            .as_str()
            .ok_or_else(|| Throw::type_error("argument 1 must be a string".to_owned()))?;
        let val: Value = serde_json::from_str(&json)
            .map_err(|error| Throw::type_error(format!("invalid tool input: {error}")))?;
        return Ok(Some((Some(val), json.len())));
    }
    let mut sink = ValueSink::new();
    match arg.visit_json(&mut sink) {
        Ok(true) => Ok(Some((Some(sink.root.unwrap_or(Value::Null)), sink.weight))),
        Ok(false) => Err(Throw::type_error("argument 1 must be a string".to_owned())),
        Err(StringifyError::BigInt) => Err(Throw::type_error(
            "Do not know how to serialize a BigInt".to_owned(),
        )),
        Err(StringifyError::Circular) => Err(Throw::type_error(
            "Converting circular structure to JSON".to_owned(),
        )),
        Err(StringifyError::Slow) => Ok(None),
        Err(StringifyError::StackOverflow) => Err(Throw::range_error(
            "Maximum call stack size exceeded".to_owned(),
        )),
        Err(StringifyError::Heap(_)) => Err(Throw::error("out of memory".to_owned())),
    }
}
