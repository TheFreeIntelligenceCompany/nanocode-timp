use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, CodeModeExecutors, HarnessFamily, HostFuture, ModelSelection, Nanocode,
    PromptRequest, Tools,
    backend::Prompt,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    durability::{SessionRecord, SessionStore},
    session_host::{
        Delivery, Driven, InboxHost, LoggedEvent, Next, PassEnd, Submission, Submitted, TurnInbox,
        TurnLog, TurnState,
    },
};
use nanocode_code_mode::code_mode::{CellJournals, LocalCells};
use nanocode_gatelog::{GateStore, MemoryGates, SqlGates};
use nanocode_gates::cells::GateCells;
use serde_json::{Map, Value, json};

use crate::{
    executor::{Clock, Executor, Task},
    memory,
    rng::Rng,
    writeset::Lite,
};

mod bounded;
mod meter;

use bounded::Bounded;
use meter::{GateMeter, Reads};

const TOOL: &str = "lookup";
const EXECUTOR: &str = "local";
const CELL_CALLS: u64 = 3;
const STORED_BYTES: Range<u64> = 256..4_097;
const SOURCE_BYTES: Range<u64> = 128..1_025;
const TEXT_BYTES: Range<u64> = 128..1_025;
const ROWS_READ: u64 = 1;
const SLOTS_READ: u64 = 1;
const CELL_WRITES: u64 = 2;
const FIRST_TURN_READS: u64 = ROWS_READ + SLOTS_READ + CELL_WRITES;

#[derive(Clone, Copy, Debug)]
enum Media {
    Memory,
    Sqlite,
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    media: Media,
    turns: u64,
    keys: u64,
    per_cell: u64,
}

const SHAPES: [Shape; 4] = [
    Shape {
        media: Media::Memory,
        turns: 12,
        keys: 20,
        per_cell: 1,
    },
    Shape {
        media: Media::Memory,
        turns: 48,
        keys: 20,
        per_cell: 1,
    },
    Shape {
        media: Media::Sqlite,
        turns: 12,
        keys: 20,
        per_cell: 1,
    },
    Shape {
        media: Media::Sqlite,
        turns: 12,
        keys: 150,
        per_cell: 13,
    },
];

#[derive(Clone, Copy)]
struct Sizes {
    stored: u64,
    source: u64,
    text: u64,
}

struct Wire {
    sizes: Sizes,
    keys: u64,
    per_cell: u64,
    turn: AtomicU64,
    round: AtomicU64,
    calls: AtomicU64,
}

impl Wire {
    fn code(&self, at: u64) -> String {
        let sizes = self.sizes;
        let (keys, per) = (self.keys, self.per_cell);
        format!(
            "const big = '{}'; for (let j = 0; j < {CELL_CALLS}; j++) await tools.{TOOL}({{ key: 'k' + j }}); \
             for (let k = 0; k < {per}; k++) store('s' + (({at} * {per} + k) % {keys}), 'x'.repeat({}) + {at}); \
             text('r'.repeat({}) + big.length)",
            "L".repeat(usize::try_from(sizes.source).expect("a source length fits")),
            sizes.stored,
            sizes.text
        )
    }

    fn begin(&self, at: u64) {
        self.turn.store(at, Ordering::Release);
        self.round.store(0, Ordering::Release);
        self.calls.store(0, Ordering::Release);
    }

    fn ran(&self) -> bool {
        self.round.load(Ordering::Acquire) >= 2
            && self.calls.load(Ordering::Acquire) == CELL_CALLS
    }
}

struct Wired(Arc<Wire>);

impl HttpTransport for Wired {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let at = self.0.turn.load(Ordering::Acquire);
            let answered = request
                .body
                .contains(&format!("\"tool_use_id\":\"toolu_gatecells{at}r"));
            drop(request);
            let round = self.0.round.fetch_add(1, Ordering::AcqRel);
            let id = format!("gatecells{at}r{round}");
            let (block, delta, stop) = if answered {
                (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": "ok"}),
                    "end_turn",
                )
            } else {
                (
                    json!({"type": "tool_use", "id": format!("toolu_{id}"), "name": "exec", "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": json!({"code": self.0.code(at)}).to_string()}),
                    "tool_use",
                )
            };
            let sse = crate::server::events_after(
                memory::CLAUDE_MODEL,
                &id,
                (&block, Some(delta)),
                stop,
                1,
            );
            Ok(memory::sse_response(sse))
        })
    }
}

