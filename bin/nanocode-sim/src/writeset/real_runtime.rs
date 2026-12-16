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
    durability::{
        DurableSession, OwnedState, OwnerId, OwnerToken, StateStore, StoreRecord, StoredState,
    },
    session_host::{Submission, Submitted, TurnLog, TurnState},
};
use nanocode_backend_antigravity::{AntigravityExtract, AntigravityFold};
use nanocode_durability_core::{DurableFold, SectionSource, StoreError, StoreFuture, fold_facts};
use nanocode_gatelog::{
    AtRisk, ChunkKey, ChunkSink, Codec, ENTRY_HEADER_MAX, Encoded, Entry, GATE_ENVELOPE_MAX,
    GateError, GateStore, Hash, Head, LiveSink, MemoryGates, Session, ThinkingRetention, Tip,
};
use nanocode_gates::{
    GateConfig, GateEffects, GateFacts, GateStateStore, Policy, Tools, UNKNOWN_OUTCOME, Window,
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

pub(super) mod gemini;

pub const COVERAGE: &[&str] = &[
    "runtime_crash_before_gate",
    "runtime_crash_after_gate",
    "runtime_unknown_outcome",
    "runtime_read_rerun",
    "runtime_reply_kept",
    "runtime_receipt_recovered",
    "runtime_not_dispatched",
    "runtime_crash_after_run",
    "runtime_compacted_mid_turn",
    "runtime_compaction_resumed",
    "runtime_seen_aged",
    "runtime_compaction_bounded",
    "runtime_prompts_seen_across_compactions",
    "runtime_carried_chunks",
    "runtime_ack_early",
    "runtime_at_risk",
    "runtime_compacted_at_turn_start",
    "runtime_gemini_crash_before_gate",
    "runtime_gemini_crash_after_gate",
    "runtime_gemini_unknown_outcome",
    "runtime_gemini_reply_kept",
    "runtime_gemini_receipt_recovered",
    "runtime_gemini_not_dispatched",
    "runtime_gemini_crash_after_run",
    "runtime_gemini_ack_early",
    "runtime_gemini_at_risk",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Claude,
    Gemini,
}

const BACKENDS: [Backend; 2] = [Backend::Claude, Backend::Gemini];

impl Backend {
    const fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
        }
    }

    fn point(self, point: &'static str) -> &'static str {
        if self == Self::Claude {
            return point;
        }
        match point {
            "runtime_crash_before_gate" => "runtime_gemini_crash_before_gate",
            "runtime_crash_after_gate" => "runtime_gemini_crash_after_gate",
            "runtime_unknown_outcome" => "runtime_gemini_unknown_outcome",
            "runtime_reply_kept" => "runtime_gemini_reply_kept",
            "runtime_receipt_recovered" => "runtime_gemini_receipt_recovered",
            "runtime_not_dispatched" => "runtime_gemini_not_dispatched",
            "runtime_crash_after_run" => "runtime_gemini_crash_after_run",
            "runtime_ack_early" => "runtime_gemini_ack_early",
            "runtime_at_risk" => "runtime_gemini_at_risk",
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ReplyBeforeGate,
    RedispatchOnResume,
    RecoverSkipped,
    ExecUngated,
    FoldResumeReadmits,
    CompactionIgnored,
    CompactionFlushed,
    SeenUnaged,
    PromptsDropped,
    AckSkipped,
    ResumeEstimatesContext,
    ResumeForgetsUsage,
    ResumeDropsUsage,
    ResumeDropsRevision,
    JournalOnStore,
    ReconcileIgnored,
    FinalAnswerAsked,
    GeminiPromptOpens,
    GeminiPromptTwice,
    GeminiUndispatchedUnknown,
    GeminiCompactionSpliced,
    GeminiRoundSpliced,
    ClaudePromptTwice,
}

pub const ALL: [Mutation; 23] = [
    Mutation::ReplyBeforeGate,
    Mutation::RedispatchOnResume,
    Mutation::RecoverSkipped,
    Mutation::ExecUngated,
    Mutation::FoldResumeReadmits,
    Mutation::CompactionIgnored,
    Mutation::CompactionFlushed,
    Mutation::SeenUnaged,
    Mutation::PromptsDropped,
    Mutation::AckSkipped,
    Mutation::ResumeEstimatesContext,
    Mutation::ResumeForgetsUsage,
    Mutation::ResumeDropsUsage,
    Mutation::ResumeDropsRevision,
    Mutation::JournalOnStore,
    Mutation::ReconcileIgnored,
    Mutation::FinalAnswerAsked,
    Mutation::GeminiPromptOpens,
    Mutation::GeminiPromptTwice,
    Mutation::GeminiUndispatchedUnknown,
    Mutation::GeminiCompactionSpliced,
    Mutation::GeminiRoundSpliced,
    Mutation::ClaudePromptTwice,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::ExecUngated => "runtime_exec_ungated",
            Self::FoldResumeReadmits => "runtime_fold_resume_readmits",
            Self::ResumeEstimatesContext => "runtime_resume_estimates_context",
            Self::ResumeForgetsUsage => "runtime_resume_forgets_usage",
            Self::ResumeDropsUsage => "runtime_resume_drops_usage",
            Self::ResumeDropsRevision => "runtime_resume_drops_revision",
            Self::JournalOnStore => "runtime_journal_on_store",
            Self::ReconcileIgnored => "runtime_reconcile_ignored",
            Self::FinalAnswerAsked => "runtime_final_answer_asked",
            Self::GeminiPromptOpens => "runtime_gemini_prompt_opens",
            Self::GeminiPromptTwice => "runtime_gemini_prompt_twice",
            Self::GeminiUndispatchedUnknown => "runtime_gemini_undispatched_unknown",
            Self::GeminiCompactionSpliced => "runtime_gemini_compaction_spliced",
            Self::GeminiRoundSpliced => "runtime_gemini_round_spliced",
            Self::ClaudePromptTwice => "runtime_claude_prompt_twice",
            Self::ReplyBeforeGate
            | Self::RedispatchOnResume
            | Self::RecoverSkipped
            | Self::CompactionIgnored
            | Self::CompactionFlushed
            | Self::SeenUnaged
            | Self::PromptsDropped
            | Self::AckSkipped => self.gates().name(),
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ReplyBeforeGate => Invariant::D1,
            Self::RedispatchOnResume
            | Self::RecoverSkipped
            | Self::ExecUngated
            | Self::ResumeEstimatesContext
            | Self::ReconcileIgnored => Invariant::D3,
            Self::FoldResumeReadmits
            | Self::ResumeForgetsUsage
            | Self::ResumeDropsUsage
            | Self::ResumeDropsRevision
            | Self::FinalAnswerAsked => Invariant::D5,
            Self::CompactionIgnored | Self::CompactionFlushed | Self::AckSkipped => Invariant::D7,
            Self::SeenUnaged => Invariant::D8,
            Self::PromptsDropped => Invariant::D2,
            Self::GeminiPromptOpens | Self::GeminiPromptTwice | Self::ClaudePromptTwice => {
                Invariant::D2
            }
            Self::GeminiUndispatchedUnknown => Invariant::D3,
            Self::GeminiCompactionSpliced => Invariant::D7,
            Self::GeminiRoundSpliced => Invariant::D6,
            Self::JournalOnStore => Invariant::D6,
        }
    }

    const fn gates(self) -> nanocode_gates::sim::Mutation {
        match self {
            Self::ReplyBeforeGate => nanocode_gates::sim::Mutation::ReplyBeforeGate,
            Self::RedispatchOnResume => nanocode_gates::sim::Mutation::RedispatchOnResume,
            Self::RecoverSkipped => nanocode_gates::sim::Mutation::RecoverSkipped,
            Self::CompactionIgnored => nanocode_gates::sim::Mutation::CompactionIgnored,
            Self::CompactionFlushed => nanocode_gates::sim::Mutation::CompactionFlushed,
            Self::SeenUnaged => nanocode_gates::sim::Mutation::SeenUnaged,
            Self::PromptsDropped => nanocode_gates::sim::Mutation::CompactionPromptsDropped,
            Self::AckSkipped => nanocode_gates::sim::Mutation::AckSkipped,
            Self::ExecUngated
            | Self::FoldResumeReadmits
            | Self::ResumeEstimatesContext
            | Self::ResumeForgetsUsage
            | Self::ResumeDropsUsage
            | Self::ResumeDropsRevision
            | Self::JournalOnStore
            | Self::ReconcileIgnored
            | Self::FinalAnswerAsked
            | Self::GeminiPromptOpens
            | Self::GeminiPromptTwice
            | Self::GeminiUndispatchedUnknown
            | Self::GeminiCompactionSpliced
            | Self::GeminiRoundSpliced
            | Self::ClaudePromptTwice => nanocode_gates::sim::Mutation::None,
        }
    }

    const fn claude(self) -> nanocode::claude::sim::Mutation {
        match self {
            Self::FoldResumeReadmits => nanocode::claude::sim::Mutation::FoldResumeReadmits,
            Self::ResumeEstimatesContext => nanocode::claude::sim::Mutation::ResumeEstimatesContext,
            Self::ResumeForgetsUsage => nanocode::claude::sim::Mutation::ResumeForgetsUsage,
            Self::ResumeDropsUsage => nanocode::claude::sim::Mutation::ResumeDropsUsage,
            Self::ResumeDropsRevision => nanocode::claude::sim::Mutation::ResumeDropsRevision,
            Self::ReconcileIgnored => nanocode::claude::sim::Mutation::FactsReconcileIgnored,
            Self::FinalAnswerAsked => nanocode::claude::sim::Mutation::FinalAnswerAsked,
            Self::ClaudePromptTwice => nanocode::claude::sim::Mutation::FactsAdmittedStale,
            Self::ReplyBeforeGate
            | Self::RedispatchOnResume
            | Self::RecoverSkipped
            | Self::ExecUngated
            | Self::CompactionIgnored
            | Self::CompactionFlushed
            | Self::SeenUnaged
            | Self::PromptsDropped
            | Self::AckSkipped
            | Self::JournalOnStore
            | Self::GeminiPromptOpens
            | Self::GeminiPromptTwice
            | Self::GeminiUndispatchedUnknown
            | Self::GeminiCompactionSpliced
            | Self::GeminiRoundSpliced => nanocode::claude::sim::Mutation::None,
        }
    }

    const fn durability(self) -> nanocode_durability::sim::Mutation {
        match self {
            Self::JournalOnStore => nanocode_durability::sim::Mutation::FactsOnlyHidden,
            Self::ReplyBeforeGate
            | Self::RedispatchOnResume
            | Self::RecoverSkipped
            | Self::ExecUngated
            | Self::FoldResumeReadmits
            | Self::CompactionIgnored
            | Self::CompactionFlushed
            | Self::SeenUnaged
            | Self::PromptsDropped
            | Self::AckSkipped
            | Self::ResumeEstimatesContext
            | Self::ResumeForgetsUsage
            | Self::ResumeDropsUsage
            | Self::ResumeDropsRevision
            | Self::ReconcileIgnored
            | Self::FinalAnswerAsked
            | Self::GeminiPromptOpens
            | Self::GeminiPromptTwice
            | Self::GeminiUndispatchedUnknown
            | Self::GeminiCompactionSpliced
            | Self::GeminiRoundSpliced
            | Self::ClaudePromptTwice => nanocode_durability::sim::Mutation::None,
        }
    }

    const fn antigravity(self) -> nanocode_backend_antigravity::sim::Mutation {
        match self {
            Self::GeminiPromptOpens => {
                nanocode_backend_antigravity::sim::Mutation::FactsPromptOpens
            }
            Self::GeminiPromptTwice => {
                nanocode_backend_antigravity::sim::Mutation::FactsPromptTwice
            }
            Self::GeminiUndispatchedUnknown => {
                nanocode_backend_antigravity::sim::Mutation::FactsUndispatchedUnknown
            }
            Self::GeminiCompactionSpliced => {
                nanocode_backend_antigravity::sim::Mutation::FactsCompactionSpliced
            }
            Self::GeminiRoundSpliced => nanocode_backend_antigravity::sim::Mutation::FactsRoundSpliced,
            _ => nanocode_backend_antigravity::sim::Mutation::None,
        }
    }
}

