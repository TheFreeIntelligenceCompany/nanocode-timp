use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    future::Future,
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
        durability::{ClaudeExtract, ClaudeFold},
        transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    },
    durability::DurableSession,
    session_host::{Submission, Submitted, TurnLog, TurnState},
};
use nanocode_bytes::Bytes;
use nanocode_durability_core::{DurableFold, StoreError, StoreFuture, fold_facts};
use nanocode_gatelog::{
    AtRisk, Block, ChunkKey, ChunkSink, Codec, Content, ENTRY_HEADER_MAX, Encoded, Entry,
    GATE_ENVELOPE_MAX, GateError, GateStore, Hash, Head, LiveSink, MemoryGates, Session,
    ThinkingRetention, Tip,
};
use nanocode_gates::{
    GateConfig, GateEffects, GateFacts, GateRoots, GateStateStore, GateTask, Policy, Tools,
    UNKNOWN_OUTCOME, Window, Workspace,
};
use nanocode_sync::Atom;
use nanocode_tool_host::effects::{EffectClass, EffectGate, Recovered};
use nanocode_tool_host::embedded::HostFuture;
use nanocode_workspace_fs::{
    Batch, Blob, Caps, Digest, Failure, Manifest, MemStore, Op, PARENT_MODE, Store,
};
use serde_json::{Value, json};

use super::{Invariant, Run, workload::Workload};
use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
};

pub const COVERAGE: &[&str] = &[
    "workspace_crash_before_gate",
    "workspace_crash_after_gate",
    "workspace_reference_reopened",
    "workspace_edited_read",
    "workspace_out_of_band",
    "workspace_blob_missing",
    "workspace_blob_rotten",
    "workspace_read_rerun",
    "workspace_edit_recovered",
    "workspace_blob_collected",
    "workspace_root_released",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ViewInline,
    ViewCurrent,
    ViewUnverified,
    RootsIgnored,
    RootsKept,
}

pub const ALL: [Mutation; 5] = [
    Mutation::ViewInline,
    Mutation::ViewCurrent,
    Mutation::ViewUnverified,
    Mutation::RootsIgnored,
    Mutation::RootsKept,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        self.gates().name()
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ViewInline => Invariant::D6,
            Self::ViewCurrent | Self::ViewUnverified | Self::RootsIgnored => Invariant::D5,
            Self::RootsKept => Invariant::D8,
        }
    }

    const fn gates(self) -> nanocode_gates::sim::Mutation {
        match self {
            Self::ViewInline => nanocode_gates::sim::Mutation::ViewInline,
            Self::ViewCurrent => nanocode_gates::sim::Mutation::ViewCurrent,
            Self::ViewUnverified => nanocode_gates::sim::Mutation::ViewUnverified,
            Self::RootsIgnored => nanocode_gates::sim::Mutation::RootsIgnored,
            Self::RootsKept => nanocode_gates::sim::Mutation::RootsKept,
        }
    }
}

const SCOPE: &str = "write-set-runtime-workspace";
const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000005a7e57";
const WORKSPACE: &str = "write-set-workspace";
const MODEL: &str = "claude-haiku-5-5";
const READ: &str = "read";
const EDIT: &str = "edit";
const TOOLS: [&str; 2] = [READ, EDIT];
const DONE: &str = "done";
const DIRECTORY: &str = "src";
const FILE_MODE: u32 = 0o644;
const TURNS: (u64, u64) = (2, 5);
const ROUNDS: u64 = 3;
const LINES: (u64, u64) = (1, 400);
const LEANS: u64 = 4;
const NUMBERED: char = '\t';
const LINE: char = '\n';
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const EPOCH_LIMIT: Duration = Duration::from_secs(600);
const UNBOUNDED: Caps = Caps {
    file_bytes: u64::MAX,
    workspace_bytes: u64::MAX,
    paths: usize::MAX,
    ops: usize::MAX,
    path_bytes: usize::MAX,
};

type Bodies = Vec<(u64, u64, String)>;

#[derive(Clone, Debug)]
enum Step {
    Read { path: String },
    Edit { path: String, text: String },
}

impl Step {
    const fn tool(&self) -> &'static str {
        match self {
            Self::Read { .. } => READ,
            Self::Edit { .. } => EDIT,
        }
    }

    fn path(&self) -> &str {
        match self {
            Self::Read { path } | Self::Edit { path, .. } => path,
        }
    }
}

struct Files {
    store: MemStore,
    manifest: Atom<Manifest>,
    roots: GateRoots,
    gates: Arc<MemoryGates>,
    collected: AtomicU64,
    marked: AtomicU64,
}

impl Files {
    fn new(base: &BTreeMap<String, String>, gates: &Arc<MemoryGates>) -> Result<Arc<Self>, String> {
        let files = Arc::new(Self {
            store: MemStore::collected(),
            manifest: Atom::new(Manifest::default()),
            roots: GateRoots::new(Arc::clone(gates) as Arc<dyn GateStore + Send + Sync>),
            gates: Arc::clone(gates),
            collected: AtomicU64::new(0),
            marked: AtomicU64::new(0),
        });
        let mut ops = vec![Op::Mkdir {
            path: DIRECTORY.to_owned(),
            mode: PARENT_MODE,
            mtime_ns: 0,
        }];
        let mut blobs = Vec::new();
        for (path, text) in base {
            let (blob, op) = put(path, text);
            ops.push(op);
            blobs.push(blob);
        }
        nanocode_sync::block_on(files.change(blobs, &ops))?;
        Ok(files)
    }

