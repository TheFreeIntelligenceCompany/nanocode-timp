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
    ClaudeClient, PromptRequest, Thinking, Tools,
    claude::{
        durability::{ClaudeExtract, ClaudeFold},
        transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    },
    durability::{
        OwnedState, OwnerId, OwnerToken, SessionStore, SharedStore, StateStore, StoreRecord,
        StoredState,
    },
    session_host::{Submission, Submitted, TurnLog, TurnState},
};
use nanocode_agent::configuration::{
    HostServices, NativeDefaults, RuntimeBackend, RuntimeDefaults,
};
use nanocode_agent_core::{Agent, AgentHandle, BackendId, backend::BackendFuture};
use nanocode_backend_antigravity::{AntigravityExtract, AntigravityFold};
use nanocode_backend_codex::durability::{CodexExtract, CodexFold};
use nanocode_durability_core::{DurableFold, StoreError, StoreFuture, fold_facts};
use nanocode_gatelog::{
    AtRisk, ChunkKey, ChunkSink, Codec, Content, ENTRY_HEADER_MAX, Encoded, Entry,
    GATE_ENVELOPE_MAX, GateError, GateStore, Hash, Head, InputClass, LiveSink, MemoryGates,
    Session, ThinkingRetention, Tip,
};
use nanocode_gates::{
    GateConfig, GateEffects, GateFacts, GateStateStore, Policy, Tools as GateTools,
    UNKNOWN_OUTCOME, Window,
};
use nanocode_sync::Atom;
use nanocode_tool_host::effects::{EffectClass, EffectGate, Recovered};
use nanocode_tool_host::embedded::HostFuture;
use serde_json::{Value, json};

use super::{Invariant, Run, workload::Workload};
use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
};

pub const COVERAGE: &[&str] = &[
    "deferred_crash_before_gate",
    "deferred_crash_after_gate",
    "deferred_crash_before_facts",
    "deferred_reopened_from_fold",
    "deferred_unknown_outcome",
    "deferred_read_rerun",
    "deferred_reply_kept",
    "deferred_receipt_recovered",
    "deferred_not_dispatched",
    "deferred_crash_after_run",
    "deferred_codex_crash_before_gate",
    "deferred_codex_crash_after_gate",
    "deferred_codex_crash_before_facts",
    "deferred_codex_reopened_from_fold",
    "deferred_codex_unknown_outcome",
    "deferred_codex_read_rerun",
    "deferred_codex_reply_kept",
    "deferred_codex_receipt_recovered",
    "deferred_codex_not_dispatched",
    "deferred_codex_crash_after_run",
    "deferred_gemini_crash_before_gate",
    "deferred_gemini_crash_after_gate",
    "deferred_gemini_crash_before_facts",
    "deferred_gemini_reopened_from_fold",
    "deferred_gemini_unknown_outcome",
    "deferred_gemini_read_rerun",
    "deferred_gemini_reply_kept",
    "deferred_gemini_receipt_recovered",
    "deferred_gemini_not_dispatched",
    "deferred_gemini_crash_after_run",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Claude,
    Codex,
    Gemini,
}

const BACKENDS: [Backend; 3] = [Backend::Claude, Backend::Codex, Backend::Gemini];

impl Backend {
    const fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
        }
    }

    fn point(self, point: &'static str) -> &'static str {
        if self == Self::Claude {
            return point;
        }
        if self == Self::Gemini {
            return Self::gemini_point(point);
        }
        match point {
            "deferred_crash_before_gate" => "deferred_codex_crash_before_gate",
            "deferred_crash_after_gate" => "deferred_codex_crash_after_gate",
            "deferred_crash_before_facts" => "deferred_codex_crash_before_facts",
            "deferred_reopened_from_fold" => "deferred_codex_reopened_from_fold",
            "deferred_unknown_outcome" => "deferred_codex_unknown_outcome",
            "deferred_read_rerun" => "deferred_codex_read_rerun",
            "deferred_reply_kept" => "deferred_codex_reply_kept",
            "deferred_receipt_recovered" => "deferred_codex_receipt_recovered",
            "deferred_not_dispatched" => "deferred_codex_not_dispatched",
            "deferred_crash_after_run" => "deferred_codex_crash_after_run",
            other => other,
        }
    }
}