const SCOPE: &str = "write-set-runtime";
const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000005a7e53";
const MODEL: &str = "claude-haiku-5-5";
const TOOL: &str = "act";
const DONE: &str = "done";
const TURNS: (u64, u64) = (2, 5);
const ROUNDS: u64 = 3;
const LEANS: u64 = 4;
const WINDOW: u64 = 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const EPOCH_LIMIT: Duration = Duration::from_secs(600);
const SEEN_WINDOW: (u64, u64) = (2, 6);
const SEEN_WINDOWS: u64 = 3;
const SEEN_FILLER: u64 = 40 * 1024;
const SEEN_SMALL: u64 = 3;

type Bodies = Vec<(u64, u64, String)>;
type Usages = BTreeMap<u64, nanocode::TurnUsage>;

#[derive(Default)]
struct Shared {
    rounds: Vec<u64>,
    turn: AtomicU64,
    bodies: Atom<Bodies>,
    runs: Atom<BTreeMap<(u64, u64), u64>>,
    published: Atom<BTreeSet<u64>>,
    usages: Atom<Usages>,
    receipts: Atom<BTreeMap<nanocode_gatelog::Key, String>>,
    recovered: AtomicU64,
    undispatched: AtomicU64,
    ran: AtomicU64,
    marks: Atom<Vec<u64>>,
    compact: Option<(u64, u64)>,
    compactions: AtomicU64,
    writes: AtomicU64,
    wrong_revision: Atom<Option<(u64, Option<u64>)>>,
}