    async fn change(&self, blobs: Vec<Blob>, ops: &[Op]) -> Result<(), String> {
        let manifest = self.manifest.read(Clone::clone);
        let change = manifest
            .apply(manifest.version(), ops, &UNBOUNDED)
            .map_err(|refusal| format!("change the workspace: {refusal}"))?;
        let batch = Batch::new(change, |digest| {
            blobs.iter().find(|blob| blob.digest() == digest).cloned()
        })
        .map_err(|digest| format!("the workspace change lacks blob {}", digest.hex()))?;
        self.commit(WORKSPACE, &batch)
            .await
            .map_err(|failure| format!("commit to the workspace: {failure}"))?;
        let held = self
            .store
            .load(WORKSPACE)
            .await
            .map_err(|failure| format!("load the workspace: {failure}"))?;
        self.manifest.set(held);
        Ok(())
    }

    async fn collect(&self) -> Result<(), String> {
        let before = self.gates.reads().gate_bytes;
        let collected = self
            .store
            .collect(&self.roots)
            .await
            .map_err(|failure| format!("collect the workspace's blobs: {failure}"))?;
        self.collected
            .fetch_add(collected as u64, Ordering::AcqRel);
        self.marked
            .fetch_add(self.gates.reads().gate_bytes - before, Ordering::AcqRel);
        Ok(())
    }

    fn named(&self) -> BTreeSet<Digest> {
        self.manifest.read(|manifest| {
            manifest
                .entries()
                .iter()
                .filter_map(|(_, entry)| entry.digest())
                .collect()
        })
    }

    async fn write(&self, path: &str, text: &str) -> Result<(), String> {
        let (blob, op) = put(path, text);
        self.change(vec![blob], &[op]).await
    }

    async fn read(&self, path: &str) -> Result<String, String> {
        let digest = self
            .manifest
            .read(|manifest| manifest.get(path).and_then(|entry| entry.digest()))
            .ok_or_else(|| format!("the workspace holds no file {path}"))?;
        let blob = self
            .blob(&digest)
            .await
            .map_err(|failure| format!("read {path}: {failure}"))?;
        String::from_utf8(blob.bytes().to_vec()).map_err(|error| format!("read {path}: {error}"))
    }
}

fn put(path: &str, text: &str) -> (Blob, Op) {
    let blob = Blob::new(Bytes::from(text.as_bytes().to_vec()));
    let op = Op::Put {
        path: path.to_owned(),
        digest: *blob.digest(),
        size: blob.bytes().len() as u64,
        mode: FILE_MODE,
        mtime_ns: 0,
    };
    (blob, op)
}

impl Store for Files {
    fn load<'a>(&'a self, workspace: &'a str) -> StoreFuture<'a, Result<Manifest, Failure>> {
        self.store.load(workspace)
    }

    fn commit<'a>(
        &'a self,
        workspace: &'a str,
        batch: &'a Batch,
    ) -> StoreFuture<'a, Result<u64, Failure>> {
        self.store.commit(workspace, batch)
    }

    fn blob<'a>(&'a self, digest: &'a Digest) -> StoreFuture<'a, Result<Blob, Failure>> {
        self.store.blob(digest)
    }
}

impl Workspace for Files {
    fn manifest(&self) -> Manifest {
        self.manifest.read(Clone::clone)
    }

    fn store(&self) -> &dyn Store {
        self
    }

    fn roots(&self) -> Option<&GateRoots> {
        Some(&self.roots)
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    Missing,
    Rotten,
}

struct Faulted {
    files: Arc<Files>,
    digest: Digest,
    fault: Fault,
}

impl Store for Faulted {
    fn load<'a>(&'a self, workspace: &'a str) -> StoreFuture<'a, Result<Manifest, Failure>> {
        self.files.load(workspace)
    }

    fn commit<'a>(
        &'a self,
        workspace: &'a str,
        batch: &'a Batch,
    ) -> StoreFuture<'a, Result<u64, Failure>> {
        self.files.commit(workspace, batch)
    }

    fn blob<'a>(&'a self, digest: &'a Digest) -> StoreFuture<'a, Result<Blob, Failure>> {
        if *digest != self.digest {
            return self.files.blob(digest);
        }
        Box::pin(async move {
            match self.fault {
                Fault::Missing => Err(Failure::Missing(*digest)),
                Fault::Rotten => self
                    .files
                    .store
                    .blob(digest)
                    .await
                    .map(|blob| Blob::new(Bytes::from(blob.bytes().to_ascii_uppercase()))),
            }
        })
    }
}

impl Workspace for Faulted {
    fn manifest(&self) -> Manifest {
        self.files.manifest.read(Clone::clone)
    }

    fn store(&self) -> &dyn Store {
        self
    }
}

struct Plan {
    steps: Vec<Vec<Step>>,
    base: BTreeMap<String, String>,
}

impl Plan {
    fn draw(run: &mut Run) -> Self {
        let turns = run.rng.range(TURNS.0, TURNS.1);
        let edits = run.rng.below(2) == 0;
        let kinds: Vec<Vec<bool>> = (0..turns)
            .map(|_| {
                let rounds = run.rng.below(ROUNDS + 1);
                (0..rounds)
                    .map(|_| edits && run.rng.below(LEANS) == 0)
                    .collect()
            })
            .collect();
        let order: Vec<(u64, u64, bool)> = kinds
            .iter()
            .enumerate()
            .flat_map(|(turn, rounds)| {
                rounds
                    .iter()
                    .enumerate()
                    .map(move |(round, edit)| (turn as u64, round as u64, *edit))
            })
            .collect();
        let mut base = BTreeMap::new();
        let mut steps: Vec<Vec<Step>> = kinds.iter().map(|_| Vec::new()).collect();
        for (at, &(turn, round, edit)) in order.iter().enumerate() {
            let own = file(turn, round);
            let lines = run.rng.range(LINES.0, LINES.1);
            let step = if edit {
                let path = order[at..]
                    .iter()
                    .find(|(_, _, edit)| !edit)
                    .map_or(own, |&(turn, round, _)| file(turn, round));
                let text = text(&path, &format!("edit {turn}.{round}"), lines);
                Step::Edit { path, text }
            } else {
                base.insert(own.clone(), text(&own, "base", lines));
                Step::Read { path: own }
            };
            steps[turn as usize].push(step);
        }
        Self { steps, base }
    }