impl Backend {
    fn gemini_point(point: &'static str) -> &'static str {
        match point {
            "deferred_crash_before_gate" => "deferred_gemini_crash_before_gate",
            "deferred_crash_after_gate" => "deferred_gemini_crash_after_gate",
            "deferred_crash_before_facts" => "deferred_gemini_crash_before_facts",
            "deferred_reopened_from_fold" => "deferred_gemini_reopened_from_fold",
            "deferred_unknown_outcome" => "deferred_gemini_unknown_outcome",
            "deferred_read_rerun" => "deferred_gemini_read_rerun",
            "deferred_reply_kept" => "deferred_gemini_reply_kept",
            "deferred_receipt_recovered" => "deferred_gemini_receipt_recovered",
            "deferred_not_dispatched" => "deferred_gemini_not_dispatched",
            "deferred_crash_after_run" => "deferred_gemini_crash_after_run",
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    NoticeReopened,
    JournalOnStore,
    RoundNoticeDropped,
    AnchorUnrestored,
    CodexJournalOnStore,
    CodexPromptTwice,
    CodexUndispatchedUnknown,
    GeminiJournalOnStore,
}

pub const ALL: [Mutation; 8] = [
    Mutation::NoticeReopened,
    Mutation::JournalOnStore,
    Mutation::RoundNoticeDropped,
    Mutation::AnchorUnrestored,
    Mutation::CodexJournalOnStore,
    Mutation::CodexPromptTwice,
    Mutation::CodexUndispatchedUnknown,
    Mutation::GeminiJournalOnStore,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoticeReopened => "deferred_notice_reopened",
            Self::JournalOnStore => "deferred_journal_on_store",
            Self::RoundNoticeDropped => "deferred_round_notice_dropped",
            Self::AnchorUnrestored => "deferred_anchor_unrestored",
            Self::CodexJournalOnStore => "deferred_codex_journal_on_store",
            Self::CodexPromptTwice => "deferred_codex_prompt_twice",
            Self::CodexUndispatchedUnknown => "deferred_codex_undispatched_unknown",
            Self::GeminiJournalOnStore => "deferred_gemini_journal_on_store",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::NoticeReopened | Self::CodexPromptTwice => Invariant::D2,
            Self::JournalOnStore | Self::CodexJournalOnStore | Self::GeminiJournalOnStore => {
                Invariant::D6
            }
            Self::CodexUndispatchedUnknown => Invariant::D3,
            Self::RoundNoticeDropped | Self::AnchorUnrestored => Invariant::D5,
        }
    }

    const fn claude(self) -> nanocode::claude::sim::Mutation {
        match self {
            Self::NoticeReopened => nanocode::claude::sim::Mutation::InitialNoticeReopened,
            Self::JournalOnStore => nanocode::claude::sim::Mutation::DeferredJournalOnStore,
            Self::RoundNoticeDropped => nanocode::claude::sim::Mutation::SettledRoundUnreplayed,
            Self::AnchorUnrestored => nanocode::claude::sim::Mutation::TokensAnchorUnrestored,
            Self::CodexJournalOnStore
            | Self::CodexPromptTwice
            | Self::CodexUndispatchedUnknown
            | Self::GeminiJournalOnStore => nanocode::claude::sim::Mutation::None,
        }
    }

    const fn codex(self) -> nanocode_backend_codex::sim::Mutation {
        match self {
            Self::CodexJournalOnStore => {
                nanocode_backend_codex::sim::Mutation::DeferredJournalOnStore
            }
            Self::CodexPromptTwice => nanocode_backend_codex::sim::Mutation::HistoryDiffedStale,
            Self::CodexUndispatchedUnknown => {
                nanocode_backend_codex::sim::Mutation::UndispatchedUnknown
            }
            Self::NoticeReopened
            | Self::JournalOnStore
            | Self::RoundNoticeDropped
            | Self::AnchorUnrestored
            | Self::GeminiJournalOnStore => nanocode_backend_codex::sim::Mutation::None,
        }
    }

    const fn antigravity(self) -> nanocode_backend_antigravity::sim::Mutation {
        match self {
            Self::GeminiJournalOnStore => {
                nanocode_backend_antigravity::sim::Mutation::FactsJournalOnStore
            }
            _ => nanocode_backend_antigravity::sim::Mutation::None,
        }
    }
}

const SCOPE: &str = "write-set-deferred";
const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000005a7e54";
const MODEL: &str = "claude-haiku-5-5";
const BASE_URL: &str = "http://model.sim/v1";
const CODEX_STORED: bool = false;
const GEMINI_MODEL: &str = "gemini-4-neon";
const GEMINI_TIME: &str = "The current local time is: ";
const GEMINI_EXECUTION: &str = "\"last_execution_id\":\"";
const MINTED: &str = "msg_";
const UUID: usize = 36;
const UUID_DASHES: [usize; 4] = [8, 13, 18, 23];
const TOOL: &str = "act";
const DONE: &str = "done";
const NOTICE: &str = "Runner mounts currently available: /sim-runner (mode: Alongside, tools: 1).";
const TURNS: (u64, u64) = (2, 5);
const ROUNDS: u64 = 3;
const LEANS: u64 = 4;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const EPOCH_LIMIT: Duration = Duration::from_secs(600);

type Bodies = Vec<(u64, u64, String)>;

#[derive(Default)]
struct Shared {
    rounds: Vec<u64>,
    turn: AtomicU64,
    bodies: Atom<Bodies>,
    runs: Atom<BTreeMap<(u64, u64), u64>>,
    published: Atom<BTreeSet<u64>>,
    receipts: Atom<BTreeMap<nanocode_gatelog::Key, String>>,
    recovered: AtomicU64,
    undispatched: AtomicU64,
    ran: AtomicU64,
    marks: Atom<Vec<u64>>,
    announced: AtomicU64,
    committed: AtomicU64,
    writes: AtomicU64,
}

impl Shared {
    fn before(&self, turn: u64) -> u64 {
        self.rounds
            .iter()
            .take(usize::try_from(turn).unwrap_or(usize::MAX))
            .sum()
    }