impl Shared {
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
    format!("write-set-turn-{turn}")
}

fn summary(turn: u64) -> String {
    format!("summary of the turns before turn {turn}")
}

fn answered(body: &Value, turn: u64) -> u64 {
    let own = format!("toolu_{turn}_");
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter(|block| block["tool_use_id"].as_str().is_some_and(|id| id.starts_with(&own)))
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
            let served = body["compaction"]["type"] == "summarize";
            if served || text.contains(crate::memory::COMPACT_MARK) {
                shared.compactions.fetch_add(1, Ordering::AcqRel);
                let sse = if served {
                    crate::server::events(
                        MODEL,
                        &format!("compact_{turn}"),
                        &json!({"type": "compaction", "content": summary(turn), "signature": format!("sig_{turn}")}),
                        None,
                        "compaction",
                    )
                } else {
                    crate::server::events(
                        MODEL,
                        &format!("compact_{turn}"),
                        &json!({"type": "text", "text": ""}),
                        Some(json!({"type": "text_delta", "text": summary(turn)})),
                        "end_turn",
                    )
                };
                return Ok(HttpResponse::new(
                    nanocode_http::types::StatusCode::OK,
                    crate::memory::event_stream(),
                    Box::pin(nanocode_sync::stream::once(async { Ok(sse.into_bytes()) })),
                ));
            }
            let answered = match shared.compact {
                Some((at, round)) if at == turn && text.contains(&summary(turn)) => {
                    answered(&body, turn).max(round + 1)
                }
                _ => answered(&body, turn),
            };
            shared
                .bodies
                .update(|bodies| bodies.push((turn, answered, text.clone())));
            let message = format!("msg_{turn}_{answered}");
            let sse = if answered < shared.rounds_of(turn) {
                let input = json!({"turn": turn, "round": answered}).to_string();
                let filled = shared.compact == Some((turn, answered));
                crate::server::events_after(
                    MODEL,
                    &message,
                    (
                        &json!({"type": "tool_use", "id": format!("toolu_{turn}_{answered}"), "name": TOOL, "input": {}}),
                        Some(json!({"type": "input_json_delta", "partial_json": input})),
                    ),
                    "tool_use",
                    if filled {
                        nanocode::claude::default_context_window_tokens(MODEL)
                    } else {
                        1
                    },
                )
            } else {
                crate::server::events_after(
                    MODEL,
                    &message,
                    (
                        &json!({"type": "text", "text": ""}),
                        Some(json!({"type": "text_delta", "text": DONE})),
                    ),
                    "end_turn",
                    if shared.compact == Some((turn, answered)) {
                        nanocode::claude::default_context_window_tokens(MODEL)
                    } else {
                        1
                    },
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

struct Effects {
    effect: EffectClass,
    receipts: Option<Arc<Shared>>,
}

impl Tools for Effects {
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

fn config(
    backend: Backend,
    store: Arc<dyn GateStore + Send + Sync>,
    effect: EffectClass,
    (receipts, at_risk): (Option<Arc<Shared>>, AtRisk),
) -> GateConfig {
    let extract: Arc<dyn nanocode_gates::Extract> = match backend {
        Backend::Claude => Arc::new(ClaudeExtract::new(vec![TOOL.to_owned()])),
        Backend::Gemini => Arc::new(AntigravityExtract::new(vec![TOOL.to_owned()])),
    };
    GateConfig {
        store,
        policy: Policy {
            codec: Codec::Plain,
            at_risk,
            seen: Window::Turns(TURNS.1),
            thinking: ThinkingRetention::Session,
        },
        extract,
        tools: Arc::new(Effects { effect, receipts }),
        workspace: None,
    }
}

fn catalog(shared: Arc<Shared>, gate: Option<Arc<GateEffects>>) -> ClaudeTools {
    let definition = ToolDefinition {
        name: TOOL.into(),
        description: "act on the world".into(),
        input_schema: json!({"type": "object"}).into(),
        strict: None,
        defer_loading: false,
        cache_control: None,
    };
    ClaudeTools::new().tool_with_context(definition, move |input: Value, invocation| {
        let shared = Arc::clone(&shared);
        let receipt = gate.as_ref().and_then(|gate| gate.key(&invocation.call_id));
        async move {
            let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
            let key = (field("turn"), field("round"));
            let turn = shared.turn.load(Ordering::Acquire);
            if invocation.instruction_revision != Some(turn + 1) {
                shared
                    .wrong_revision
                    .set(Some((turn, invocation.instruction_revision)));
            }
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
            Ok(ClaudeToolReply::success(ToolResultContent::Text(text)))
        }
    })
}

fn submission(turn: u64) -> Submission {
    Submission {
        request_id: request_id(turn),
        prompt: nanocode::backend::Prompt::new(prompt(turn)).with_instruction_revision(turn + 1),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({})).expect("json"),
    }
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
        (plan.receipts.then(|| Arc::clone(&shared)), plan.at_risk),
    )));
    let gate = plan
        .receipts
        .then(|| Arc::new(GateEffects::new(facts.log(SESSION))));
    let watched = Watched {
        inner: GateStateStore::new(Arc::clone(&facts)),
        shared: Arc::clone(&shared),
    };
    let (agent, runtime) = match plan.backend {
        Backend::Claude => (claude_agent(&shared, watched, gate).await?, None),
        Backend::Gemini => {
            let sessions = nanocode::session_store(watched)
                .map_err(|error| format!("session store: {error}"))?;
            let (agent, runtime) = gemini::agent(&shared, sessions, gate, SESSION).await?;
            (agent, Some(runtime))
        }
    };
    let log = nanocode_agent::GateLog::open(facts.log(SESSION), SESSION)
        .await
        .map_err(|error| format!("open the gate log: {error}"))?;
    let mut existing = BTreeMap::new();
    for turn in 0..shared.rounds.len() as u64 {
        let before = store.inner.meter().appends;
        shared.turn.store(turn, Ordering::Release);
        let id = request_id(turn);
        let submitted = submission(turn);
        match log.submit(&submitted).await {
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
        if plan.ack == Ack::Early {
            facts
                .log(SESSION)
                .ack()
                .await
                .map_err(|error| format!("acknowledge turn {turn}: {error}"))?;
        }
        let result = agent
            .prompt(PromptRequest::new(submitted.prompt).request_id(&id))
            .await
            .map_err(|error| format!("prompt turn {turn}: {error}"))?
            .result()
            .await
            .map_err(|error| format!("turn {turn} result: {error}"))?;
        if result.final_message() != DONE {
            return Err(format!("turn {turn} answered {:?}", result.final_message()));
        }
        if let Some(usage) = result.usage() {
            shared.usages.update(|usages| {
                usages.insert(turn, usage.clone());
            });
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
    if let Some(runtime) = runtime {
        drop(runtime.shutdown().await);
    }
    Ok(existing)
}

async fn claude_agent(
    shared: &Arc<Shared>,
    watched: Watched,
    gate: Option<Arc<GateEffects>>,
) -> Result<Agent, String> {
    let state = DurableSession::open(watched, SESSION)
        .await
        .map_err(|error| format!("open the session: {error}"))?;
    let client = ClaudeClient::messages_api(
        "http://model.sim/v1",
        "sk-sim",
        RESPONSE_TIMEOUT,
        RESPONSE_TIMEOUT,
    )
    .map_err(|error| error.to_string())?
    .with_transport(Wire(Arc::clone(shared)));
    let tools = Arc::clone(shared);
    let (agent, _): (Agent, _) = Claude::builder(client, MODEL)
        .session_id(SESSION)
        .context_window_tokens(WINDOW)
        .tools_factory(move |_| Ok(catalog(Arc::clone(&tools), gate.clone())))
        .durability(state)
        .await
        .map_err(|error| format!("durability: {error}"))?
        .build()
        .map_err(|error| format!("build: {error}"))?;
    Ok(agent)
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
    gates: &MemoryGates,
    plan: &Plan,
    receipts: Option<Arc<Shared>>,
) -> Result<Option<Vec<u8>>, String> {
    let facts = GateFacts::new(config(
        plan.backend,
        Arc::new(gates.copied()),
        plan.gated,
        (receipts, plan.at_risk),
    ));
    let log = facts.log(SESSION);
    match plan.backend {
        Backend::Claude => refold::<ClaudeFold>(&*log).await,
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

fn d6(run: &mut Run, gates: &[Vec<u8>]) {
    let key = Session::new(SESSION).key();
    for record in gates {
        run.checked(Invariant::D6);
        let decoded = match nanocode_gatelog::decode(key, record) {
            Ok(decoded) => decoded,
            Err(error) => {
                run.fail(
                    Invariant::D6,
                    format!("runtime: a gate does not decode: {error}"),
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
                    "runtime: gate {} holds {} bytes for {payload} bytes of entries in {} entries",
                    decoded.header.seq,
                    record.len(),
                    decoded.entries.len()
                ),
            );
        }
    }
}

fn judge_prompts(run: &mut Run, what: &str, gates: &[Vec<u8>], plan: &Plan) {
    let held = gates.concat();
    let held = String::from_utf8_lossy(&held);
    for turn in plan.compacting().map_or(0, |at| at + 1)..plan.turns {
        run.checked(Invariant::D2);
        let count = held.matches(&prompt(turn)).count();
        if count > 1 {
            run.fail(
                Invariant::D2,
                format!(
                    "runtime: {what}'s {:?} gate log holds turn {turn}'s prompt {count} times",
                    plan.backend
                ),
            );
        }
    }
}

fn judge_results(run: &mut Run, gates: &[Vec<u8>], rounds: &[u64]) {
    let held = gates.concat();
    let held = String::from_utf8_lossy(&held);
    for (turn, rounds) in rounds.iter().enumerate() {
        for round in 0..*rounds {
            run.checked(Invariant::D6);
            let count = held.matches(&format!("ran {turn}.{round}")).count();
            if count > 1 {
                run.fail(
                    Invariant::D6,
                    format!(
                        "runtime: the crash-free gate log holds call {turn}.{round}'s result {count} times"
                    ),
                );
            }
        }
    }
}

fn judge_writes(run: &mut Run, what: &str, shared: &Shared) {
    run.checked(Invariant::D5);
    if let Some((turn, revision)) = *shared.wrong_revision.get() {
        run.fail(
            Invariant::D5,
            format!(
                "runtime: {what} passed revision {revision:?} to turn {turn}'s tool, expected {}",
                turn + 1
            ),
        );
    }
    run.checked(Invariant::D6);
    let writes = shared.writes.load(Ordering::Acquire);
    if writes > 0 {
        run.fail(
            Invariant::D6,
            format!("runtime: {what} wrote {writes} times to the facts-only session store"),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ack {
    Deferred,
    Early,
}

struct Plan {
    backend: Backend,
    ack: Ack,
    at_risk: AtRisk,
    turns: u64,
    rounds: Vec<u64>,
    external: bool,
    receipts: bool,
    gated: EffectClass,
    compact: Option<(u64, u64)>,
}

impl Plan {
    fn compacting(&self) -> Option<u64> {
        self.compact.map(|(at, call)| {
            if call == self.rounds[usize::try_from(at).unwrap_or(usize::MAX)] {
                at + 1
            } else {
                at
            }
        })
    }

    fn shared(&self) -> Arc<Shared> {
        Arc::new(Shared {
            rounds: self.rounds.clone(),
            compact: self.compact,
            ..Shared::default()
        })
    }
}

fn reference(
    run: &mut Run,
    plan: &Plan,
    clock: &Arc<Clock>,
) -> Result<(u64, Bodies, Vec<u64>, Usages), String> {
    let seed = run.seed;
    let shared = plan.shared();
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
    let (bytes, counted) = match plan.backend {
        Backend::Claude => ("runtime_claude_gate_bytes", "runtime_claude_turns"),
        Backend::Gemini => ("runtime_gemini_gate_bytes", "runtime_gemini_turns"),
    };
    run.count(bytes, live.inner.meter().gate_bytes);
    run.count(
        match plan.backend {
            Backend::Claude => "runtime_claude_template_bytes",
            Backend::Gemini => "runtime_gemini_template_bytes",
        },
        live.inner.meter().template_bytes,
    );
    run.count(
        match plan.backend {
            Backend::Claude => "runtime_claude_gates",
            Backend::Gemini => "runtime_gemini_gates",
        },
        live.inner.meter().appends,
    );
    run.count(counted, plan.turns);
    for (turn, commits) in per_turn.into_inner().into_iter().enumerate() {
        run.checked(Invariant::D7);
        let batches = if plan.external { plan.rounds[turn] } else { 0 };
        let compactions = u64::from(plan.compacting() == Some(turn as u64));
        let acks = u64::from(plan.ack == Ack::Early);
        let risked = if plan.at_risk.max.is_some() {
            plan.rounds[turn] + 1
        } else {
            0
        };
        if commits != batches + compactions + acks + risked + 1 {
            run.fail(
                Invariant::D7,
                format!(
                    "runtime: crash-free turn {turn} committed {commits} gates for {batches} side-effecting batches, {compactions} compactions, {acks} acks and {risked} at-risk model outputs"
                ),
            );
        }
    }
    let gates = finished(
        "reading the gate log",
        crate::host::entered(seed, clock, || epoch(seed, clock, collected(&live.inner))),
    )?;
    d6(run, &gates);
    run.count(
        match plan.backend {
            Backend::Claude => "runtime_claude_live_bytes",
            Backend::Gemini => "runtime_gemini_live_bytes",
        },
        gates.iter().map(|gate| gate.len() as u64).sum(),
    );
    judge_prompts(run, "the crash-free run", &gates, plan);
    if plan.backend == Backend::Gemini {
        judge_results(run, &gates, &plan.rounds);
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
    Ok((
        live.appends.load(Ordering::Acquire),
        shared.bodies.read(Clone::clone),
        carried,
        shared.usages.read(Clone::clone),
    ))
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
        run.cover(backend.point("runtime_reply_kept"));
        if existing.get(turn) != Some(&TurnState::Completed) {
            run.fail(
                Invariant::D1,
                format!(
                    "runtime: turn {turn}'s reply was published before the crash, yet the reopened log holds it as {:?}",
                    existing.get(turn)
                ),
            );
        }
        if resumed.iter().any(|(at, _, _)| at == turn) {
            run.fail(
                Invariant::D1,
                format!(
                    "runtime: turn {turn}'s reply was published before the crash, yet the reopened session asked the model again"
                ),
            );
        }
    }
}

fn judge_effects(
    run: &mut Run,
    plan: &Plan,
    runs: &BTreeMap<(u64, u64), u64>,
    (last, compacted): (&str, Option<(u64, u64)>),
) -> bool {
    let mut unknown = false;
    for (&(turn, round), &count) in runs {
        if !plan.external {
            if count > 1 {
                run.cover("runtime_read_rerun");
            }
            continue;
        }
        run.checked(Invariant::D3);
        if count > 1 {
            run.fail(
                Invariant::D3,
                format!("runtime: external call {turn}.{round} ran {count} times"),
            );
        }
    }
    if !plan.external {
        return false;
    }
    if last.contains(UNKNOWN_OUTCOME) {
        unknown = true;
        run.cover(plan.backend.point("runtime_unknown_outcome"));
        run.checked(Invariant::D3);
        if plan.receipts {
            run.fail(
                Invariant::D3,
                "runtime: every external call keeps a receipt, yet the model saw an unknown outcome"
                    .to_owned(),
            );
        }
    }
    for turn in 0..plan.turns {
        let rounds = plan.rounds[usize::try_from(turn).unwrap_or(usize::MAX)];
        for round in (0..rounds).filter(|_| plan.receipts) {
            run.checked(Invariant::D3);
            let count = runs.get(&(turn, round)).copied().unwrap_or(0);
            if count != 1 {
                run.fail(
                    Invariant::D3,
                    format!(
                        "runtime: external call {turn}.{round} keeps a receipt, yet ran {count} times"
                    ),
                );
            }
        }
        for round in 0..rounds {
            let ran = runs.contains_key(&(turn, round));
            let own = last.contains(&format!("ran {turn}.{round}"));
            let summarized = compacted.is_some_and(|(at, through)| (turn, round) <= (at, through));
            if !ran || own || summarized {
                continue;
            }
            run.checked(Invariant::D3);
            if !last.contains(UNKNOWN_OUTCOME) {
                run.fail(
                    Invariant::D3,
                    format!(
                        "runtime: external call {turn}.{round} ran, its result was lost, and the model never saw an unknown outcome"
                    ),
                );
            }
        }
    }
    unknown
}

fn ends_in_round(request: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(request).is_ok_and(|body| {
        body["messages"]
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

fn ends_in_calls(request: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(request).is_ok_and(|body| {
        body["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .is_some_and(|last| {
                last["role"] == "assistant"
                    && last["content"]
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"))
            })
    })
}

fn judge_render(
    run: &mut Run,
    (backend, expected): (Backend, Option<&[u8]>),
    (resumed, live): (&[(u64, u64, String)], &Bodies),
    (unknown, rerun): (bool, bool),
    redecided: Option<(u64, u64)>,
) {
    let expected = expected.map(|expected| match backend {
        Backend::Claude => expected.to_vec(),
        Backend::Gemini => gemini::refolded(expected),
    });
    let ends = |request: &[u8]| match backend {
        Backend::Claude => ends_in_round(request) || ends_in_calls(request),
        Backend::Gemini => gemini::ends_in_round(request) || gemini::ends_in_calls(request),
    };
    if !rerun
        && let (Some(expected), Some((turn, _, first))) = (expected.as_deref(), resumed.first())
        && String::from_utf8_lossy(expected).contains(&prompt(*turn))
        && !ends(expected)
    {
        run.checked(Invariant::D5);
        let first = match backend {
            Backend::Claude => first.clone(),
            Backend::Gemini => gemini::contents(first),
        };
        if expected != first.as_bytes() {
            let at = first_difference(expected, first.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "runtime: the first request after the crash differs from the refolded gate log at byte {at}: refolded {:?} sent {:?}",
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
        if redecided.is_some_and(|point| (*turn, *answered) > point) {
            continue;
        }
        run.checked(Invariant::D5);
        let (live, body) = match backend {
            Backend::Claude => ((*live).clone(), body.clone()),
            Backend::Gemini => (gemini::untimed(live), gemini::untimed(body)),
        };
        if live != body {
            let at = first_difference(live.as_bytes(), body.as_bytes());
            run.fail(
                Invariant::D5,
                format!(
                    "runtime: turn {turn} call {answered} sent other bytes after the crash than live, from byte {at}: live {:?} resumed {:?}",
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

fn client_id(turn: u64) -> nanocode_gatelog::ClientId {
    let mut id = [u8::MAX; nanocode_gatelog::ID_BYTES];
    id[..size_of::<u64>()].copy_from_slice(&turn.to_le_bytes());
    id
}

#[derive(Default)]
struct Plain {
    rows: Vec<(ChunkKey, Vec<u8>)>,
}

impl ChunkSink for Plain {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.rows.push((key, body.to_vec()));
        Ok(())
    }
}

fn stored_bytes(
    gates: &MemoryGates,
    live: &nanocode_gatelog::LiveContext,
    content: &nanocode_gatelog::Content,
) -> Result<Vec<u8>, String> {
    match &*live.resolve(content) {
        nanocode_gatelog::Content::Inline(bytes) => Ok(bytes.clone()),
        nanocode_gatelog::Content::Chunks { chunks, .. } => {
            let keys = chunks
                .iter()
                .map(|chunk| live.chunk(&chunk.hash).ok_or("a chunk is outside the live context"))
                .collect::<Result<Vec<_>, _>>()?;
            let mut plain = Plain::default();
            nanocode_sync::block_on(gates.chunks(&Session::new(SESSION), &keys, &mut plain))
                .map_err(|error| format!("read chunks: {error}"))?;
            let mut bytes = Vec::new();
            for chunk in chunks {
                let (key, body) = plain
                    .rows
                    .iter()
                    .find(|(key, _)| key.hash == chunk.hash)
                    .ok_or("a chunk row is missing")?;
                let row = nanocode_gatelog::ChunkRow {
                    hash: key.hash,
                    body: body.clone(),
                };
                bytes.extend(
                    nanocode_gatelog::chunk_body(&row, live.compressed(key.seq))
                        .map_err(|error| error.to_string())?,
                );
            }
            Ok(bytes)
        }
        other => Err(format!("a carried input is held as {other:?}")),
    }
}

fn aged(run: &mut Run) -> Result<(), String> {
    let window = run.rng.range(SEEN_WINDOW.0, SEEN_WINDOW.1);
    let every = 1 + run.rng.below(window - 1);
    let turns = window * SEEN_WINDOWS + every;
    let filler: Vec<u8> = (0..SEEN_FILLER)
        .map(|_| b'a' + u8::try_from(run.rng.below(26)).expect("a letter"))
        .collect();
    let gates = Arc::new(MemoryGates::new());
    let mut session = nanocode_sync::block_on(nanocode_gates::GateSession::open(
        Arc::clone(&gates) as Arc<dyn GateStore>,
        Session::new(SESSION),
        Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(window),
            thinking: ThinkingRetention::Session,
        },
    ))
    .map_err(|error| format!("open: {error}"))?;
    let template = [0; nanocode_gatelog::HASH_BYTES];
    for turn in 0..turns {
        let mut bytes = prompt(turn).into_bytes();
        if turn % SEEN_SMALL != SEEN_SMALL - 1 {
            bytes.extend_from_slice(&filler);
        }
        session
            .input(nanocode_gatelog::InputClass::Prompt, client_id(turn), &bytes)
            .map_err(|error| format!("input {turn}: {error}"))?;
        if (turn + 1) % every == 0 {
            let carried = session
                .writer()
                .map_err(|error| error.to_string())?
                .carried_chunks();
            if !carried.is_empty() {
                run.cover("runtime_carried_chunks");
            }
            nanocode_sync::block_on(session.compact(template, summary(turn).as_bytes(), Vec::new()))
                .map_err(|error| format!("compact at turn {turn}: {error}"))?;
            let live = session.live().map_err(|error| error.to_string())?;
            let seen: Vec<(u64, nanocode_gatelog::ClientId)> = live
                .entries()
                .iter()
                .find_map(|live| match &live.entry {
                    Entry::Seen(ids) => Some(ids.clone()),
                    _ => None,
                })
                .ok_or("a compaction gate holds no Seen entry")?;
            let expected: BTreeSet<(u64, nanocode_gatelog::ClientId)> = (turn
                .saturating_sub(window - 1)..turn)
                .map(|known| (known, client_id(known)))
                .collect();
            let held: BTreeSet<_> = seen.iter().copied().collect();
            if turn >= window {
                run.cover("runtime_seen_aged");
            }
            run.checked(Invariant::D8);
            if held != expected || held.len() != seen.len() {
                run.fail(
                    Invariant::D8,
                    format!(
                        "runtime: the compaction at turn {turn} with a {window}-turn resend window holds Seen {:?}, not turns {:?}",
                        seen.iter().map(|(at, id)| (*at, id[0])).collect::<Vec<_>>(),
                        expected.iter().map(|(at, _)| *at).collect::<Vec<_>>()
                    ),
                );
            }
            let kept = live
                .entries()
                .iter()
                .find_map(|live| match &live.entry {
                    Entry::Input { id, content, .. } if *id == client_id(turn) => {
                        Some(content.clone())
                    }
                    _ => None,
                })
                .ok_or("the compaction dropped the pending client input")?;
            run.checked(Invariant::D1);
            if stored_bytes(&gates, live, &kept)? != bytes {
                run.fail(
                    Invariant::D1,
                    format!("runtime: the compaction at turn {turn} carried other bytes for the pending input"),
                );
            }
        }
        nanocode_sync::block_on(session.reply(nanocode_gatelog::Outcome::Completed))
            .map_err(|error| format!("reply {turn}: {error}"))?;
        session.published().map_err(|error| error.to_string())?;
    }
    let reopened = nanocode_sync::block_on(nanocode_gates::GateSession::open(
        Arc::clone(&gates) as Arc<dyn GateStore>,
        Session::new(SESSION),
        Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(window),
            thinking: ThinkingRetention::Session,
        },
    ))
    .map_err(|error| format!("reopen: {error}"))?;
    let live = reopened.live().map_err(|error| error.to_string())?;
    let forgotten: Vec<u64> = (0..turns)
        .filter(|turn| !live.seen(&client_id(*turn)))
        .collect();
    if turns > every {
        run.cover("runtime_prompts_seen_across_compactions");
    }
    run.checked(Invariant::D2);
    if !forgotten.is_empty() {
        run.fail(
            Invariant::D2,
            format!(
                "runtime: after compactions every {every} turns the reopened session forgot the prompts of turns {forgotten:?}, so a repost of one runs again"
            ),
        );
    }
    if run.seed == 0 || run.seed % 4 == 0 {
        compaction_bounded(run)?;
    }
    Ok(())
}

fn compaction_bounded(run: &mut Run) -> Result<(), String> {
    let turns: u64 = if run.seed == 0 { 10_000 } else { 600 };
    let every: u64 = 200;
    let window: u64 = 64;
    let memory = Arc::new(MemoryGates::new());
    let template_body = br#"{"system":"scale"}"#;
    let template = *nanocode_digest::blake3(template_body).as_bytes();
    let policy = Policy {
        codec: Codec::Plain,
        at_risk: AtRisk { max: None },
        seen: Window::Turns(window),
        thinking: ThinkingRetention::Session,
    };
    let mut session = nanocode_sync::block_on(nanocode_gates::GateSession::open(
        Arc::clone(&memory) as Arc<dyn GateStore>,
        Session::new("compaction-scale"),
        policy,
    ))
    .map_err(|error| format!("compaction_bounded open: {error}"))?;
    nanocode_sync::block_on(session.template(template, template_body))
        .map_err(|error| format!("compaction_bounded template: {error}"))?;
    for turn in 0..turns {
        session
            .input(nanocode_gatelog::InputClass::Prompt, client_id(turn), b"{}")
            .map_err(|error| format!("input {turn}: {error}"))?;
        if (turn + 1) % every == 0 && (turn + 1) < turns {
            nanocode_sync::block_on(session.compact(template, b"{}", Vec::new()))
                .map_err(|error| format!("compact {turn}: {error}"))?;
        }
        nanocode_sync::block_on(session.reply(nanocode_gatelog::Outcome::Completed))
            .map_err(|error| format!("reply {turn}: {error}"))?;
        session.published().map_err(|error| error.to_string())?;
    }
    let live = session.live().map_err(|error| error.to_string())?;
    let sections = live
        .sections_streaming()
        .ok_or("compaction_bounded sections")?;
    let cold_len = sections.cold.section_len();
    let meter = memory.meter();
    let compactions = (turns.saturating_sub(1)) / every;
    let max_writes = turns + compactions * 2 + 16;
    drop(session);
    let before = memory.reads();
    let reopened = nanocode_sync::block_on(nanocode_gates::GateSession::open(
        Arc::clone(&memory) as Arc<dyn GateStore>,
        Session::new("compaction-scale"),
        policy,
    ))
    .map_err(|error| format!("compaction_bounded reopen: {error}"))?;
    let live = reopened.live().map_err(|error| error.to_string())?;
    let unseen = live.seen(&client_id(turns + 77_777));
    let recent = live.seen(&client_id(turns - 1));
    let after = memory.reads();
    let resume_gate_bytes = after.gate_bytes.saturating_sub(before.gate_bytes);
    run.cover("runtime_compaction_bounded");
    run.checked(Invariant::D8);
    // The compaction frame keeps every prompt ID the session has seen, at most 24 bytes each
    // with its turn, so a compacted turn reads back and a repost of it does not run again.
    // Nothing else in it may grow with the session.
    let bound = 65_536 + 24 * turns;
    if u64::try_from(cold_len).unwrap_or(u64::MAX) > bound {
        run.fail(
            Invariant::D8,
            format!(
                "runtime: after {turns} compacted turns GATELOG_COLD grew to {cold_len} bytes (> {bound})"
            ),
        );
    }
    if resume_gate_bytes > bound {
        run.fail(
            Invariant::D8,
            format!(
                "runtime: cold resume at {turns} turns read {resume_gate_bytes} gate bytes (> {bound})"
            ),
        );
    }
    if meter.appends + meter.templates > max_writes {
        run.fail(
            Invariant::D8,
            format!(
                "runtime: {turns} compacted turns wrote {} gate + {} template rows (limit {max_writes})",
                meter.appends, meter.templates
            ),
        );
    }
    if unseen || !recent {
        run.fail(
            Invariant::D2,
            format!("runtime: reopened {turns}-turn session seen check failed (unseen={unseen}, recent={recent})"),
        );
    }
    Ok(())
}
fn scenario(run: &mut Run, ungated: bool, backend: Backend) -> Result<(), String> {
    let turns = run.rng.range(TURNS.0, TURNS.1);
    let rounds: Vec<u64> = (0..turns).map(|_| run.rng.below(ROUNDS)).collect();
    let external = run.rng.below(LEANS) != 0;
    let open: Vec<u64> = (0..turns).filter(|turn| rounds[*turn as usize] > 0).collect();
    let compact = if !open.is_empty() && run.rng.below(LEANS) != 0 {
        let at = open[run.rng.below(open.len() as u64) as usize];
        Some((at, run.rng.below(rounds[at as usize])))
    } else if run.rng.below(2) == 0 {
        run.cover("runtime_compacted_at_turn_start");
        let at = run.rng.below(turns - 1);
        Some((at, rounds[at as usize]))
    } else {
        None
    };
    let ack = if run.rng.below(LEANS) == 0 {
        run.cover(backend.point("runtime_ack_early"));
        Ack::Early
    } else {
        Ack::Deferred
    };
    let at_risk = if run.rng.below(LEANS) == 0 {
        run.cover(backend.point("runtime_at_risk"));
        AtRisk { max: Some(0) }
    } else {
        AtRisk { max: None }
    };
    let plan = Plan {
        backend,
        ack,
        at_risk,
        turns,
        rounds,
        external,
        receipts: false,
        compact,
        gated: if external && !ungated {
            EffectClass::External
        } else {
            EffectClass::None
        },
    };
    let clock = Clock::new();
    let (total, live, carried, live_usages) = reference(run, &plan, &clock)?;
    for at in 0..total {
        for after in [false, true] {
            let plan = Plan {
                receipts: external && run.rng.below(2) == 0,
                rounds: plan.rounds.clone(),
                ..plan
            };
            if !after && carried.contains(&at) {
                run.cover(backend.point("runtime_crash_after_run"));
            }
            if let Err(error) = trial(run, &plan, &clock, (total, &live, &live_usages), at, after) {
                run.fail(Invariant::D1, format!("runtime: {error}"));
            }
        }
    }
    Ok(())
}

fn trial(
    run: &mut Run,
    plan: &Plan,
    clock: &Arc<Clock>,
    (total, live, live_usages): (u64, &Bodies, &Usages),
    at: u64,
    after: bool,
) -> Result<(), String> {
    let (turns, external, seed) = (plan.turns, plan.external, run.seed);
    run.cover(plan.backend.point(if after {
        "runtime_crash_after_gate"
    } else {
        "runtime_crash_before_gate"
    }));
    let memory = Arc::new(MemoryGates::new());
    let shared = plan.shared();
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
    let expected = finished(
        "the refold",
        crate::host::entered(seed, clock, || {
            epoch(
                seed,
                clock,
                refolded(&memory, plan, plan.receipts.then(|| Arc::clone(&shared))),
            )
        }),
    )?;
    let context = finished(
        "reading the live context",
        crate::host::entered(seed, clock, || epoch(seed, clock, collected(&memory))),
    )?;
    let stored: u64 = context.iter().map(|gate| gate.len() as u64).sum();
    let reads = memory.reads();
    let before = shared.compactions.load(Ordering::Acquire);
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
    let reopened = finished(
        "reading the reopened gate log",
        crate::host::entered(seed, clock, || {
            epoch(seed, clock, collected(&memory.copied()))
        }),
    )?;
    judge_prompts(run, "the reopened run", &reopened, plan);
    run.checked(Invariant::D4);
    if let Err(error) = stale_fenced(&memory) {
        run.fail(Invariant::D4, format!("runtime: {error}"));
    }
    let bodies = shared.bodies.read(Clone::clone);
    let resumed = &bodies[sent..];
    judge_replies(run, plan.backend, &published, &existing, resumed);
    let last = &bodies.last().ok_or("no model request")?.2;
    let compacted = plan
        .compact
        .filter(|_| plan.compacting().is_some_and(|turn| last.contains(&summary(turn))));
    if compacted.is_some() {
        run.cover("runtime_compacted_mid_turn");
    }
    let scan = |body: &String| match plan.backend {
        Backend::Claude => body.clone(),
        Backend::Gemini => gemini::unsummarized(body),
    };
    let scanned = scan(last);
    let reference = scan(&live.last().ok_or("no live model request")?.2);
    for turn in 0..turns {
        run.checked(Invariant::D2);
        let held = scanned.matches(&prompt(turn)).count();
        let summarized = match plan.backend {
            Backend::Claude => compacted.map(|(at, _)| at),
            Backend::Gemini => compacted.and(plan.compacting()),
        };
        let retained = reference.contains(&prompt(turn));
        let kept = usize::from(summarized.is_none_or(|at| turn > at) || retained);
        if held != kept {
            run.fail(
                Invariant::D2,
                format!("runtime: the last request holds turn {turn}'s prompt {held} times"),
            );
        }
    }
    if plan.compact.is_none() {
        run.checked(Invariant::D5);
        let compactions = shared.compactions.load(Ordering::Acquire);
        if compactions > 0 {
            run.fail(
                Invariant::D5,
                format!(
                    "runtime: the crash-free session never compacts, yet the reopened one compacted {compactions} times"
                ),
            );
        }
    }
    let runs = shared.runs.read(Clone::clone);
    let undispatched = shared.undispatched.load(Ordering::Acquire) > 0;
    if undispatched {
        run.cover(plan.backend.point("runtime_not_dispatched"));
    }
    let unknown = judge_effects(run, plan, &runs, (last, compacted))
        || undispatched
        || resumed
            .iter()
            .any(|(_, _, body)| body.contains(UNKNOWN_OUTCOME));
    let rerun = undispatched;
    if shared.recovered.load(Ordering::Acquire) > 0 {
        run.cover(plan.backend.point("runtime_receipt_recovered"));
    }
    let redecided = plan.compact.filter(|_| compacted.is_none());
    if plan.compact.is_some() && shared.compactions.load(Ordering::Acquire) > before {
        run.cover("runtime_compaction_resumed");
    }
    if let Some((turn, round)) = redecided {
        run.checked(Invariant::D5);
        run.fail(
            Invariant::D5,
            format!(
                "runtime: the crash-free session compacts after turn {turn} round {round}, the reopened one never does"
            ),
        );
    }
    judge_render(
        run,
        (plan.backend, expected.as_deref()),
        (resumed, live),
        (unknown, rerun),
        redecided,
    );
    if plan.backend == Backend::Claude && !unknown && redecided.is_none() {
        let reopened_usages = shared.usages.read(Clone::clone);
        for turn in 0..turns {
            run.checked(Invariant::D5);
            if reopened_usages.get(&turn) != live_usages.get(&turn) {
                run.fail(
                    Invariant::D5,
                    format!(
                        "runtime: turn {turn} reported usage {:?} after reopen, expected {:?}",
                        reopened_usages.get(&turn),
                        live_usages.get(&turn),
                    ),
                );
            }
        }
    }
    let read = memory.reads().gate_bytes - reads.gate_bytes;
    run.checked(Invariant::D8);
    if read > stored {
        run.fail(
            Invariant::D8,
            format!("runtime: the reopen read {read} gate bytes of a {stored} byte live context"),
        );
    }
    run.count("runtime_turns", turns);
    run.count("runtime_appends", total);
    run.count("runtime_requests", bodies.len() as u64);
    run.mix(last.as_bytes());
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Runtime(*mutation)));
    nanocode_gates::sim::mutate(
        mutation.map_or(nanocode_gates::sim::Mutation::None, Mutation::gates),
    );
    nanocode::claude::sim::mutate(
        mutation.map_or(nanocode::claude::sim::Mutation::None, Mutation::claude),
    );
    nanocode_durability::sim::mutate(mutation.map_or(
        nanocode_durability::sim::Mutation::None,
        Mutation::durability,
    ));
    nanocode_backend_antigravity::sim::mutate(mutation.map_or(
        nanocode_backend_antigravity::sim::Mutation::None,
        Mutation::antigravity,
    ));
    for backend in BACKENDS {
        let before = run.wrong.len();
        if let Err(error) = scenario(run, mutation == Some(Mutation::ExecUngated), backend) {
            run.fail(Invariant::D1, format!("runtime: {error}"));
        }
        for (_, message) in &mut run.wrong[before..] {
            message.insert_str(0, &format!("{}: ", backend.name()));
        }
    }
    let scenario = aged(run);
    nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
    nanocode::claude::sim::mutate(nanocode::claude::sim::Mutation::None);
    nanocode_durability::sim::mutate(nanocode_durability::sim::Mutation::None);
    nanocode_backend_antigravity::sim::mutate(nanocode_backend_antigravity::sim::Mutation::None);
    if let Err(error) = scenario {
        run.fail(Invariant::D1, format!("runtime: {error}"));
    }
}