    fn shared(&self, gates: &Arc<MemoryGates>) -> Result<Arc<Shared>, String> {
        Ok(Arc::new(Shared {
            steps: self.steps.clone(),
            files: Files::new(&self.base, gates)?,
            turn: AtomicU64::new(0),
            bodies: Atom::new(Vec::new()),
            runs: Atom::new(BTreeMap::new()),
            published: Atom::new(BTreeSet::new()),
            receipts: Atom::new(BTreeMap::new()),
            recovered: AtomicU64::new(0),
            undispatched: AtomicU64::new(0),
        }))
    }

    fn turns(&self) -> u64 {
        self.steps.len() as u64
    }

    fn step(&self, turn: u64, round: u64) -> Option<&Step> {
        self.steps
            .get(usize::try_from(turn).ok()?)?
            .get(usize::try_from(round).ok()?)
    }

    fn edits(&self, turn: usize) -> u64 {
        self.steps[turn]
            .iter()
            .filter(|step| matches!(step, Step::Edit { .. }))
            .count() as u64
    }
}

fn file(turn: u64, round: u64) -> String {
    format!("{DIRECTORY}/{turn}_{round}.rs")
}

fn text(path: &str, what: &str, lines: u64) -> String {
    (0..lines)
        .map(|line| format!("{path} {what} line {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn numbered(file: &str) -> String {
    file.split(LINE)
        .enumerate()
        .map(|(index, line)| format!("{}{NUMBERED}{line}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

struct Shared {
    steps: Vec<Vec<Step>>,
    files: Arc<Files>,
    turn: AtomicU64,
    bodies: Atom<Bodies>,
    runs: Atom<BTreeMap<(u64, u64), u64>>,
    published: Atom<BTreeSet<u64>>,
    receipts: Atom<BTreeMap<nanocode_gatelog::Key, String>>,
    recovered: AtomicU64,
    undispatched: AtomicU64,
}

impl Shared {
    fn before(&self, turn: u64) -> u64 {
        self.steps
            .iter()
            .take(usize::try_from(turn).unwrap_or(usize::MAX))
            .map(|steps| steps.len() as u64)
            .sum()
    }

    fn step(&self, turn: u64, answered: u64) -> Option<&Step> {
        self.steps
            .get(usize::try_from(turn).ok()?)?
            .get(usize::try_from(answered).ok()?)
    }
}

fn prompt(turn: u64) -> String {
    format!("turn {turn}: work in the workspace")
}

fn request_id(turn: u64) -> String {
    format!("write-set-workspace-turn-{turn}")
}

fn results(body: &Value) -> u64 {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .count() as u64
}

struct Wire(Arc<Shared>);

impl HttpTransport for Wire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(request.body.as_bytes()).into_owned();
            let body: Value = serde_json::from_str(&text).expect("Claude sends a JSON request");
            let shared = &self.0;
            let turn = shared.turn.load(Ordering::Acquire);
            let answered = results(&body).saturating_sub(shared.before(turn));
            shared
                .bodies
                .update(|bodies| bodies.push((turn, answered, text.clone())));
            let message = format!("msg_{turn}_{answered}");
            let sse = match shared.step(turn, answered) {
                Some(step) => {
                    let input =
                        json!({"path": step.path(), "turn": turn, "round": answered}).to_string();
                    crate::server::events(
                        MODEL,
                        &message,
                        &json!({"type": "tool_use", "id": format!("toolu_{turn}_{answered}"), "name": step.tool(), "input": {}}),
                        Some(json!({"type": "input_json_delta", "partial_json": input})),
                        "tool_use",
                    )
                }
                None => crate::server::events(
                    MODEL,
                    &message,
                    &json!({"type": "text", "text": ""}),
                    Some(json!({"type": "text_delta", "text": DONE})),
                    "end_turn",
                ),
            };
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                crate::memory::event_stream(),
                Box::pin(nanocode_sync::stream::once(async { Ok(sse.into_bytes()) })),
            ))
        })
    }
}

struct Effects(Arc<Shared>);

impl Tools for Effects {
    fn effect(&self, tool: &str) -> EffectClass {
        if tool == EDIT {
            EffectClass::External
        } else {
            EffectClass::None
        }
    }

    fn reads(&self, tool: &str) -> bool {
        tool == READ
    }

    fn viewed(&self, _tool: &str, input: &[u8]) -> Option<String> {
        let input: Value = serde_json::from_slice(input).ok()?;
        input.get("path")?.as_str().map(str::to_owned)
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        key: &'a nanocode_gatelog::Key,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async move {
            let shared = &self.0;
            Ok(
                match shared.receipts.read(|receipts| receipts.get(key).cloned()) {
                    Some(text) => {
                        shared.recovered.fetch_add(1, Ordering::AcqRel);
                        Recovered::Output(nanocode::tools::ToolOutput::text(text))
                    }
                    None => {
                        shared.undispatched.fetch_add(1, Ordering::AcqRel);
                        Recovered::NotDispatched
                    }
                },
            )
        })
    }
}