    fn rounds_of(&self, turn: u64) -> u64 {
        usize::try_from(turn)
            .ok()
            .and_then(|turn| self.rounds.get(turn))
            .copied()
            .unwrap_or_default()
    }
}

fn prompt(turn: u64) -> String {
    format!("turn {turn}: act on the world")
}

fn request_id(turn: u64) -> String {
    format!("write-set-deferred-turn-{turn}")
}

fn results(body: &Value) -> u64 {
    let claude = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .count();
    let codex = body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "function_call_output")
        .count();
    let gemini = body["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|content| content["parts"].as_array())
        .flatten()
        .filter(|part| part.get("functionResponse").is_some())
        .count();
    (claude + codex + gemini) as u64
}

impl Shared {
    fn answered(&self, text: String) -> (u64, u64) {
        let body: Value = serde_json::from_str(&text).expect("the model gets a JSON request");
        let turn = self.turn.load(Ordering::Acquire);
        let answered = results(&body).saturating_sub(self.before(turn));
        self.bodies
            .update(|bodies| bodies.push((turn, answered, text.clone())));
        (turn, answered)
    }
}

struct Wire(Arc<Shared>);

impl HttpTransport for Wire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let text = String::from_utf8_lossy(request.body.as_bytes()).into_owned();
            let shared = &self.0;
            let (turn, answered) = shared.answered(text);
            let message = format!("msg_{turn}_{answered}");
            let sse = if answered < shared.rounds_of(turn) {
                let input = json!({"turn": turn, "round": answered}).to_string();
                crate::server::events(
                    MODEL,
                    &message,
                    &json!({"type": "tool_use", "id": format!("toolu_{turn}_{answered}"), "name": TOOL, "input": {}}),
                    Some(json!({"type": "input_json_delta", "partial_json": input})),
                    "tool_use",
                )
            } else {
                crate::server::events(
                    MODEL,
                    &message,
                    &json!({"type": "text", "text": ""}),
                    Some(json!({"type": "text_delta", "text": DONE})),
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

struct GeminiWire(Arc<Shared>);

impl nanocode::http::Sender for GeminiWire {
    fn send(
        &self,
        request: nanocode::http::Request,
    ) -> nanocode::http::BoxFuture<'_, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let shared = &self.0;
            let (turn, answered) = shared.answered(String::from_utf8_lossy(&body).into_owned());
            let part = if answered < shared.rounds_of(turn) {
                json!({"functionCall": {"name": TOOL, "args": {"turn": turn, "round": answered}}})
            } else {
                json!({"text": DONE})
            };
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
                "modelVersion": GEMINI_MODEL,
            });
            let sse = format!("data: {chunk}\n\n");
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                crate::memory::event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct CodexWire(Arc<Shared>);

impl nanocode::http::Layer for CodexWire {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = request.body.collect().await?;
            drop(request);
            let shared = &self.0;
            let (turn, answered) = shared.answered(String::from_utf8_lossy(&body).into_owned());
            let id = format!("resp_{turn}_{answered}");
            let item = if answered < shared.rounds_of(turn) {
                json!({
                    "type": "function_call",
                    "id": format!("fc_{turn}_{answered}"),
                    "call_id": format!("call_{turn}_{answered}"),
                    "name": TOOL,
                    "arguments": json!({"turn": turn, "round": answered}).to_string(),
                })
            } else {
                json!({
                    "type": "message",
                    "id": format!("msg_{turn}_{answered}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": DONE}],
                })
            };
            let events = [
                json!({"type": "response.created", "response": {"id": id}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let sse: String = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )
                })
                .collect();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                crate::memory::event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct Effects {
    effect: EffectClass,
    receipts: Option<Arc<Shared>>,
}

impl GateTools for Effects {
    fn effect(&self, _tool: &str) -> EffectClass {
        self.effect
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        key: &'a nanocode_gatelog::Key,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async move {
            let Some(shared) = &self.receipts else {
                return Ok(Recovered::Unknown);
            };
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

struct Act(Arc<Shared>);

impl nanocode::FunctionHandler for Act {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let receipt = context.effect_key();
        Box::pin(async move {
            let shared = &self.0;
            let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
            let key = (field("turn"), field("round"));
            let text = format!("ran {}.{}", key.0, key.1);
            shared
                .runs
                .update(|runs| *runs.entry(key).or_default() += 1);
            shared.ran.fetch_add(1, Ordering::AcqRel);
            if let Some(receipt) = receipt {
                shared.receipts.update(|receipts| {
                    receipts.insert(receipt, text.clone());
                });
            }
            Ok(Value::String(text))
        })
    }
}

fn catalog(shared: &Arc<Shared>, gate: Arc<dyn EffectGate>) -> Result<Tools, String> {
    Tools::builder()
        .effect_gate(gate)
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "act on the world",
            json!({"type": "object"}),
            Arc::new(Act(Arc::clone(shared))),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))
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
    shared: Arc<Shared>,
}

impl CrashGates {
    fn new(inner: Arc<MemoryGates>, crash: Crash, shared: &Arc<Shared>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            crash,
            appends: AtomicU64::new(0),
            shared: Arc::clone(shared),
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
            let ran = self.shared.ran.load(Ordering::Acquire);
            self.shared.marks.update(|marks| marks.push(ran));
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

#[derive(Clone)]
struct Announcing(nanocode::Defaults);

impl Default for Announcing {
    fn default() -> Self {
        let mut inner = nanocode::Defaults::default();
        inner.without_runners();
        Self(inner)
    }
}

struct Announced {
    inner: Arc<<nanocode::Defaults as RuntimeDefaults>::Host>,
    shared: Atom<Option<Arc<Shared>>>,
}

impl Announced {
    fn counted(&self, count: impl Fn(&Shared)) {
        if let Some(shared) = Option::clone(&self.shared.get()) {
            count(&shared);
        }
    }
}

impl RuntimeDefaults for Announcing {
    type Codex = <nanocode::Defaults as RuntimeDefaults>::Codex;
    type Claude = <nanocode::Defaults as RuntimeDefaults>::Claude;
    type Host = Announced;
    const BUILTIN_CODEC: bool = <nanocode::Defaults as RuntimeDefaults>::BUILTIN_CODEC;
    const SUBAGENTS: bool = <nanocode::Defaults as RuntimeDefaults>::SUBAGENTS;

    fn preferred_backend(existing: &[BackendId]) -> Option<BackendId> {
        nanocode::Defaults::preferred_backend(existing)
    }

    fn default_backends(existing: &[BackendId]) -> Vec<Arc<dyn RuntimeBackend>> {
        nanocode::Defaults::default_backends(existing)
    }

    fn default_store() -> nanocode_durability::Result<SessionStore> {
        nanocode::Defaults::default_store()
    }

    fn build(self) -> nanocode_agent_core::Result<Arc<Announced>> {
        Ok(Arc::new(Announced {
            inner: self.0.build()?,
            shared: Atom::default(),
        }))
    }

    fn disable_machine_tools(&mut self) {
        self.0.disable_machine_tools();
    }
}

impl HostServices for Announced {
    fn activate(&self) {
        self.inner.activate();
    }

    fn shared_tools(
        &self,
        remote: bool,
    ) -> BackendFuture<nanocode_agent_core::Result<Vec<Arc<dyn nanocode::tools::Tool>>>> {
        self.inner.shared_tools(remote)
    }

    fn direct_code_tools(&self) -> Arc<[String]> {
        self.inner.direct_code_tools()
    }

    fn prepare_tools(
        &self,
        handle: &AgentHandle,
        tools: Tools,
        store: Option<SharedStore>,
    ) -> Result<Tools, nanocode_tool_host::ToolsBuildError> {
        self.inner.prepare_tools(handle, tools, store)
    }

    fn process_executors(&self) -> Arc<dyn nanocode_process_contracts::ProcessExecutors> {
        self.inner.process_executors()
    }

    fn runner_routing(&self) -> Option<nanocode_tool_host::attachment::RunnerRouting> {
        self.inner.runner_routing()
    }

    fn process_routes(
        &self,
        store: SharedStore,
    ) -> Arc<dyn nanocode_tool_host::attachment::ProcessRouteStore> {
        self.inner.process_routes(store)
    }

    fn register<'a>(
        &'a self,
        agent: &'a Agent,
        initial: bool,
    ) -> HostFuture<'a, nanocode_agent_core::Result<()>> {
        self.inner.register(agent, initial)
    }