struct Quiet;

impl InboxHost for Quiet {
    fn publish(&self, _events: Vec<LoggedEvent>) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn next<'a>(
        &'a self,
        _request_id: &'a str,
        _end: PassEnd,
        _delivery: &'a Delivery,
    ) -> HostFuture<'a, Next> {
        Box::pin(async { Next::Done })
    }
}

struct Lookup(Arc<Wire>);

impl nanocode::FunctionHandler for Lookup {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        self.0.calls.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move { Ok(json!({"key": input.get("key"), "value": 1})) })
    }
}

async fn runtime(
    wire: &Arc<Wire>,
    store: SessionStore,
    journals: CellJournals,
) -> Result<Nanocode, String> {
    let executors = CodeModeExecutors::new();
    executors.insert(EXECUTOR, Arc::new(LocalCells::new().journals(journals)));
    executors.set_default(Some(Arc::from(EXECUTOR)));
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Look up a key.",
            json!({"type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]}),
            Arc::new(Lookup(Arc::clone(wire))),
        ))
        .code_mode_host(executors)
        .build()
        .map_err(|error| format!("the cell tools build: {error}"))?;
    let client = ClaudeClient::messages_api(
        memory::BASE_URL,
        "sk-sim",
        memory::CONNECT_TIMEOUT,
        memory::IDLE_TIMEOUT,
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(Wired(Arc::clone(wire)));
    Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .workspace(std::env::temp_dir())
        .durability(store)
        .claude(nanocode::ClaudeHarness::new(client))
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

type Opened = (SessionStore, Arc<nanocode_agent::GateLog>, CellJournals);

async fn process(gates: &Arc<dyn GateStore + Send + Sync>) -> Result<Opened, String> {
    let (store, logs) = nanocode_agent_host::gate_sessions(
        Arc::clone(gates),
        Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
            TOOL.to_owned(),
        ])),
    );
    let store = nanocode::session_store(store).map_err(|error| error.to_string())?;
    let log = nanocode_agent::GateLog::open(logs.facts().log(memory::SESSION), memory::SESSION)
        .await
        .map_err(|error| format!("the gate log does not open: {error}"))?
        .with_cells(GateCells::new_sync(Arc::clone(gates)));
    let journals = log
        .journals()
        .ok_or("a gate log with cells keeps no cell journals")?;
    Ok((store, Arc::new(log), journals))
}

async fn queued(log: &nanocode_agent::GateLog, at: u64) -> Result<String, String> {
    let request = format!("turn-{at}");
    let submission = Submission {
        request_id: request.clone(),
        prompt: Prompt::new(format!("turn {at}: run a cell")),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({ "seq": at }))
            .map_err(|error| error.to_string())?,
    };
    match log.submit(&submission).await {
        Ok(Submitted::Accepted { .. }) => Ok(request),
        answer => Err(format!("turn {at} submits as {answer:?}")),
    }
}

async fn cell_turn(
    log: &nanocode_agent::GateLog,
    agent: &nanocode::Agent,
    wire: &Wire,
    at: u64,
) -> Result<(), String> {
    let request = queued(log, at).await?;
    match log.start(&request).await {
        Ok(Some(_)) => {}
        answer => return Err(format!("turn {at} starts as {answer:?}")),
    }
    wire.begin(at);
    agent
        .prompt(PromptRequest::new(format!("turn {at}: run a cell")).request_id(request.clone()))
        .await
        .map_err(|error| format!("turn {at}: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn {at} result: {error}"))?;
    if !wire.ran() {
        return Err(format!("turn {at} ran no cell"));
    }
    let result = Map::from_iter([("text".to_owned(), Value::String(format!("answer {at}")))]);
    match log.finish(&request, TurnState::Completed, &result).await {
        Ok(Some(_)) => Ok(()),
        answer => Err(format!("turn {at} finishes as {answer:?}")),
    }
}

enum Counter {
    Memory(Arc<GateMeter>),
    Sqlite(Arc<Bounded>),
}

impl Counter {
    fn reads(&self) -> Reads {
        match self {
            Self::Memory(meter) => meter.reads(),
            Self::Sqlite(host) => host.reads(),
        }
    }
}