#[derive(Clone, Copy)]
enum Crash {
    Never,
    Before(u64),
    After(u64),
}

struct CrashGates {
    inner: Arc<MemoryGates>,
    crash: Crash,
    appends: AtomicU64,
}

impl CrashGates {
    fn new(inner: Arc<MemoryGates>, crash: Crash) -> Arc<Self> {
        Arc::new(Self {
            inner,
            crash,
            appends: AtomicU64::new(0),
        })
    }
}

impl GateStore for CrashGates {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let op = self.appends.fetch_add(1, Ordering::AcqRel);
            match self.crash {
                Crash::Before(at) if at == op => std::future::pending().await,
                Crash::After(at) if at == op => {
                    drop(self.inner.append(session, head, gate).await);
                    std::future::pending().await
                }
                Crash::Never | Crash::Before(_) | Crash::After(_) => {
                    self.inner.append(session, head, gate).await
                }
            }
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}

fn config(
    store: Arc<dyn GateStore + Send + Sync>,
    shared: &Arc<Shared>,
    workspace: Arc<dyn Workspace>,
) -> GateConfig {
    GateConfig {
        store,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(TURNS.1),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(ClaudeExtract::new(
            TOOLS.iter().map(|&tool| tool.to_owned()).collect(),
        )),
        tools: Arc::new(Effects(Arc::clone(shared))),
        workspace: Some(workspace),
    }
}

fn definition(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object"}).into(),
        strict: None,
        defer_loading: false,
        cache_control: None,
    }
}

fn coordinates(input: &Value) -> (u64, u64) {
    let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
    (field("turn"), field("round"))
}

fn catalog(shared: &Arc<Shared>, gate: &Arc<GateEffects>) -> ClaudeTools {
    let reader = Arc::clone(shared);
    let editor = Arc::clone(shared);
    let gate = Arc::clone(gate);
    ClaudeTools::new()
        .tool_with_context(
            definition(READ, "read a workspace file"),
            move |input: Value, _invocation| {
                let shared = Arc::clone(&reader);
                async move {
                    let key = coordinates(&input);
                    let path = input
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    shared
                        .runs
                        .update(|runs| *runs.entry(key).or_default() += 1);
                    let file = shared.files.read(path).await?;
                    Ok(ClaudeToolReply::success(ToolResultContent::Text(numbered(
                        &file,
                    ))))
                }
            },
        )
        .tool_with_context(
            definition(EDIT, "write a workspace file"),
            move |input: Value, invocation| {
                let shared = Arc::clone(&editor);
                let receipt = gate.key(&invocation.call_id);
                async move {
                    let key = coordinates(&input);
                    let Some(Step::Edit { path, text }) = shared.step(key.0, key.1).cloned() else {
                        return Err(format!("no edit at {}.{}", key.0, key.1));
                    };
                    shared.files.write(&path, &text).await?;
                    shared.files.collect().await?;
                    shared
                        .runs
                        .update(|runs| *runs.entry(key).or_default() += 1);
                    let reply = format!("edited {path}");
                    if let Some(receipt) = receipt {
                        shared.receipts.update(|receipts| {
                            receipts.insert(receipt, reply.clone());
                        });
                    }
                    Ok(ClaudeToolReply::success(ToolResultContent::Text(reply)))
                }
            },
        )
}

fn submission(turn: u64) -> Submission {
    Submission {
        request_id: request_id(turn),
        prompt: nanocode::backend::Prompt::new(prompt(turn)),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({})).expect("json"),
    }
}

async fn session(
    store: Arc<CrashGates>,
    shared: Arc<Shared>,
    meter: Option<&RefCell<Vec<u64>>>,
) -> Result<BTreeMap<u64, TurnState>, String> {
    let facts = Arc::new(GateFacts::new(config(
        Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>,
        &shared,
        Arc::clone(&shared.files) as Arc<dyn Workspace>,
    )));
    let gate = Arc::new(GateEffects::new(facts.log(SESSION)));
    let state = DurableSession::open(GateStateStore::new(Arc::clone(&facts)), SESSION)
        .await
        .map_err(|error| format!("open the session: {error}"))?;
    let client = ClaudeClient::messages_api(
        "http://model.sim/v1",
        "sk-sim",
        RESPONSE_TIMEOUT,
        RESPONSE_TIMEOUT,
    )
    .map_err(|error| error.to_string())?
    .with_transport(Wire(Arc::clone(&shared)));
    let tools = Arc::clone(&shared);
    let (agent, _): (Agent, _) = Claude::builder(client, MODEL)
        .session_id(SESSION)
        .tools_factory(move |_| Ok(catalog(&tools, &gate)))
        .durability(state)
        .await
        .map_err(|error| format!("durability: {error}"))?
        .build()
        .map_err(|error| format!("build: {error}"))?;
    let log = nanocode_agent::GateLog::open(facts.log(SESSION), SESSION)
        .await
        .map_err(|error| format!("open the gate log: {error}"))?;
    let mut existing = BTreeMap::new();
    for turn in 0..shared.steps.len() as u64 {
        let before = store.inner.meter().appends;
        shared.turn.store(turn, Ordering::Release);
        let id = request_id(turn);
        match log.submit(&submission(turn)).await {
            Ok(Submitted::Accepted { .. }) => {}
            Ok(Submitted::Existing(record)) => {
                existing.insert(turn, record.state);
                if record.state.is_terminal() {
                    continue;
                }
            }
            answer => return Err(format!("submit turn {turn}: {answer:?}")),
        }
        log.start(&id)
            .await
            .map_err(|error| format!("start turn {turn}: {error}"))?;
        let text = agent
            .prompt(PromptRequest::new(prompt(turn)).request_id(&id))
            .await
            .map_err(|error| format!("prompt turn {turn}: {error}"))?
            .result()
            .await
            .map(|result| result.final_message().to_owned())
            .map_err(|error| format!("turn {turn} result: {error}"))?;
        if text != DONE {
            return Err(format!("turn {turn} answered {text:?}"));
        }
        match log
            .finish(&id, TurnState::Completed, &serde_json::Map::new())
            .await
        {
            Ok(Some(_)) => {}
            answer => return Err(format!("finish turn {turn}: {answer:?}")),
        }
        shared.published.update(|published| published.insert(turn));
        if let Some(meter) = meter {
            meter
                .borrow_mut()
                .push(store.inner.meter().appends - before);
        }
    }
    Ok(existing)
}