    fn unregister(&self, session_id: &str) {
        self.inner.unregister(session_id);
    }

    fn initial_notice(&self, _session_id: &str, parent_session_id: Option<&str>) -> Option<String> {
        if parent_session_id.is_some() {
            return None;
        }
        self.counted(|shared| {
            shared.announced.fetch_add(1, Ordering::AcqRel);
        });
        Some(NOTICE.to_owned())
    }

    fn initial_notice_committed(&self, _agent: &Agent, _text: String) {
        self.counted(|shared| {
            shared.committed.fetch_add(1, Ordering::AcqRel);
        });
    }

    fn unavailable(&self) -> Option<String> {
        self.inner.unavailable()
    }

    fn close(&self) {
        self.inner.close();
    }

    fn shutdown(&self) -> BackendFuture<nanocode_agent_core::Result<()>> {
        self.inner.shutdown()
    }
}

fn config(
    backend: Backend,
    store: Arc<dyn GateStore + Send + Sync>,
    effect: EffectClass,
    receipts: Option<Arc<Shared>>,
) -> GateConfig {
    let extract: Arc<dyn nanocode_gates::Extract> = match backend {
        Backend::Claude => Arc::new(ClaudeExtract::new(vec![TOOL.to_owned()])),
        Backend::Codex => Arc::new(CodexExtract::new(CODEX_STORED, vec![TOOL.to_owned()])),
        Backend::Gemini => Arc::new(AntigravityExtract::new(vec![TOOL.to_owned()])),
    };
    GateConfig {
        store,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(TURNS.1),
            thinking: ThinkingRetention::Session,
        },
        extract,
        tools: Arc::new(Effects { effect, receipts }),
        workspace: None,
    }
}

fn submission(turn: u64) -> Submission {
    Submission {
        request_id: request_id(turn),
        prompt: nanocode::backend::Prompt::new(prompt(turn)),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({})).expect("json"),
    }
}

fn runtime(
    backend: Backend,
    shared: &Arc<Shared>,
    store: SessionStore,
    tools: Tools,
) -> Result<nanocode_agent::Runtime<Announcing>, String> {
    let builder = nanocode_agent::Runtime::<Announcing>::builder()
        .tools(tools)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .durability(store);
    let builder = match backend {
        Backend::Claude => {
            let client =
                ClaudeClient::messages_api(BASE_URL, "sk-sim", RESPONSE_TIMEOUT, RESPONSE_TIMEOUT)
                    .map_err(|error| error.to_string())?
                    .with_transport(Wire(Arc::clone(shared)));
            builder.claude(
                nanocode::ClaudeHarness::new(client)
                    .direct_tools_for(|_| true)
                    .codesign(true),
            )
        }
        Backend::Codex => {
            let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
                .api_base_url(BASE_URL)
                .transport(nanocode::codex::transport::ResponsesTransport::Https)
                .http_layer(CodexWire(Arc::clone(shared)))
                .model(nanocode::codex::Model::Luna)
                .store(CODEX_STORED)
                .build()
                .map_err(|error| format!("openai client: {error}"))?;
            builder.openai(nanocode::CodexHarness::new(openai).direct_tools_for(|_| true))
        }
        Backend::Gemini => builder.harness(
            nanocode::antigravity::AntigravityHarness::new()
                .direct_tools_for(|_| true)
                .endpoint(nanocode::antigravity::Endpoint {
                    base_url: "http://model.sim".to_owned(),
                    auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
                    user_agent: "sim".to_owned(),
                    route: nanocode::antigravity::Route::GeminiApi,
                    notice: None,
                })
                .sender(Arc::new(GeminiWire(Arc::clone(shared))))
                .app_data(std::env::temp_dir().join("nanocode-sim-write-set-deferred")),
        ),
    };
    let runtime = builder
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    runtime
        .host()
        .shared
        .update(|counts| *counts = Some(Arc::clone(shared)));
    Ok(runtime)
}