async fn gates(media: Media) -> Result<(Arc<dyn GateStore + Send + Sync>, Counter), String> {
    Ok(match media {
        Media::Memory => {
            let meter = Arc::new(GateMeter::new(Arc::new(MemoryGates::new())));
            (
                Arc::clone(&meter) as Arc<dyn GateStore + Send + Sync>,
                Counter::Memory(meter),
            )
        }
        Media::Sqlite => {
            let host = Arc::new(Bounded::new(Lite::open()?));
            let gates = SqlGates::sole(Arc::clone(&host))
                .await
                .map_err(|error| format!("open the SQLite gate log: {error}"))?;
            (Arc::new(gates), Counter::Sqlite(host))
        }
    })
}

async fn first_turn(seed: u64, shape: Shape) -> Result<Reads, String> {
    let mut rng = Rng::derive(seed, "gate-cells");
    let wire = Arc::new(Wire {
        sizes: Sizes {
            stored: rng.range(STORED_BYTES.start, STORED_BYTES.end),
            source: rng.range(SOURCE_BYTES.start, SOURCE_BYTES.end),
            text: rng.range(TEXT_BYTES.start, TEXT_BYTES.end),
        },
        keys: shape.keys,
        per_cell: shape.per_cell,
        turn: AtomicU64::new(0),
        round: AtomicU64::new(0),
        calls: AtomicU64::new(0),
    });
    let (gates, counter) = gates(shape.media).await?;
    {
        let (store, log, journals) = process(&gates).await?;
        let runtime = runtime(&wire, store, journals).await?;
        let agent = memory::claude_spawn(&runtime, true).await?;
        for at in 0..shape.turns {
            cell_turn(&log, &agent, &wire, at).await?;
        }
        memory::close(Some(agent)).await;
        drop(runtime.shutdown().await);
    }
    let (store, log, journals) = process(&gates).await?;
    let runtime = runtime(&wire, store.clone(), journals).await?;
    let record = SessionRecord::root(
        memory::SESSION,
        ModelSelection::new(HarnessFamily::Claude, memory::CLAUDE_MODEL),
        None,
    );
    let (inbox, mut pump) = TurnInbox::open(
        (*runtime).clone(),
        &store,
        record,
        Arc::clone(&log),
        Arc::new(Quiet),
        Duration::ZERO,
    )
    .await
    .map_err(|error| format!("the inbox does not open: {error}"))?;
    let request = queued(&log, shape.turns).await?;
    wire.begin(shape.turns);
    let before = counter.reads();
    let driven = crate::inboxstress::pumped(&mut pump, inbox.drive(Some(&request)))
        .await
        .map_err(|error| format!("the first turn after a reopen: {error}"))?;
    let first = counter.reads().since(before);
    drop(inbox);
    drop(pump);
    drop(runtime.shutdown().await);
    if !matches!(driven, Driven::Finished(_)) || !wire.ran() {
        return Err(format!("the first turn after a reopen ran as {driven:?}"));
    }
    Ok(first)
}

fn executed<T>(
    seed: u64,
    clock: &Arc<Clock>,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let done = std::cell::RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, "gate-cells run"));
    let task: Task<'_> = Box::pin(async {
        done.replace(Some(work.await));
    });
    match executor.run(vec![task], None) {
        crate::executor::Ended::Finished => done
            .into_inner()
            .unwrap_or_else(|| Err("the run answered nothing".to_owned())),
        ended => Err(format!("the run ended {ended:?}")),
    }
}

pub(crate) fn check(seed: u64) -> Result<u64, String> {
    let mut wrong = Vec::new();
    let mut turns = 0;
    for shape in SHAPES {
        let clock = Clock::new();
        crate::host::enter(seed, &clock);
        let label = format!(
            "gate_cells {:?} turns={} keys={}",
            shape.media, shape.turns, shape.keys
        );
        match executed(seed, &clock, first_turn(seed, shape)) {
            Ok(first) if first.calls == FIRST_TURN_READS => turns += shape.turns + 1,
            Ok(first) => wrong.push(format!(
                "{label}: the first turn after a reopen made {} store reads ({} bytes), not {FIRST_TURN_READS}",
                first.calls, first.bytes
            )),
            Err(error) => wrong.push(format!("{label}: {error}")),
        }
    }
    if wrong.is_empty() {
        Ok(turns)
    } else {
        Err(wrong.join("; "))
    }
}