fn epoch<T>(
    seed: u64,
    clock: &Arc<Clock>,
    work: impl Future<Output = Result<T, String>>,
) -> (Ended, Option<Result<T, String>>) {
    let result = RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, SCOPE));
    let task: Task<'_> = Box::pin(async {
        result.replace(Some(work.await));
    });
    let limit = u64::try_from(EPOCH_LIMIT.as_nanos()).expect("the deadline fits in u64");
    let ended = executor.run(vec![task], Some(clock.now_ns() + limit));
    while !crate::host::spawned().is_empty() {}
    (ended, result.into_inner())
}

fn finished<T>(what: &str, outcome: (Ended, Option<Result<T, String>>)) -> Result<T, String> {
    match outcome {
        (Ended::Finished, Some(Ok(value))) => Ok(value),
        (ended, Some(Err(error))) => Err(format!("{what} ended {ended:?}: {error}")),
        (ended, Some(Ok(_))) => Err(format!("{what} answered but ended {ended:?}")),
        (ended, None) => Err(format!("{what} ended {ended:?} with no answer")),
    }
}

async fn refolded(
    gates: &MemoryGates,
    shared: &Arc<Shared>,
    workspace: Arc<dyn Workspace>,
) -> Result<Option<Vec<u8>>, String> {
    let facts = GateFacts::new(config(Arc::new(gates.copied()), shared, workspace));
    let folded = fold_facts::<ClaudeFold>(&*facts.log(SESSION))
        .await
        .map_err(|error| format!("refold the gate log: {error}"))?;
    if folded.seq() == 0 {
        return Ok(None);
    }
    folded
        .state()
        .request()
        .map(Some)
        .map_err(|error| format!("render the refolded gate log: {error}"))
}

#[derive(Default)]
struct Collected {
    gates: Vec<Vec<u8>>,
}

impl LiveSink for Collected {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, _seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates.push(record.to_vec());
        Ok(())
    }
}

async fn collected(gates: &MemoryGates) -> Result<Vec<Vec<u8>>, String> {
    let mut collected = Collected::default();
    gates
        .live(&Session::new(SESSION), &mut collected)
        .await
        .map_err(|error| format!("read the gate log: {error}"))?;
    Ok(collected.gates)
}

fn decoded(gates: &[Vec<u8>]) -> Result<Vec<Vec<Entry>>, String> {
    let key = Session::new(SESSION).key();
    gates
        .iter()
        .map(|record| {
            nanocode_gatelog::decode(key, record)
                .map(|decoded| decoded.entries)
                .map_err(|error| format!("a gate does not decode: {error}"))
        })
        .collect()
}

fn references(gates: &[Vec<Entry>]) -> Vec<(String, Digest)> {
    gates
        .iter()
        .flatten()
        .filter_map(|entry| match entry {
            Entry::Result {
                content: Content::Workspace { path, hash, .. },
                ..
            } => Some((path.clone(), Digest(*hash))),
            _ => None,
        })
        .collect()
}