async fn session(
    store: Arc<CrashGates>,
    shared: Arc<Shared>,
    plan: &Plan,
    meter: Option<&RefCell<Vec<u64>>>,
) -> Result<BTreeMap<u64, TurnState>, String> {
    let facts = Arc::new(GateFacts::new(config(
        plan.backend,
        Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>,
        plan.gated,
        plan.receipts.then(|| Arc::clone(&shared)),
    )));
    let gate: Arc<dyn EffectGate> = Arc::new(GateEffects::new(facts.log(SESSION)));
    let sessions = nanocode::session_store(Watched {
        inner: GateStateStore::new(Arc::clone(&facts)),
        shared: Arc::clone(&shared),
    })
    .map_err(|error| format!("session store: {error}"))?;
    let runtime = runtime(plan.backend, &shared, sessions, catalog(&shared, gate)?)?;
    let spawned = match plan.backend {
        Backend::Claude => {
            runtime
                .spawn()
                .session_id(SESSION)
                .backend::<nanocode::Claude>()
                .model(nanocode::ClaudeModel::Haiku55)
                .build()
                .await
        }
        Backend::Codex => {
            runtime
                .spawn()
                .session_id(SESSION)
                .backend::<nanocode::Codex>()
                .model(nanocode::codex::Model::Luna)
                .build()
                .await
        }
        Backend::Gemini => {
            runtime
                .spawn()
                .session_id(SESSION)
                .backend::<crate::antigravitydurable::Gemini>()
                .model(GEMINI_MODEL)
                .build()
                .await
        }
    };
    let (agent, events) = spawned.map_err(|error| format!("spawn: {error}"))?;
    drop(events);
    let log = nanocode_agent::GateLog::open(facts.log(SESSION), SESSION)
        .await
        .map_err(|error| format!("open the gate log: {error}"))?;
    let mut existing = BTreeMap::new();
    for turn in 0..shared.rounds.len() as u64 {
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
    drop(agent);
    drop(runtime.shutdown().await);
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

async fn refolded(
    backend: Backend,
    gates: &MemoryGates,
    effect: EffectClass,
    receipts: Option<Arc<Shared>>,
) -> Result<Option<Vec<u8>>, String> {
    let facts = GateFacts::new(config(backend, Arc::new(gates.copied()), effect, receipts));
    let log = facts.log(SESSION);
    match backend {
        Backend::Claude => refold::<ClaudeFold>(&*log).await,
        Backend::Codex => refold::<CodexFold>(&*log).await,
        Backend::Gemini => refold::<AntigravityFold>(&*log).await,
    }
}

async fn refold<F: DurableFold>(
    log: &dyn nanocode_durability_core::FactLog,
) -> Result<Option<Vec<u8>>, String> {
    let folded = fold_facts::<F>(log)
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

fn first_difference(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

fn around(text: &[u8], at: usize) -> String {
    String::from_utf8_lossy(&text[at.saturating_sub(80)..(at + 80).min(text.len())]).into_owned()
}

fn decoded(gates: &[Vec<u8>]) -> Result<Vec<nanocode_gatelog::Decoded>, String> {
    let key = Session::new(SESSION).key();
    gates
        .iter()
        .map(|record| {
            nanocode_gatelog::decode(key, record)
                .map_err(|error| format!("a gate does not decode: {error}"))
        })
        .collect()
}

fn d6(run: &mut Run, gates: &[Vec<u8>]) {
    let key = Session::new(SESSION).key();
    for record in gates {
        run.checked(Invariant::D6);
        let decoded = match nanocode_gatelog::decode(key, record) {
            Ok(decoded) => decoded,
            Err(error) => {
                run.fail(
                    Invariant::D6,
                    format!("deferred: a gate does not decode: {error}"),
                );
                continue;
            }
        };
        let payload: usize = decoded.entries.iter().map(Entry::payload_len).sum();
        let allowance = payload + GATE_ENVELOPE_MAX + ENTRY_HEADER_MAX * decoded.entries.len();
        if record.len() > allowance {
            run.fail(
                Invariant::D6,
                format!(
                    "deferred: gate {} holds {} bytes for {payload} bytes of entries in {} entries",
                    decoded.header.seq,
                    record.len(),
                    decoded.entries.len()
                ),
            );
        }
    }
}

fn notices(gates: &[nanocode_gatelog::Decoded]) -> Result<Vec<u64>, String> {
    let mut turns = Vec::new();
    for gate in gates {
        for entry in &gate.entries {
            let Entry::Input { class, content, .. } = entry else {
                continue;
            };
            let held = match content {
                Content::Inline(bytes) => String::from_utf8_lossy(bytes).contains(NOTICE),
                Content::Chunks { .. } | Content::Same { .. } | Content::Workspace { .. } => false,
            };
            if !held {
                continue;
            }
            if *class != InputClass::Harness {
                return Err(format!(
                    "gate {} holds the host's notice as {class:?} input",
                    gate.header.seq
                ));
            }
            turns.push(gate.header.turn);
        }
    }
    Ok(turns)
}

fn judge_notice(run: &mut Run, what: &str, gates: &[Vec<u8>], last: &str) {
    run.checked(Invariant::D2);
    let held = decoded(gates).and_then(|gates| {
        let first = gates.iter().map(|gate| gate.header.turn).min();
        notices(&gates).map(|turns| (turns, first))
    });
    match held {
        Ok((turns, first))
            if turns.first() == first.as_ref()
                && turns.len() == 1 => {}
        Ok((turns, first)) => run.fail(
            Invariant::D2,
            format!(
                "deferred: {what}: the gate log holds the host's notice as harness input {} times, in turns {turns:?}, not once with the first turn {first:?}",
                turns.len()
            ),
        ),
        Err(error) => run.fail(Invariant::D2, format!("deferred: {what}: {error}")),
    }
    run.checked(Invariant::D2);
    let held = last.matches(NOTICE).count();
    if held != 1 {
        run.fail(
            Invariant::D2,
            format!("deferred: {what}: the last request holds the host's notice {held} times"),
        );
    }
}

fn judge_writes(run: &mut Run, what: &str, shared: &Shared) {
    run.checked(Invariant::D6);
    let writes = shared.writes.load(Ordering::Acquire);
    if writes > 0 {
        run.fail(
            Invariant::D6,
            format!("deferred: {what} wrote {writes} times to the facts-only session store"),
        );
    }
}

fn finished<T>(what: &str, outcome: (Ended, Option<Result<T, String>>)) -> Result<T, String> {
    match outcome {
        (Ended::Finished, Some(Ok(value))) => Ok(value),
        (ended, Some(Err(error))) => Err(format!("{what} ended {ended:?}: {error}")),
        (ended, Some(Ok(_))) => Err(format!("{what} answered but ended {ended:?}")),
        (ended, None) => Err(format!("{what} ended {ended:?} with no answer")),
    }
}

struct Plan {
    backend: Backend,
    turns: u64,
    rounds: Vec<u64>,
    external: bool,
    receipts: bool,
    gated: EffectClass,
}

impl Plan {
    fn shared(rounds: Vec<u64>) -> Arc<Shared> {
        Arc::new(Shared {
            rounds,
            ..Shared::default()
        })
    }

    fn live(&self) -> Arc<Shared> {
        Self::shared(self.rounds.clone())
    }

    fn resumed(&self) -> Arc<Shared> {
        Self::shared(self.rounds.iter().copied().chain([0]).collect())
    }
}

fn reference(
    run: &mut Run,
    plan: &Plan,
    clock: &Arc<Clock>,
) -> Result<(u64, Bodies, Vec<u64>), String> {
    let seed = run.seed;
    let shared = plan.live();
    let live = CrashGates::new(Arc::new(MemoryGates::new()), Crash::Never, &shared);
    let per_turn = RefCell::new(Vec::new());
    let ran = crate::host::entered(seed, clock, || {
        epoch(
            seed,
            clock,
            session(
                Arc::clone(&live),
                Arc::clone(&shared),
                plan,
                Some(&per_turn),
            ),
        )
    });
    judge_writes(run, "the crash-free run", &shared);
    finished("the crash-free run", ran)?;
    let (bytes, turns) = match plan.backend {
        Backend::Claude => ("deferred_claude_gate_bytes", "deferred_claude_turns"),
        Backend::Codex => ("deferred_codex_gate_bytes", "deferred_codex_turns"),
        Backend::Gemini => ("deferred_gemini_gate_bytes", "deferred_gemini_turns"),
    };
    run.count(bytes, live.inner.meter().gate_bytes);
    run.count(
        match plan.backend {
            Backend::Claude => "deferred_claude_template_bytes",
            Backend::Codex => "deferred_codex_template_bytes",
            Backend::Gemini => "deferred_gemini_template_bytes",
        },
        live.inner.meter().template_bytes,
    );
    run.count(
        match plan.backend {
            Backend::Claude => "deferred_claude_gates",
            Backend::Codex => "deferred_codex_gates",
            Backend::Gemini => "deferred_gemini_gates",
        },
        live.inner.meter().appends,
    );
    run.count(turns, plan.turns);
    for (turn, commits) in per_turn.into_inner().into_iter().enumerate() {
        run.checked(Invariant::D7);
        let batches = if plan.external { plan.rounds[turn] } else { 0 };
        if commits != batches + 1 {
            run.fail(
                Invariant::D7,
                format!(
                    "deferred: crash-free turn {turn} committed {commits} gates for {batches} side-effecting batches"
                ),
            );
        }
    }
    let gates = finished(
        "reading the gate log",
        crate::host::entered(seed, clock, || epoch(seed, clock, collected(&live.inner))),
    )?;
    d6(run, &gates);
    let bodies = shared.bodies.read(Clone::clone);
    let last = &bodies.last().ok_or("no model request")?.2;
    judge_notice(run, "the crash-free run", &gates, last);
    run.checked(Invariant::D2);
    if bodies
        .first()
        .is_none_or(|(_, _, first)| first.matches(NOTICE).count() != 1)
    {
        run.fail(
            Invariant::D2,
            "deferred: the crash-free run's first request does not hold the host's notice once"
                .to_owned(),
        );
    }
    run.checked(Invariant::D2);
    let committed = shared.committed.load(Ordering::Acquire);
    if committed != 1 {
        run.fail(
            Invariant::D2,
            format!("deferred: the crash-free run committed the host's notice {committed} times"),
        );
    }
    let marks = shared.marks.read(Clone::clone);
    let carried = marks
        .iter()
        .enumerate()
        .filter(|(at, ran)| {
            let before = at
                .checked_sub(1)
                .and_then(|previous| marks.get(previous))
                .copied()
                .unwrap_or(0);
            **ran > before
        })
        .map(|(at, _)| at as u64)
        .collect();
    Ok((live.appends.load(Ordering::Acquire), bodies, carried))
}

fn judge_replies(
    run: &mut Run,
    backend: Backend,
    published: &BTreeSet<u64>,
    existing: &BTreeMap<u64, TurnState>,
    resumed: &[(u64, u64, String)],
) {
    for turn in published {
        run.checked(Invariant::D1);
        run.cover(backend.point("deferred_reply_kept"));
        if existing.get(turn) != Some(&TurnState::Completed) {
            run.fail(
                Invariant::D1,
                format!(
                    "deferred: turn {turn}'s reply was published before the crash, yet the reopened log holds it as {:?}",
                    existing.get(turn)
                ),
            );
        }
        if resumed.iter().any(|(at, _, _)| at == turn) {
            run.fail(
                Invariant::D1,
                format!(
                    "deferred: turn {turn}'s reply was published before the crash, yet the reopened session asked the model again"
                ),
            );
        }
    }
}

fn judge_effects(run: &mut Run, plan: &Plan, runs: &BTreeMap<(u64, u64), u64>, last: &str) -> bool {
    let mut unknown = false;
    for (&(turn, round), &count) in runs {
        if !plan.external {
            if count > 1 {
                run.cover(plan.backend.point("deferred_read_rerun"));
            }
            continue;
        }
        run.checked(Invariant::D3);
        if count > 1 {
            run.fail(
                Invariant::D3,
                format!("deferred: external call {turn}.{round} ran {count} times"),
            );
        }
    }
    if !plan.external {
        return false;
    }
    if last.contains(UNKNOWN_OUTCOME) {
        unknown = true;
        run.cover(plan.backend.point("deferred_unknown_outcome"));
        run.checked(Invariant::D3);
        if plan.receipts {
            run.fail(
                Invariant::D3,
                "deferred: every external call keeps a receipt, yet the model saw an unknown outcome"
                    .to_owned(),
            );
        }
    }
    for turn in 0..plan.turns {
        let rounds = plan.rounds[usize::try_from(turn).unwrap_or(usize::MAX)];
        for round in 0..rounds {
            let ran = runs.contains_key(&(turn, round));
            let own = last.contains(&format!("ran {turn}.{round}"));
            if !ran || own {
                continue;
            }
            run.checked(Invariant::D3);
            if !last.contains(UNKNOWN_OUTCOME) {
                run.fail(
                    Invariant::D3,
                    format!(
                        "deferred: external call {turn}.{round} ran, its result was lost, and the model never saw an unknown outcome"
                    ),
                );
            }
        }
    }
    unknown
}

fn ends_in_round(request: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(request).is_ok_and(|body| {
        let codex = body["input"]
            .as_array()
            .and_then(|items| items.last())
            .is_some_and(|last| last["type"] == "function_call_output");
        let gemini = body["contents"]
            .as_array()
            .and_then(|contents| contents.last())
            .and_then(|last| last["parts"].as_array())
            .is_some_and(|parts| {
                !parts.is_empty()
                    && parts
                        .iter()
                        .all(|part| part.get("functionResponse").is_some())
            });
        codex
            || gemini
            || body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .is_some_and(|last| {
                    last["role"] == "user"
                        && last["content"].as_array().is_some_and(|blocks| {
                            !blocks.is_empty()
                                && blocks.iter().all(|block| block["type"] == "tool_result")
                        })
                })
    })
}

fn minted(id: &str) -> bool {
    id.len() == UUID
        && id.char_indices().all(|(at, character)| {
            if UUID_DASHES.contains(&at) {
                character == '-'
            } else {
                character.is_ascii_hexdigit()
            }
        })
}

fn unminted(body: &str) -> String {
    let mut index = 0;
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find(MINTED) {
        let start = at + MINTED.len();
        out.push_str(&rest[..start]);
        match rest.get(start..start + UUID).filter(|id| minted(id)) {
            Some(_) => {
                out.push_str(&format!("{index:0>width$}", width = UUID));
                index += 1;
                rest = &rest[start + UUID..];
            }
            None => rest = &rest[start..],
        }
    }
    out.push_str(rest);
    out
}

fn gemini_contents(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .map(|body| json!({"contents": body["contents"]}).to_string())
        .unwrap_or_default()
}

fn gemini_refolded(contents: &[u8]) -> String {
    serde_json::from_slice::<Value>(contents)
        .map(|contents| json!({"contents": contents}).to_string())
        .unwrap_or_default()
}

fn untimed(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let found = [GEMINI_TIME, GEMINI_EXECUTION]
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

fn judge_render(
    run: &mut Run,
    backend: Backend,
    expected: Option<&[u8]>,
    resumed: &[(u64, u64, String)],
    live: &Bodies,
    unknown: bool,
    rerun: bool,
) {
    let expected = expected.map(|expected| match backend {
        Backend::Gemini => gemini_refolded(expected).into_bytes(),
        Backend::Claude | Backend::Codex => expected.to_vec(),
    });
    if !rerun
        && let (Some(expected), Some((turn, _, first))) = (expected.as_deref(), resumed.first())
        && String::from_utf8_lossy(expected).contains(&prompt(*turn))
        && !ends_in_round(expected)
    {
        run.checked(Invariant::D5);
        let first = match backend {
            Backend::Gemini => gemini_contents(first),
            Backend::Claude | Backend::Codex => first.clone(),
        };
        if expected != first.as_bytes() {
            let at = first_difference(expected, first.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "deferred: the first request after the crash differs from the refolded gate log at byte {at}: refolded {:?} sent {:?}",
                    around(expected, at),
                    around(first.as_bytes(), at)
                ),
            );
        }
    }
    if unknown {
        return;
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
        let (live, body) = match backend {
            Backend::Claude => (live.to_string(), body.clone()),
            Backend::Codex => (unminted(live), unminted(body)),
            Backend::Gemini => (untimed(live), untimed(body)),
        };
        if live != body {
            let at = first_difference(live.as_bytes(), body.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "deferred: turn {turn} call {answered} sent other bytes after the crash than live, from byte {at}: live {:?} resumed {:?}",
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

fn scenario(run: &mut Run, backend: Backend) -> Result<(), String> {
    let turns = run.rng.range(TURNS.0, TURNS.1);
    let rounds: Vec<u64> = (0..turns).map(|_| run.rng.below(ROUNDS)).collect();
    let external = run.rng.below(LEANS) != 0;
    let receipts = external && run.rng.below(LEANS) != 0;
    let plan = Plan {
        backend,
        turns,
        rounds,
        external,
        receipts,
        gated: if external {
            EffectClass::External
        } else {
            EffectClass::None
        },
    };
    let clock = Clock::new();
    let seed = run.seed;
    let (total, live, carried) = reference(run, &plan, &clock)?;
    let aimed = !carried.is_empty() && run.rng.below(LEANS) != 0;
    let (at, after) = if aimed {
        run.cover(backend.point("deferred_crash_after_run"));
        (carried[run.rng.below(carried.len() as u64) as usize], false)
    } else {
        (run.rng.below(total), run.rng.below(2) == 0)
    };
    let mut crashes = vec![(at, after)];
    crashes.extend(
        (!carried.is_empty())
            .then(|| (carried[run.rng.below(carried.len() as u64) as usize], false))
            .filter(|crash| *crash != (at, after)),
    );
    for (at, after) in crashes {
        reopen(run, &plan, (seed, &clock), (total, &live), (at, after))?;
    }
    Ok(())
}

fn reopen(
    run: &mut Run,
    plan: &Plan,
    (seed, clock): (u64, &Arc<Clock>),
    (total, live): (u64, &Bodies),
    (at, after): (u64, bool),
) -> Result<(), String> {
    let backend = plan.backend;
    let turns = plan.turns;
    let external = plan.external;
    run.cover(backend.point(if after {
        "deferred_crash_after_gate"
    } else {
        "deferred_crash_before_gate"
    }));
    let memory = Arc::new(MemoryGates::new());
    let shared = plan.resumed();
    let crashing = CrashGates::new(
        Arc::clone(&memory),
        if after {
            Crash::After(at)
        } else {
            Crash::Before(at)
        },
        &shared,
    );
    let first = crate::host::entered(seed, clock, || {
        epoch(
            seed,
            clock,
            session(crashing, Arc::clone(&shared), plan, None),
        )
    });
    if !matches!(first, (Ended::Crashed | Ended::Stuck, None)) {
        return Err(format!(
            "the run never crashed at gate append {at}: it ended {:?}",
            first.0
        ));
    }
    let published = shared.published.read(Clone::clone);
    let sent = shared.bodies.read(Vec::len);
    let committed = shared.committed.load(Ordering::Acquire);
    let landed = memory.meter().appends;
    run.cover(backend.point(if landed == 0 {
        "deferred_crash_before_facts"
    } else {
        "deferred_reopened_from_fold"
    }));
    let expected = finished(
        "the refold",
        crate::host::entered(seed, clock, || {
            epoch(
                seed,
                clock,
                refolded(
                    backend,
                    &memory,
                    plan.gated,
                    plan.receipts.then(|| Arc::clone(&shared)),
                ),
            )
        }),
    )?;
    let reads = memory.reads();
    let reopened = CrashGates::new(Arc::clone(&memory), Crash::Never, &shared);
    let ran = crate::host::entered(seed, clock, || {
        epoch(
            seed,
            clock,
            session(reopened, Arc::clone(&shared), plan, None),
        )
    });
    judge_writes(run, "the crashed and reopened runs", &shared);
    let existing = finished(
        &format!(
            "the reopened run (crash {} gate append {at} of {total}, rounds {:?}, external {external})",
            if after { "after" } else { "before" },
            plan.rounds
        ),
        ran,
    )?;
    run.checked(Invariant::D4);
    if let Err(error) = stale_fenced(&memory) {
        run.fail(Invariant::D4, format!("deferred: {error}"));
    }
    let bodies = shared.bodies.read(Clone::clone);
    let resumed = &bodies[sent..];
    judge_replies(run, backend, &published, &existing, resumed);
    let last = &bodies.last().ok_or("no model request")?.2;
    for turn in 0..=turns {
        run.checked(Invariant::D2);
        let held = last.matches(&prompt(turn)).count();
        if held != 1 {
            run.fail(
                Invariant::D2,
                format!("deferred: the last request holds turn {turn}'s prompt {held} times"),
            );
        }
    }
    let gates = finished(
        "reading the reopened gate log",
        crate::host::entered(seed, clock, || {
            epoch(seed, clock, collected(&memory.copied()))
        }),
    )?;
    judge_notice(run, "the reopened run", &gates, last);
    run.checked(Invariant::D2);
    let recommitted = shared.committed.load(Ordering::Acquire) - committed;
    if landed > 0 && recommitted > 0 {
        run.fail(
            Invariant::D2,
            format!(
                "deferred: the reopen over {landed} landed gates committed the host's notice {recommitted} more times"
            ),
        );
    }
    let runs = shared.runs.read(Clone::clone);
    let undispatched = shared.undispatched.load(Ordering::Acquire) > 0;
    if undispatched {
        run.cover(backend.point("deferred_not_dispatched"));
    }
    let unknown = judge_effects(run, plan, &runs, last) || undispatched;
    if shared.recovered.load(Ordering::Acquire) > 0 {
        run.cover(backend.point("deferred_receipt_recovered"));
    }
    judge_render(
        run,
        backend,
        expected.as_deref(),
        resumed,
        live,
        unknown,
        undispatched,
    );
    let read = memory.reads().gate_bytes - reads.gate_bytes;
    let stored = memory.meter().gate_bytes;
    run.checked(Invariant::D8);
    if read > stored {
        run.fail(
            Invariant::D8,
            format!("deferred: the reopen read {read} gate bytes of a {stored} byte log"),
        );
    }
    run.count("deferred_turns", turns);
    run.count("deferred_appends", total);
    run.count("deferred_requests", bodies.len() as u64);
    run.count(
        "deferred_announced",
        shared.announced.load(Ordering::Acquire),
    );
    run.mix(last.as_bytes());
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Deferred(*mutation)));
    nanocode::claude::sim::mutate(
        mutation.map_or(nanocode::claude::sim::Mutation::None, Mutation::claude),
    );
    nanocode_backend_codex::sim::mutate(
        mutation.map_or(nanocode_backend_codex::sim::Mutation::None, Mutation::codex),
    );
    nanocode_backend_antigravity::sim::mutate(mutation.map_or(
        nanocode_backend_antigravity::sim::Mutation::None,
        Mutation::antigravity,
    ));
    for backend in BACKENDS {
        let before = run.wrong.len();
        if let Err(error) = scenario(run, backend) {
            run.fail(Invariant::D1, format!("deferred: {error}"));
        }
        for (_, message) in &mut run.wrong[before..] {
            message.insert_str(0, &format!("{}: ", backend.name()));
        }
    }
    nanocode::claude::sim::mutate(nanocode::claude::sim::Mutation::None);
    nanocode_backend_codex::sim::mutate(nanocode_backend_codex::sim::Mutation::None);
    nanocode_backend_antigravity::sim::mutate(nanocode_backend_antigravity::sim::Mutation::None);
}