fn first_difference(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

fn around(text: &[u8], at: usize) -> String {
    String::from_utf8_lossy(&text[at.saturating_sub(80)..(at + 80).min(text.len())]).into_owned()
}

fn judge_stored(run: &mut Run, gates: &[Vec<u8>], entries: &[Vec<Entry>]) -> Option<u64> {
    let read = TOOLS
        .iter()
        .position(|&tool| tool == READ)
        .unwrap_or(usize::MAX) as u64;
    let mut reads: BTreeMap<(u64, u64), String> = BTreeMap::new();
    let mut first = None;
    for (at, (record, entries)) in gates.iter().zip(entries).enumerate() {
        run.checked(Invariant::D6);
        let payload: usize = entries.iter().map(Entry::payload_len).sum();
        let allowance = payload + GATE_ENVELOPE_MAX + ENTRY_HEADER_MAX * entries.len();
        if record.len() > allowance {
            run.fail(
                Invariant::D6,
                format!(
                    "workspace: gate {at} holds {} bytes for {payload} bytes of entries in {} entries",
                    record.len(),
                    entries.len()
                ),
            );
        }
        for entry in entries {
            match entry {
                Entry::Output { call, blocks } => {
                    for (block, held) in blocks.iter().enumerate() {
                        if let Block::ToolUse { tool, input, .. } = held
                            && *tool == read
                            && let Some(path) = serde_json::from_slice::<Value>(input)
                                .ok()
                                .and_then(|input| input["path"].as_str().map(str::to_owned))
                        {
                            reads.insert((*call, block as u64), path);
                        }
                    }
                }
                Entry::Result {
                    call,
                    block,
                    content,
                    ..
                } => {
                    let Some(path) = reads.get(&(*call, *block)) else {
                        continue;
                    };
                    run.checked(Invariant::D6);
                    match content {
                        Content::Workspace {
                            path: viewed, len, ..
                        } if viewed == path => {
                            run.count("workspace_read_bytes", *len);
                            run.count("workspace_reference_bytes", content.payload_len() as u64);
                            first.get_or_insert(at as u64);
                        }
                        stored => run.fail(
                            Invariant::D6,
                            format!(
                                "workspace: the read of {path} is stored as {} bytes ({} payload) instead of a reference: {:?}",
                                stored.bytes_len().unwrap_or_default(),
                                stored.payload_len(),
                                match stored {
                                    Content::Inline(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                                    _ => String::new(),
                                }
                            ),
                        ),
                    }
                }
                Entry::Close(_) => reads.clear(),
                _ => {}
            }
        }
    }
    first
}

fn reference(
    run: &mut Run,
    plan: &Plan,
    clock: &Arc<Clock>,
) -> Result<(u64, Bodies, Option<u64>), String> {
    let seed = run.seed;
    let memory = Arc::new(MemoryGates::new());
    let shared = plan.shared(&memory)?;
    let live = CrashGates::new(memory, Crash::Never);
    let per_turn = RefCell::new(Vec::new());
    finished(
        "the crash-free run",
        crate::host::entered(seed, clock, || {
            epoch(
                seed,
                clock,
                session(Arc::clone(&live), Arc::clone(&shared), Some(&per_turn)),
            )
        }),
    )?;
    for (turn, commits) in per_turn.into_inner().into_iter().enumerate() {
        run.checked(Invariant::D7);
        let batches = plan.edits(turn);
        if commits != batches + 1 {
            run.fail(
                Invariant::D7,
                format!(
                    "workspace: crash-free turn {turn} committed {commits} gates for {batches} side-effecting batches"
                ),
            );
        }
    }
    let gates = finished(
        "reading the gate log",
        crate::host::entered(seed, clock, || epoch(seed, clock, collected(&live.inner))),
    )?;
    let entries = decoded(&gates)?;
    let first = judge_stored(run, &gates, &entries);
    Ok((
        live.appends.load(Ordering::Acquire),
        shared.bodies.read(Clone::clone),
        first,
    ))
}

fn judge_replies(
    run: &mut Run,
    published: &BTreeSet<u64>,
    existing: &BTreeMap<u64, TurnState>,
    resumed: &[(u64, u64, String)],
) {
    for turn in published {
        run.checked(Invariant::D1);
        if existing.get(turn) != Some(&TurnState::Completed) {
            run.fail(
                Invariant::D1,
                format!(
                    "workspace: turn {turn}'s reply was published before the crash, yet the reopened log holds it as {:?}",
                    existing.get(turn)
                ),
            );
        }
        if resumed.iter().any(|(at, _, _)| at == turn) {
            run.fail(
                Invariant::D1,
                format!(
                    "workspace: turn {turn}'s reply was published before the crash, yet the reopened session asked the model again"
                ),
            );
        }
    }
}

fn judge_effects(run: &mut Run, plan: &Plan, runs: &BTreeMap<(u64, u64), u64>, last: &str) {
    for (&(turn, round), &count) in runs {
        match plan.step(turn, round) {
            Some(Step::Edit { .. }) => {
                run.checked(Invariant::D3);
                if count > 1 {
                    run.fail(
                        Invariant::D3,
                        format!("workspace: edit {turn}.{round} ran {count} times"),
                    );
                }
            }
            Some(Step::Read { .. }) if count > 1 => run.cover("workspace_read_rerun"),
            Some(Step::Read { .. }) | None => {}
        }
    }
    run.checked(Invariant::D3);
    if last.contains(UNKNOWN_OUTCOME) {
        run.fail(
            Invariant::D3,
            "workspace: every edit keeps a receipt, yet the model saw an unknown outcome"
                .to_owned(),
        );
    }
}

fn judge_render(
    run: &mut Run,
    expected: Option<&[u8]>,
    resumed: &[(u64, u64, String)],
    live: &Bodies,
    rerun: bool,
) {
    if !rerun
        && let (Some(expected), Some((turn, _, first))) = (expected, resumed.first())
        && String::from_utf8_lossy(expected).contains(&prompt(*turn))
    {
        run.checked(Invariant::D5);
        if expected != first.as_bytes() {
            let at = first_difference(expected, first.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "workspace: the first request after the crash differs from the refolded gate log at byte {at}: refolded {:?} sent {:?}",
                    around(expected, at),
                    around(first.as_bytes(), at)
                ),
            );
        }
    }
    let live: BTreeMap<(u64, u64), &String> = live
        .iter()
        .map(|(turn, answered, body)| ((*turn, *answered), body))
        .collect();
    for (turn, answered, body) in resumed {
        let Some(live) = live.get(&(*turn, *answered)) else {
            continue;
        };
        run.checked(Invariant::D5);
        if *live != body {
            let at = first_difference(live.as_bytes(), body.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "workspace: turn {turn} call {answered} sent other bytes after the crash than live, from byte {at}: live {:?} resumed {:?}",
                    around(live.as_bytes(), at),
                    around(body.as_bytes(), at)
                ),
            );
        }
    }
}

fn stale_fenced(gates: &MemoryGates) -> Result<(), String> {
    let session = Session::new(SESSION);
    let tip = nanocode_sync::block_on(gates.tip(&session))
        .map_err(|error| format!("read the head: {error}"))?
        .ok_or("the reopened session has no head")?;
    let stale = Head {
        epoch: tip.head.epoch - 1,
        ..tip.head
    };
    let gate = nanocode_gatelog::encode(
        session.key(),
        nanocode_gatelog::Header {
            kind: nanocode_gatelog::Kind::Reply,
            epoch: stale.epoch,
            seq: stale.last + 1,
            turn: 0,
        },
        &[Entry::Close(nanocode_gatelog::Outcome::Completed)],
        Vec::new(),
        Codec::Plain,
    )
    .map_err(|error| format!("encode a stale gate: {error}"))?;
    match nanocode_sync::block_on(gates.append(&session, stale, &gate)) {
        Err(GateError::Fenced { .. }) => {}
        landed => {
            return Err(format!(
                "the crashed epoch {} appended after epoch {} claimed: {landed:?}",
                stale.epoch, tip.head.epoch
            ));
        }
    }
    let after = nanocode_sync::block_on(gates.tip(&session))
        .map_err(|error| format!("read the head: {error}"))?;
    if after.map(|tip| tip.head) != Some(tip.head) {
        return Err("a fenced append moved the head".to_owned());
    }
    Ok(())
}

fn surfaced(
    run: &mut Run,
    clock: &Arc<Clock>,
    memory: &MemoryGates,
    shared: &Arc<Shared>,
    (path, digest): &(String, Digest),
    fault: Fault,
) {
    let seed = run.seed;
    run.cover(match fault {
        Fault::Missing => "workspace_blob_missing",
        Fault::Rotten => "workspace_blob_rotten",
    });
    run.checked(Invariant::D5);
    let workspace = Arc::new(Faulted {
        files: Arc::clone(&shared.files),
        digest: *digest,
        fault,
    });
    let outcome = crate::host::entered(seed, clock, || {
        epoch(seed, clock, refolded(memory, shared, workspace))
    });
    if let (_, Some(Ok(rendered))) = outcome {
        run.fail(
            Invariant::D5,
            format!(
                "workspace: the read of {path} references a {fault:?} blob, yet the gate log rebuilt {} request bytes without an error",
                rendered.map_or(0, |rendered| rendered.len())
            ),
        );
    }
}

fn judge_held(run: &mut Run, shared: &Shared, rooted: &BTreeSet<Digest>, when: &str) {
    run.checked(Invariant::D8);
    let held: BTreeSet<Digest> = shared.files.store.digests().into_iter().collect();
    let named = shared.files.named();
    let expected: BTreeSet<Digest> = named.union(rooted).copied().collect();
    if held != expected {
        run.fail(
            Invariant::D8,
            format!(
                "workspace: {when}, the store holds {} blobs ({} not named by the manifest or the live gate log) for {} named and {} referenced",
                held.len(),
                held.difference(&expected).count(),
                named.len(),
                rooted.len()
            ),
        );
    }
    run.checked(Invariant::D5);
    if let Some(lost) = expected.difference(&held).next() {
        run.fail(
            Invariant::D5,
            format!(
                "workspace: {when}, blob {} is named or referenced yet was collected",
                lost.hex()
            ),
        );
    }
}

async fn compacted(memory: Arc<MemoryGates>, shared: Arc<Shared>) -> Result<(), String> {
    let gates = collected(&memory).await?;
    let template = decoded(&gates)?
        .iter()
        .flatten()
        .filter_map(|entry| match entry {
            Entry::Template(digest) => Some(*digest),
            _ => None,
        })
        .last()
        .ok_or("the gate log names no template")?;
    let config = config(
        Arc::clone(&memory) as Arc<dyn GateStore + Send + Sync>,
        &shared,
        Arc::clone(&shared.files) as Arc<dyn Workspace>,
    );
    let task = GateTask::open(
        memory,
        Session::new(SESSION),
        config.policy,
        config.workspace,
    )
    .await
    .map_err(|error| format!("open the session to compact it: {error}"))?;
    task.compact(template, prompt(u64::MAX).into_bytes(), Vec::new())
        .await
        .map_err(|error| format!("compact the session: {error}"))?;
    shared.files.collect().await?;
    drop(task);
    Ok(())
}

fn judge_collected(
    run: &mut Run,
    clock: &Arc<Clock>,
    memory: &Arc<MemoryGates>,
    shared: &Arc<Shared>,
) -> Result<(), String> {
    let seed = run.seed;
    nanocode_sync::block_on(shared.files.collect())?;
    let gates = finished(
        "reading the reopened gate log",
        crate::host::entered(seed, clock, || epoch(seed, clock, collected(memory))),
    )?;
    let rooted: BTreeSet<Digest> = references(&decoded(&gates)?)
        .into_iter()
        .map(|(_, digest)| digest)
        .collect();
    judge_held(run, shared, &rooted, "after the reopened run");
    if shared.files.collected.load(Ordering::Acquire) > 0 {
        run.cover("workspace_blob_collected");
    }
    let released = rooted.difference(&shared.files.named()).count();
    finished(
        "the compaction",
        crate::host::entered(seed, clock, || {
            epoch(
                seed,
                clock,
                compacted(Arc::clone(memory), Arc::clone(shared)),
            )
        }),
    )?;
    if released > 0 {
        run.cover("workspace_root_released");
    }
    judge_held(run, shared, &BTreeSet::new(), "after a compaction that retained no reads");
    Ok(())
}

fn scenario(run: &mut Run) -> Result<(), String> {
    let plan = Plan::draw(run);
    let edited = plan
        .steps
        .iter()
        .flatten()
        .any(|step| matches!(step, Step::Edit { path, .. } if plan.base.contains_key(path)));
    if edited {
        run.cover("workspace_edited_read");
    }
    let clock = Clock::new();
    let seed = run.seed;
    let (total, live, first) = reference(run, &plan, &clock)?;
    let (at, after) = match first {
        Some(first) if run.rng.below(LEANS) != 0 => {
            let at = run.rng.range(first, total - 1);
            (at, at == first || run.rng.below(2) == 0)
        }
        _ => (run.rng.below(total), run.rng.below(2) == 0),
    };
    run.cover(if after {
        "workspace_crash_after_gate"
    } else {
        "workspace_crash_before_gate"
    });
    let memory = Arc::new(MemoryGates::new());
    let shared = plan.shared(&memory)?;
    let crashing = CrashGates::new(
        Arc::clone(&memory),
        if after {
            Crash::After(at)
        } else {
            Crash::Before(at)
        },
    );
    let crashed = crate::host::entered(seed, &clock, || {
        epoch(seed, &clock, session(crashing, Arc::clone(&shared), None))
    });
    if !matches!(crashed, (Ended::Crashed | Ended::Stuck, None)) {
        return Err(format!(
            "the run never crashed at gate append {at}: it ended {:?}",
            crashed.0
        ));
    }
    nanocode_sync::block_on(shared.files.collect())?;
    let published = shared.published.read(Clone::clone);
    let sent = shared.bodies.read(Vec::len);
    let gates = finished(
        "reading the crashed gate log",
        crate::host::entered(seed, &clock, || epoch(seed, &clock, collected(&memory))),
    )?;
    let referenced = references(&decoded(&gates)?);
    if !referenced.is_empty() {
        let pick = &referenced[run.rng.pick(referenced.len())];
        if run.rng.below(LEANS) != 0 {
            run.cover("workspace_out_of_band");
            let path = &pick.0;
            let held = nanocode_sync::block_on(shared.files.read(path))?;
            nanocode_sync::block_on(shared.files.write(path, &held.to_ascii_uppercase()))?;
            nanocode_sync::block_on(shared.files.collect())?;
        }
        surfaced(run, &clock, &memory, &shared, pick, Fault::Missing);
        surfaced(run, &clock, &memory, &shared, pick, Fault::Rotten);
    }
    let what = format!(
        "crash {} gate append {at} of {total}, steps {:?}",
        if after { "after" } else { "before" },
        plan.steps
            .iter()
            .map(|steps| steps.iter().map(Step::tool).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    let expected = match finished(
        "the refold",
        crate::host::entered(seed, &clock, || {
            epoch(
                seed,
                &clock,
                refolded(
                    &memory,
                    &shared,
                    Arc::clone(&shared.files) as Arc<dyn Workspace>,
                ),
            )
        }),
    ) {
        Ok(expected) => expected,
        Err(error) => {
            run.fail(
                Invariant::D5,
                format!("workspace: every referenced blob is held, yet {error} ({what})"),
            );
            return Ok(());
        }
    };
    let reads = memory.reads();
    let marked = shared.files.marked.load(Ordering::Acquire);
    let reopened = CrashGates::new(Arc::clone(&memory), Crash::Never);
    let existing = match finished(
        &format!("the reopened run ({what})"),
        crate::host::entered(seed, &clock, || {
            epoch(seed, &clock, session(reopened, Arc::clone(&shared), None))
        }),
    ) {
        Ok(existing) => existing,
        Err(error) => {
            run.fail(
                Invariant::D5,
                format!("workspace: every referenced blob is held, yet {error}"),
            );
            return Ok(());
        }
    };
    if !referenced.is_empty() {
        run.cover("workspace_reference_reopened");
    }
    run.checked(Invariant::D4);
    if let Err(error) = stale_fenced(&memory) {
        run.fail(Invariant::D4, format!("workspace: {error}"));
    }
    let bodies = shared.bodies.read(Clone::clone);
    let resumed = &bodies[sent..];
    judge_replies(run, &published, &existing, resumed);
    let last = &bodies.last().ok_or("no model request")?.2;
    for turn in 0..plan.turns() {
        run.checked(Invariant::D2);
        let held = last.matches(&prompt(turn)).count();
        if held != 1 {
            run.fail(
                Invariant::D2,
                format!("workspace: the last request holds turn {turn}'s prompt {held} times"),
            );
        }
    }
    let runs = shared.runs.read(Clone::clone);
    judge_effects(run, &plan, &runs, last);
    if shared.recovered.load(Ordering::Acquire) > 0 {
        run.cover("workspace_edit_recovered");
    }
    let rerun = shared.undispatched.load(Ordering::Acquire) > 0;
    judge_render(run, expected.as_deref(), resumed, &live, rerun);
    let read = memory.reads().gate_bytes
        - reads.gate_bytes
        - (shared.files.marked.load(Ordering::Acquire) - marked);
    let stored = memory.meter().gate_bytes;
    run.checked(Invariant::D8);
    if read > stored {
        run.fail(
            Invariant::D8,
            format!("workspace: the reopen read {read} gate bytes of a {stored} byte log"),
        );
    }
    judge_collected(run, &clock, &memory, &shared)?;
    run.count("workspace_turns", plan.turns());
    run.count("workspace_appends", total);
    run.count("workspace_references", referenced.len() as u64);
    run.count("workspace_requests", bodies.len() as u64);
    run.mix(last.as_bytes());
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Workspace(*mutation)));
    nanocode_gates::sim::mutate(
        mutation.map_or(nanocode_gates::sim::Mutation::None, Mutation::gates),
    );
    let scenario = scenario(run);
    nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
    if let Err(error) = scenario {
        run.fail(Invariant::D1, format!("workspace: {error}"));
    }
}
