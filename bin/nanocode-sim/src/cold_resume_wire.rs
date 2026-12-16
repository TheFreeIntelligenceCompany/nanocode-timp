use nanocode_backend_pi::CacheRetention;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nanocode::{
    Agent, ClaudeClient, PromptRequest, Tools,
    antigravity::GoogleBuilder,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    pi::{AnthropicEndpoint, OpenAiEndpoint, PiBuilder, PiExtract, PiHarness, host_tools},
};
use nanocode_backend_pi::GoogleEndpoint;
use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{
    ChunkKey, ChunkSink, Codec, Encoded, GateError, GateStore, Hash, Head, LiveSink, MemoryGates,
    OpenedLive, Session, SnapshotRows, SnapshotSink, ThinkingRetention, Tip,
};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_http::{
    layer::{BoxFuture, Error as LayerError, Request, Response, Sender},
    types::{HeaderMap, HeaderValue, StatusCode, header},
};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, FileHost, ProcessFuture, ShellExecutor, WriteStdin,
};
use nanocode_sync::Atom;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Executor, Task},
    host,
    rng::{FNV_OFFSET, Rng, fnv},
};

const BASE_URL: &str = "http://model.sim/v1";
const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const CODEX_STORED_MODEL: &str = "sim-custom";
const GEMINI_MODEL: &str = "gemini-4-neon";
const PI_ANTHROPIC_MODEL: &str = "claude-opus-5-5";
const PI_OPENAI_MODEL: &str = "gpt-6.2-astra";
const PI_GOOGLE_MODEL: &str = "gemini-4-neon";
const TOOL_NAME: &str = "ledger_read";
const COMPACTION_TRIGGER: &str = "\"type\":\"compaction_trigger\"";
const GEMINI_COMPACTION_CUE: &str = "Write a continuation summary";
const CLAUDE_COMPACTION_CUE: &str =
    "Your task is to create a detailed summary of the conversation so far";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColdResumeWireMutation {
    None,
    ClaudeFoldedCacheOneHourDropped,
    ClaudeFoldedDateRefreshed,
    CodexStoreFalseKeepsContinuation,
    CodexContinuationUnrestored,
    CodexFactsCacheKeyUnrestored,
    CodexCheckpointMissingNoFallback,
    PiCacheStateUnrestored,
}

impl ColdResumeWireMutation {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "claude_folded_cache_one_hour_dropped" => Some(Self::ClaudeFoldedCacheOneHourDropped),
            "claude_folded_date_refreshed" => Some(Self::ClaudeFoldedDateRefreshed),
            "codex_store_false_keeps_continuation" => Some(Self::CodexStoreFalseKeepsContinuation),
            "codex_continuation_unrestored" => Some(Self::CodexContinuationUnrestored),
            "codex_facts_cache_key_unrestored" => Some(Self::CodexFactsCacheKeyUnrestored),
            "codex_checkpoint_missing_no_fallback" => Some(Self::CodexCheckpointMissingNoFallback),
            "pi_cache_state_unrestored" => Some(Self::PiCacheStateUnrestored),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClaudeFoldedCacheOneHourDropped => "claude_folded_cache_one_hour_dropped",
            Self::ClaudeFoldedDateRefreshed => "claude_folded_date_refreshed",
            Self::CodexStoreFalseKeepsContinuation => "codex_store_false_keeps_continuation",
            Self::CodexContinuationUnrestored => "codex_continuation_unrestored",
            Self::CodexFactsCacheKeyUnrestored => "codex_facts_cache_key_unrestored",
            Self::CodexCheckpointMissingNoFallback => "codex_checkpoint_missing_no_fallback",
            Self::PiCacheStateUnrestored => "pi_cache_state_unrestored",
        }
    }

    pub fn names() -> String {
        "none|claude_folded_cache_one_hour_dropped|claude_folded_date_refreshed|codex_store_false_keeps_continuation|codex_continuation_unrestored|codex_facts_cache_key_unrestored|codex_checkpoint_missing_no_fallback|pi_cache_state_unrestored".to_owned()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ColdResumeWireStats {
    pub claude_checks: u64,
    pub codex_stateless_checks: u64,
    pub codex_stateful_checks: u64,
    pub antigravity_checks: u64,
    pub pi_checks: u64,
    pub cold_resumes: u64,
    pub compactions: u64,
}

impl ColdResumeWireStats {
    pub fn add(&mut self, other: &Self) {
        self.claude_checks += other.claude_checks;
        self.codex_stateless_checks += other.codex_stateless_checks;
        self.codex_stateful_checks += other.codex_stateful_checks;
        self.antigravity_checks += other.antigravity_checks;
        self.pi_checks += other.pi_checks;
        self.cold_resumes += other.cold_resumes;
        self.compactions += other.compactions;
    }
}

fn apply_mutation(mutation: ColdResumeWireMutation) {
    nanocode::claude::sim::mutate(match mutation {
        ColdResumeWireMutation::ClaudeFoldedCacheOneHourDropped => {
            nanocode::claude::sim::Mutation::FoldedCacheTtlDropped
        }
        ColdResumeWireMutation::ClaudeFoldedDateRefreshed => {
            nanocode::claude::sim::Mutation::FoldedDateRefreshed
        }
        _ => nanocode::claude::sim::Mutation::None,
    });
    nanocode_backend_codex::sim::mutate(match mutation {
        ColdResumeWireMutation::CodexContinuationUnrestored => {
            nanocode_backend_codex::sim::Mutation::ContinuationUnrestored
        }
        ColdResumeWireMutation::CodexFactsCacheKeyUnrestored => {
            nanocode_backend_codex::sim::Mutation::FactsCacheKeyUnrestored
        }
        _ => nanocode_backend_codex::sim::Mutation::None,
    });
    nanocode_backend_codex::client::sim::mutate(match mutation {
        ColdResumeWireMutation::CodexStoreFalseKeepsContinuation => {
            nanocode_backend_codex::client::sim::Mutation::StoreFalseKeepsContinuation
        }
        ColdResumeWireMutation::CodexCheckpointMissingNoFallback => {
            nanocode_backend_codex::client::sim::Mutation::CheckpointMissingNoFallback
        }
        _ => nanocode_backend_codex::client::sim::Mutation::None,
    });
    nanocode_backend_pi::sim::mutate(match mutation {
        ColdResumeWireMutation::PiCacheStateUnrestored => {
            nanocode_backend_pi::sim::Mutation::ResumeDropsOneHourCache
        }
        _ => nanocode_backend_pi::sim::Mutation::None,
    });
}

fn clear_mutations() {
    apply_mutation(ColdResumeWireMutation::None);
}

struct MeteredGates {
    inner: Arc<MemoryGates>,
    open_live_calls: AtomicU64,
    snapshot_hits: AtomicU64,
    live_scans: AtomicU64,
    put_snapshots: AtomicU64,
    gates_read: AtomicU64,
    min_seq_read: AtomicU64,
}

impl MeteredGates {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MemoryGates::new()),
            open_live_calls: AtomicU64::new(0),
            snapshot_hits: AtomicU64::new(0),
            live_scans: AtomicU64::new(0),
            put_snapshots: AtomicU64::new(0),
            gates_read: AtomicU64::new(0),
            min_seq_read: AtomicU64::new(u64::MAX),
        })
    }

    fn reset_read_window(&self) {
        self.open_live_calls.store(0, Ordering::Release);
        self.snapshot_hits.store(0, Ordering::Release);
        self.live_scans.store(0, Ordering::Release);
        self.gates_read.store(0, Ordering::Release);
        self.min_seq_read.store(u64::MAX, Ordering::Release);
    }

    fn record_seq(&self, seq: u64) {
        self.gates_read.fetch_add(1, Ordering::AcqRel);
        let mut cur = self.min_seq_read.load(Ordering::Acquire);
        while seq < cur {
            match self.min_seq_read.compare_exchange_weak(
                cur,
                seq,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

struct CountingLiveSink<'a> {
    meter: &'a MeteredGates,
    inner: &'a mut dyn LiveSink,
}

impl LiveSink for CountingLiveSink<'_> {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.inner.head(head)
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.meter.record_seq(seq);
        self.inner.gate(seq, record)
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.inner.template(digest, body)
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.inner.chunk(key, body)
    }
}

impl GateStore for MeteredGates {
    fn keeps_records(&self) -> bool {
        self.inner.keeps_records()
    }

    fn put_record<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_record(session, body)
    }

    fn put_record_fenced<'a>(
        &'a self,
        session: &'a Session,
        epoch: u64,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_record_fenced(session, epoch, body)
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        self.inner.records()
    }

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
        self.inner.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            self.live_scans.fetch_add(1, Ordering::AcqRel);
            let mut wrapped = CountingLiveSink {
                meter: self,
                inner: sink,
            };
            self.inner.live(session, &mut wrapped).await
        })
    }

    fn open_live<'a>(
        &'a self,
        session: &'a Session,
        snapshot: &'a mut dyn SnapshotSink,
        live: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<OpenedLive, StoreError>> {
        Box::pin(async move {
            self.open_live_calls.fetch_add(1, Ordering::AcqRel);
            let mut wrapped = CountingLiveSink {
                meter: self,
                inner: live,
            };
            let opened = self
                .inner
                .open_live(session, snapshot, &mut wrapped)
                .await?;
            match &opened {
                OpenedLive::Snapshot(_) => {
                    self.snapshot_hits.fetch_add(1, Ordering::AcqRel);
                }
                OpenedLive::Live(_, _) => {
                    self.live_scans.fetch_add(1, Ordering::AcqRel);
                }
                OpenedLive::Absent => {}
            }
            Ok(opened)
        })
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

    fn keeps_snapshots(&self) -> bool {
        self.inner.keeps_snapshots()
    }

    fn reads_snapshots(&self) -> bool {
        self.inner.reads_snapshots()
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.put_snapshots.fetch_add(1, Ordering::AcqRel);
            self.inner.put_snapshot(session, body).await
        })
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.snapshot(session)
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        rows: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            self.put_snapshots.fetch_add(1, Ordering::AcqRel);
            self.inner.put_snapshot_rows(session, rows).await
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.snapshot_rows(session, sink)
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.snapshot_rows_and_tip(session, sink)
    }
}

struct ExternalEffects;

impl nanocode_gates::Tools for ExternalEffects {
    fn effect(&self, _tool: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::External
    }
}

struct SpilledTool {
    payload: String,
}

impl nanocode::FunctionHandler for SpilledTool {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let out = self.payload.clone();
        Box::pin(async move { Ok(Value::String(out)) })
    }
}

fn direct_tools(seed: u64) -> Tools {
    let payload = format!("spilled-ledger-{seed}-{}", "X".repeat(2048));
    Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL_NAME,
            "Read the durable ledger entry",
            json!({"type": "object", "properties": {}}),
            Arc::new(SpilledTool { payload }),
        ))
        .build()
        .expect("direct tools build")
}

fn event_stream_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert("request-id", HeaderValue::from_static("req_sim"));
    headers
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers
}

async fn run_prompt(agent: &Agent, request_id: &str, text: &str) -> Result<String, String> {
    let turn = agent
        .prompt(PromptRequest::new(text).request_id(request_id))
        .await
        .map_err(|e| format!("prompt {request_id}: {e}"))?;
    let result = turn
        .result()
        .await
        .map_err(|e| format!("result {request_id}: {e}"))?;
    Ok(result.final_message)
}

fn open_gate_facts(
    gates: &Arc<MeteredGates>,
    extract: Arc<dyn nanocode_gates::Extract>,
) -> Arc<GateFacts> {
    Arc::new(GateFacts::new(GateConfig {
        store: Arc::clone(gates) as SharedGates,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: Default::default(),
            seen: Window::Turns(16),
            thinking: ThinkingRetention::Session,
        },
        extract,
        tools: Arc::new(ExternalEffects),
        workspace: None,
    }))
}

fn canonical_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn claude_sse_frame(start: Value, block: Value, delta: Value, stop: Value) -> String {
    let block_stop = r#"{"type":"content_block_stop","index":0}"#;
    let stop_event = r#"{"type":"message_stop"}"#;
    format!(
        "event: message_start\ndata: {start}\n\nevent: content_block_start\ndata: {block}\n\nevent: content_block_delta\ndata: {delta}\n\nevent: content_block_stop\ndata: {block_stop}\n\nevent: message_delta\ndata: {stop}\n\nevent: message_stop\ndata: {stop_event}\n\n"
    )
}

struct ClaudeMock {
    captured: Atom<Vec<Value>>,
    calls: AtomicU64,
    tool_on_call: AtomicU64,
    high_usage_on_call: AtomicU64,
    compaction_summary: String,
}

impl ClaudeMock {
    fn new(tool_on_call: u64, high_usage_on_call: u64, compaction_summary: String) -> Arc<Self> {
        Arc::new(Self {
            captured: Atom::new(Vec::new()),
            calls: AtomicU64::new(0),
            tool_on_call: AtomicU64::new(tool_on_call),
            high_usage_on_call: AtomicU64::new(high_usage_on_call),
            compaction_summary,
        })
    }

    fn bodies(&self) -> Vec<Value> {
        (*self.captured.get()).clone()
    }
}

struct ClaudeTransport(Arc<ClaudeMock>);

impl HttpTransport for ClaudeTransport {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let raw = request.body.as_bytes().to_vec();
            let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            self.0.captured.update(|list| list.push(parsed.clone()));
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let raw_str = String::from_utf8_lossy(&raw);
            let is_compaction = raw_str.contains(CLAUDE_COMPACTION_CUE)
                || raw_str.contains(COMPACTION_TRIGGER)
                || raw_str.contains("compact this conversation");
            let input_tokens = if self.0.high_usage_on_call.load(Ordering::Acquire) == call {
                180_000_u64
            } else {
                120_u64
            };
            let sse = if is_compaction {
                claude_sse_frame(
                    json!({"type":"message_start","message":{"id":format!("msg_cmp_{call}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":80,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":format!("<summary>{}</summary>", self.0.compaction_summary)}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}),
                )
            } else if self.0.tool_on_call.load(Ordering::Acquire) == call {
                let block = json!({"type":"tool_use","id":format!("toolu_crw_{call}"),"name":TOOL_NAME,"input":{}});
                claude_sse_frame(
                    json!({"type":"message_start","message":{"id":format!("msg_crw_{call}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":input_tokens,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":block}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}),
                )
            } else {
                claude_sse_frame(
                    json!({"type":"message_start","message":{"id":format!("msg_crw_{call}"),"type":"message","role":"assistant","model":CLAUDE_MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":input_tokens,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":format!("claude-ok-{call}")}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}),
                )
            };
            Ok(HttpResponse::new(
                StatusCode::OK,
                event_stream_headers(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

async fn build_claude_agent(
    seed: u64,
    session_id: &str,
    fresh: bool,
    direct: bool,
    gates: &Arc<MeteredGates>,
    mock: &Arc<ClaudeMock>,
    one_hour: bool,
    message_threads: bool,
    compact_window: Option<u64>,
) -> Result<Agent, String> {
    let extract = Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
        TOOL_NAME.to_owned(),
    ]));
    let facts = open_gate_facts(gates, extract);
    let client = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|e| format!("claude client: {e}"))?
    .with_transport(ClaudeTransport(Arc::clone(mock)));
    let harness = nanocode::ClaudeHarness::new(client)
        .direct_tools_for(move |_| direct)
        .configure(move |mut b| {
            if one_hour {
                b = b.cache_one_hour();
            }
            if message_threads {
                b = b.message_threads(true);
            }
            if let Some(window) = compact_window {
                b = b.auto_compact_window_tokens(window);
            }
            Ok(b)
        });
    let runtime = nanocode::Nanocode::builder()
        .runner_management(false)
        .gates(facts)
        .tools_factory(move |_| Ok(direct_tools(seed)))
        .claude(harness)
        .build()
        .map_err(|e| format!("claude runtime: {e}"))?;
    let (agent, _events) = if fresh {
        runtime
            .spawn()
            .session_id(session_id)
            .backend::<nanocode::Claude>()
            .model(nanocode::ClaudeModel::Haiku55)
            .build()
            .await
            .map_err(|e| format!("claude spawn: {e}"))?
    } else {
        runtime
            .open_session(session_id)
            .await
            .map_err(|e| format!("claude open: {e}"))?
    };
    Ok(agent)
}

fn check_claude_cache_ttl_one_hour(body: &Value) -> bool {
    body.get("cache_control")
        .and_then(|c| c.get("ttl"))
        .and_then(Value::as_str)
        == Some("1h")
}

async fn check_claude(seed: u64, stats: &mut ColdResumeWireStats) -> Result<u64, String> {
    let mut digest = FNV_OFFSET;
    let session = format!("0190f5a2-7c1e-7000-8000-{seed:012x}");
    let gates = MeteredGates::new();
    let mock = ClaudeMock::new(1, 0, format!("claude-summary-{seed}"));

    let w1 =
        build_claude_agent(seed, &session, true, true, &gates, &mock, true, false, None).await?;
    run_prompt(&w1, "cl-t1", &format!("first claude turn {seed}")).await?;
    run_prompt(&w1, "cl-t2", &format!("second claude turn {seed}")).await?;
    drop(w1);

    let before = mock.bodies();
    if before.len() < 3 {
        return Err(format!(
            "claude worker 1 expected >=3 requests, got {}",
            before.len()
        ));
    }
    let warm_req = before.last().unwrap().clone();
    if !check_claude_cache_ttl_one_hour(&warm_req) {
        return Err("claude warm request missing 1h cache_control".to_owned());
    }

    gates.reset_read_window();
    let w2 = build_claude_agent(
        seed, &session, false, true, &gates, &mock, false, false, None,
    )
    .await?;
    run_prompt(&w2, "cl-t3", &format!("cold resumed claude turn {seed}")).await?;
    drop(w2);
    stats.cold_resumes += 1;

    let after = mock.bodies();
    let cold_req = after.last().unwrap().clone();
    if warm_req.get("system") != cold_req.get("system") {
        return Err(format!(
            "claude cold resume mutated system prompt:\nwarm={}\ncold={}",
            canonical_json(warm_req.get("system").unwrap_or(&Value::Null)),
            canonical_json(cold_req.get("system").unwrap_or(&Value::Null))
        ));
    }
    if warm_req.get("tools") != cold_req.get("tools") {
        return Err("claude cold resume mutated tools prefix".to_owned());
    }
    let warm_msgs = warm_req
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("claude warm request missing messages")?;
    let cold_msgs = cold_req
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("claude cold request missing messages")?;
    if cold_msgs.len() < warm_msgs.len() + 2 {
        return Err(format!(
            "claude cold resume lost active history: warm={} cold={}",
            warm_msgs.len(),
            cold_msgs.len()
        ));
    }
    for (idx, warm_msg) in warm_msgs.iter().enumerate() {
        let mut w_strip = warm_msg.clone();
        let mut c_strip = cold_msgs[idx].clone();
        strip_cache_control(&mut w_strip);
        strip_cache_control(&mut c_strip);
        if w_strip != c_strip {
            return Err(format!(
                "claude cold resume prefix diverged at message {idx}:\nwarm={w_strip}\ncold={c_strip}"
            ));
        }
    }
    if !check_claude_cache_ttl_one_hour(&cold_req) {
        return Err(format!(
            "claude cold resume dropped 1h cache_control TTL: {}",
            canonical_json(cold_req.get("cache_control").unwrap_or(&Value::Null))
        ));
    }
    if gates.open_live_calls.load(Ordering::Acquire) == 0 {
        return Err("claude cold resume did not open GateLog via open_live".to_owned());
    }
    stats.claude_checks += 1;
    digest = fnv(digest, canonical_json(&cold_req).as_bytes());

    let dt_session = format!("0190f5a2-7c1e-7000-8003-{seed:012x}");
    let dt_gates = MeteredGates::new();
    let dt_mock = ClaudeMock::new(0, 0, format!("dt-summary-{seed}"));
    let dt1 = build_claude_agent(
        seed,
        &dt_session,
        true,
        false,
        &dt_gates,
        &dt_mock,
        false,
        false,
        None,
    )
    .await?;
    run_prompt(
        &dt1,
        "dt-t1",
        &format!("before midnight claude turn {seed}"),
    )
    .await?;
    drop(dt1);
    let dt_warm = dt_mock.bodies().last().unwrap().clone();
    if !canonical_json(dt_warm.get("system").unwrap_or(&Value::Null)).contains("Today's date: ") {
        return Err("claude system prompt missing Today's date".to_owned());
    }
    nanocode_platform::sleep(Duration::from_secs(25 * 3600)).await;
    let dt2 = build_claude_agent(
        seed,
        &dt_session,
        false,
        false,
        &dt_gates,
        &dt_mock,
        false,
        false,
        None,
    )
    .await?;
    run_prompt(&dt2, "dt-t2", &format!("after midnight claude turn {seed}")).await?;
    drop(dt2);
    stats.cold_resumes += 1;
    let midnight_req = dt_mock.bodies().last().unwrap().clone();
    let strip_cc = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    if strip_cc(dt_warm.get("system")) != strip_cc(midnight_req.get("system")) {
        return Err("claude midnight rollover across cold resume mutated system prompt".to_owned());
    }
    stats.claude_checks += 1;

    let mt_session = format!("0190f5a2-7c1e-7000-8001-{seed:012x}");
    let mt_gates = MeteredGates::new();
    let mt_mock = ClaudeMock::new(0, 0, format!("mt-summary-{seed}"));
    let mt1 = build_claude_agent(
        seed,
        &mt_session,
        true,
        true,
        &mt_gates,
        &mt_mock,
        false,
        true,
        None,
    )
    .await?;
    run_prompt(&mt1, "mt-t1", &format!("thread warm 1 {seed}")).await?;
    run_prompt(&mt1, "mt-t2", &format!("thread warm 2 {seed}")).await?;
    drop(mt1);
    let mt2 = build_claude_agent(
        seed,
        &mt_session,
        false,
        true,
        &mt_gates,
        &mt_mock,
        false,
        true,
        None,
    )
    .await?;
    run_prompt(&mt2, "mt-t3", &format!("thread cold 3 {seed}")).await?;
    drop(mt2);
    stats.cold_resumes += 1;
    let mt_bodies = mt_mock.bodies();
    if mt_bodies.len() != 3 {
        return Err(format!(
            "claude message_threads expected 3 requests, got {}",
            mt_bodies.len()
        ));
    }
    let mt_t1_prev = mt_bodies[0]
        .get("thread")
        .and_then(|t| t.get("previous_message_id"));
    let mt_t2_prev = mt_bodies[1]
        .get("thread")
        .and_then(|t| t.get("previous_message_id"));
    let mt_t3_prev = mt_bodies[2]
        .get("thread")
        .and_then(|t| t.get("previous_message_id"));
    if mt_t1_prev.is_some() {
        return Err(
            "claude message_threads turn 1 unexpectedly sent previous_message_id".to_owned(),
        );
    }
    if mt_t2_prev.is_none() {
        return Err("claude message_threads warm turn 2 missed previous_message_id".to_owned());
    }
    if mt_t3_prev.is_none() {
        return Err(
            "claude message_threads cold resume should restore previous_message_id".to_owned(),
        );
    }
    let mt_t3_msgs = mt_bodies[2]
        .get("messages")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if mt_t3_msgs >= 5 {
        return Err(format!(
            "claude message_threads cold resume expected incremental delta (<5 msgs), got {mt_t3_msgs}"
        ));
    }
    stats.claude_checks += 1;
    digest = fnv(digest, canonical_json(&mt_bodies[2]).as_bytes());

    let cmp_session = format!("0190f5a2-7c1e-7000-8002-{seed:012x}");
    let cmp_gates = MeteredGates::new();
    let sentinel = format!("CLAUDE_PRE_COMPACT_SENTINEL_{seed}");
    let summary_text = format!("CLAUDE_COMPACTED_SUMMARY_{seed}");
    let cmp_mock = ClaudeMock::new(0, 1, summary_text.clone());
    let cw1 = build_claude_agent(
        seed,
        &cmp_session,
        true,
        true,
        &cmp_gates,
        &cmp_mock,
        false,
        false,
        Some(50_000),
    )
    .await?;
    run_prompt(&cw1, "cmp-t1", &format!("keep secret {sentinel}")).await?;
    run_prompt(&cw1, "cmp-t2", &format!("trigger compact {seed}")).await?;
    drop(cw1);
    let cw2 = build_claude_agent(
        seed,
        &cmp_session,
        false,
        true,
        &cmp_gates,
        &cmp_mock,
        false,
        false,
        Some(50_000),
    )
    .await?;
    run_prompt(&cw2, "cmp-t3", &format!("post compact cold 1 {seed}")).await?;
    drop(cw2);
    stats.cold_resumes += 1;
    let post_cmp_1 = cmp_mock.bodies().last().unwrap().clone();
    let post_cmp_1_json = canonical_json(&post_cmp_1);
    if post_cmp_1_json.contains(&sentinel) {
        return Err("claude post-compaction cold resume leaked pre-compaction sentinel".to_owned());
    }
    if !post_cmp_1_json.contains(&summary_text) {
        return Err("claude post-compaction cold resume missing compacted summary".to_owned());
    }
    let cw3 = build_claude_agent(
        seed,
        &cmp_session,
        false,
        true,
        &cmp_gates,
        &cmp_mock,
        false,
        false,
        Some(50_000),
    )
    .await?;
    run_prompt(&cw3, "cmp-t4", &format!("post compact cold 2 {seed}")).await?;
    drop(cw3);
    stats.cold_resumes += 1;
    stats.compactions += 1;
    let post_cmp_2 = cmp_mock.bodies().last().unwrap().clone();
    if post_cmp_1.get("system") != post_cmp_2.get("system")
        || post_cmp_1.get("tools") != post_cmp_2.get("tools")
    {
        return Err("claude post-compaction second cold resume drifted system/tools".to_owned());
    }
    let c1_msgs = post_cmp_1
        .get("messages")
        .and_then(Value::as_array)
        .unwrap();
    let c2_msgs = post_cmp_2
        .get("messages")
        .and_then(Value::as_array)
        .unwrap();
    for (idx, m1) in c1_msgs.iter().enumerate() {
        let mut a = m1.clone();
        let mut b = c2_msgs[idx].clone();
        strip_cache_control(&mut a);
        strip_cache_control(&mut b);
        if a != b {
            return Err(format!("claude post-compaction prefix drifted at {idx}"));
        }
    }
    stats.claude_checks += 1;
    digest = fnv(digest, post_cmp_1_json.as_bytes());

    Ok(digest)
}

fn strip_cache_control(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            for v in map.values_mut() {
                strip_cache_control(v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_cache_control(v);
            }
        }
        _ => {}
    }
}

struct CodexMock {
    captured: Atom<Vec<Value>>,
    calls: AtomicU64,
    tool_on_call: AtomicU64,
    reject_next_previous_id: AtomicBool,
    seed: u64,
}

impl CodexMock {
    fn new(seed: u64, tool_on_call: u64) -> Arc<Self> {
        Arc::new(Self {
            captured: Atom::new(Vec::new()),
            calls: AtomicU64::new(0),
            tool_on_call: AtomicU64::new(tool_on_call),
            reject_next_previous_id: AtomicBool::new(false),
            seed,
        })
    }

    fn bodies(&self) -> Vec<Value> {
        (*self.captured.get()).clone()
    }
}

struct CodexLayer(Arc<CodexMock>);

impl nanocode::http::Layer for CodexLayer {
    fn send<'a>(
        &'a self,
        request: Request,
        _next: nanocode::http::Next<'a>,
    ) -> BoxFuture<'a, Result<Response, LayerError>> {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            self.0.captured.update(|list| list.push(parsed.clone()));
            if parsed.get("previous_response_id").is_some()
                && self.0.reject_next_previous_id.swap(false, Ordering::AcqRel)
            {
                let err_body = json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "previous_response_not_found",
                        "message": "Previous response not found"
                    }
                })
                .to_string()
                .into_bytes();
                return Ok(Response::new(
                    StatusCode::BAD_REQUEST,
                    json_headers(),
                    Box::pin(nanocode_sync::stream::once(async move { Ok(err_body) })),
                ));
            }
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let id = format!("resp_crw_{}_{call}", self.0.seed);
            let compacting = String::from_utf8_lossy(&body).contains(COMPACTION_TRIGGER);
            let mut events = vec![json!({"type": "response.created", "response": {"id": id}})];
            if compacting {
                events.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "compaction",
                        "id": format!("cmp_crw_{}_{call}", self.0.seed),
                        "encrypted_content": format!("CODEX_COMPACTED_{}_{call}", self.0.seed)
                    }
                }));
            } else if self.0.tool_on_call.load(Ordering::Acquire) == call {
                events.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "reasoning",
                        "id": format!("rs_crw_{}_{call}", self.0.seed),
                        "summary": [{"type": "summary_text", "text": "inspecting"}],
                        "encrypted_content": format!("ENC_REASONING_{}_{call}", self.0.seed)
                    }
                }));
                events.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {
                        "type": "function_call",
                        "id": format!("fc_crw_{}_{call}", self.0.seed),
                        "call_id": format!("call_crw_{}_{call}", self.0.seed),
                        "name": TOOL_NAME,
                        "arguments": "{}"
                    }
                }));
            } else {
                events.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "type": "message",
                        "id": format!("msg_crw_{}_{call}", self.0.seed),
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": format!("codex-ok-{call}")}]
                    }
                }));
            }
            events.push(json!({
                "type": "response.completed",
                "response": {
                    "id": id,
                    "status": "completed",
                    "output": [],
                    "usage": {"input_tokens": 100, "output_tokens": 10, "total_tokens": 110}
                }
            }));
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
            Ok(Response::new(
                StatusCode::OK,
                event_stream_headers(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

async fn build_codex_agent(
    seed: u64,
    session_id: &str,
    fresh: bool,
    gates: &Arc<MeteredGates>,
    mock: &Arc<CodexMock>,
    stored: bool,
) -> Result<Agent, String> {
    let extract = Arc::new(nanocode_backend_codex::durability::CodexExtract::new(
        false,
        vec![TOOL_NAME.to_owned()],
    ));
    let facts = open_gate_facts(gates, extract);
    let model = if stored {
        nanocode::codex::Model::Custom(nanocode::CustomModel::new(CODEX_STORED_MODEL))
    } else {
        nanocode::codex::Model::Luna
    };
    let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(BASE_URL)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexLayer(Arc::clone(mock)))
        .model(model.clone())
        .store(stored)
        .build()
        .map_err(|e| format!("openai client: {e}"))?;
    let runtime = nanocode::Nanocode::builder()
        .runner_management(false)
        .gates(facts)
        .tools_factory(move |_| Ok(direct_tools(seed)))
        .workspace(std::env::temp_dir())
        .openai(
            nanocode::CodexHarness::new(openai)
                .direct_tools_for(|_| true)
                .configure(move |b| {
                    if fresh {
                        Ok(b.prompt_cache_key(format!("crw-cache-key-{seed}-{stored}")))
                    } else {
                        Ok(b)
                    }
                }),
        )
        .build()
        .map_err(|e| format!("codex runtime: {e}"))?;
    let (agent, _events) = if fresh {
        runtime
            .spawn()
            .session_id(session_id)
            .backend::<nanocode::Codex>()
            .model(model)
            .build()
            .await
            .map_err(|e| format!("codex spawn: {e}"))?
    } else {
        runtime
            .open_session(session_id)
            .await
            .map_err(|e| format!("codex open: {e}"))?
    };
    Ok(agent)
}

async fn check_codex_stateless(seed: u64, stats: &mut ColdResumeWireStats) -> Result<u64, String> {
    let mut digest = FNV_OFFSET;
    let session = format!("0190f5a2-7c1e-7000-8010-{seed:012x}");
    let gates = MeteredGates::new();
    let mock = CodexMock::new(seed, 1);
    let sentinel = format!("CODEX_PRE_COMPACT_SENTINEL_{seed}");

    let w1 = build_codex_agent(seed, &session, true, &gates, &mock, false).await?;
    run_prompt(&w1, "cx-s1", &format!("first codex stateless {sentinel}")).await?;
    run_prompt(&w1, "cx-s2", &format!("second codex stateless {seed}")).await?;
    drop(w1);

    let warm = mock.bodies().last().unwrap().clone();
    let warm_key = warm
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .ok_or("codex stateless warm request missing prompt_cache_key")?
        .to_owned();
    if warm.get("store").and_then(Value::as_bool) != Some(false) {
        return Err("codex stateless warm request did not set store=false".to_owned());
    }

    gates.reset_read_window();
    let w2 = build_codex_agent(seed, &session, false, &gates, &mock, false).await?;
    run_prompt(
        &w2,
        "cx-s3",
        &format!("cold resumed codex stateless {seed}"),
    )
    .await?;
    drop(w2);
    stats.cold_resumes += 1;

    let cold = mock.bodies().last().unwrap().clone();
    if cold.get("previous_response_id").is_some() {
        return Err("codex store=false cold resume leaked previous_response_id".to_owned());
    }
    let cold_key = cold
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if cold_key != warm_key {
        return Err(format!(
            "codex store=false cold resume changed prompt_cache_key: warm={warm_key} cold={cold_key}"
        ));
    }
    if warm.get("instructions") != cold.get("instructions")
        || warm.get("tools") != cold.get("tools")
    {
        return Err("codex store=false cold resume mutated instructions or tools".to_owned());
    }
    let warm_input = warm
        .get("input")
        .and_then(Value::as_array)
        .ok_or("codex warm missing input array")?;
    let cold_input = cold
        .get("input")
        .and_then(Value::as_array)
        .ok_or("codex cold missing input array")?;
    if cold_input.len() < warm_input.len() + 2 {
        return Err(format!(
            "codex store=false cold resume truncated active input: warm={} cold={}",
            warm_input.len(),
            cold_input.len()
        ));
    }
    for (idx, item) in warm_input.iter().enumerate() {
        if &cold_input[idx] != item {
            return Err(format!(
                "codex store=false cold resume prefix diverged at input[{idx}]:\nwarm={item}\ncold={}",
                cold_input[idx]
            ));
        }
    }
    let cold_json = canonical_json(&cold);
    if !cold_json.contains(&format!("ENC_REASONING_{seed}_1")) {
        return Err("codex store=false cold resume dropped reasoning.encrypted_content".to_owned());
    }
    stats.codex_stateless_checks += 1;
    digest = fnv(digest, cold_json.as_bytes());

    let w3 = build_codex_agent(seed, &session, false, &gates, &mock, false).await?;
    w3.compact()
        .await
        .map_err(|e| format!("codex compact: {e}"))?;
    drop(w3);
    stats.compactions += 1;

    let w4 = build_codex_agent(seed, &session, false, &gates, &mock, false).await?;
    run_prompt(&w4, "cx-s4", &format!("post compact codex 1 {seed}")).await?;
    drop(w4);
    stats.cold_resumes += 1;
    let post1 = mock.bodies().last().unwrap().clone();
    let post1_json = canonical_json(&post1);
    if post1_json.contains(&format!("spilled-ledger-{seed}-"))
        || post1_json.contains(&format!("ENC_REASONING_{seed}_1"))
    {
        return Err(
            "codex post-compaction cold resume leaked pre-compaction tool/reasoning items"
                .to_owned(),
        );
    }
    let _ = &sentinel;
    if !post1_json.contains(&format!("CODEX_COMPACTED_{seed}_")) {
        return Err(
            "codex post-compaction cold resume missing compaction encrypted_content".to_owned(),
        );
    }

    let w5 = build_codex_agent(seed, &session, false, &gates, &mock, false).await?;
    run_prompt(&w5, "cx-s5", &format!("post compact codex 2 {seed}")).await?;
    drop(w5);
    stats.cold_resumes += 1;
    let post2 = mock.bodies().last().unwrap().clone();
    let p1_in = post1.get("input").and_then(Value::as_array).unwrap();
    let p2_in = post2.get("input").and_then(Value::as_array).unwrap();
    if p2_in.len() < p1_in.len() + 2 {
        return Err("codex post-compaction second cold resume lost compacted history".to_owned());
    }
    for (idx, item) in p1_in.iter().enumerate() {
        if &p2_in[idx] != item {
            return Err(format!(
                "codex post-compaction prefix diverged at input[{idx}]"
            ));
        }
    }
    stats.codex_stateless_checks += 1;
    digest = fnv(digest, post1_json.as_bytes());

    Ok(digest)
}

async fn check_codex_stateful(seed: u64, stats: &mut ColdResumeWireStats) -> Result<u64, String> {
    let mut digest = FNV_OFFSET;
    let session = format!("0190f5a2-7c1e-7000-8011-{seed:012x}");
    let gates = MeteredGates::new();
    let mock = CodexMock::new(seed, 0);
    let turn1_marker = format!("CODEX_STATEFUL_T1_{seed}");

    let w1 = build_codex_agent(seed, &session, true, &gates, &mock, true).await?;
    run_prompt(&w1, "cx-st1", &format!("stateful turn 1 {turn1_marker}")).await?;
    run_prompt(&w1, "cx-st2", &format!("stateful turn 2 {seed}")).await?;
    drop(w1);

    let first_bodies = mock.bodies();
    let warm_key = first_bodies[0]
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .ok_or("codex stateful turn 1 missing prompt_cache_key")?
        .to_owned();

    let w2 = build_codex_agent(seed, &session, false, &gates, &mock, true).await?;
    run_prompt(&w2, "cx-st3", &format!("stateful cold delta {seed}")).await?;
    drop(w2);
    stats.cold_resumes += 1;

    let delta_req = mock.bodies().last().unwrap().clone();
    if delta_req.get("store").and_then(Value::as_bool) != Some(true) {
        return Err("codex stateful cold resume did not set store=true".to_owned());
    }
    let expected_prev = format!("resp_crw_{seed}_2");
    if delta_req
        .get("previous_response_id")
        .and_then(Value::as_str)
        != Some(expected_prev.as_str())
    {
        return Err(format!(
            "codex stateful cold resume did not send previous_response_id={expected_prev}"
        ));
    }
    if delta_req.get("prompt_cache_key").and_then(Value::as_str) != Some(warm_key.as_str()) {
        return Err("codex stateful cold resume changed prompt_cache_key".to_owned());
    }
    if canonical_json(&delta_req).contains(&turn1_marker) {
        return Err(
            "codex stateful cold resume resent turn 1 instead of incremental delta".to_owned(),
        );
    }
    stats.codex_stateful_checks += 1;
    digest = fnv(digest, canonical_json(&delta_req).as_bytes());

    let before_fallback = mock.bodies().len();
    mock.reject_next_previous_id.store(true, Ordering::Release);
    let w3 = build_codex_agent(seed, &session, false, &gates, &mock, true).await?;
    run_prompt(&w3, "cx-st4", &format!("stateful expired fallback {seed}")).await?;
    drop(w3);
    stats.cold_resumes += 1;

    let all = mock.bodies();
    if all.len() != before_fallback + 2 {
        return Err(format!(
            "codex expired previous_response_id expected 2 wire attempts (rejected delta + full fallback), got {}",
            all.len().saturating_sub(before_fallback)
        ));
    }
    let rejected = &all[before_fallback];
    let fallback = &all[before_fallback + 1];
    if rejected.get("previous_response_id").is_none() {
        return Err("codex first attempt before fallback missing previous_response_id".to_owned());
    }
    if fallback.get("previous_response_id").is_some() {
        return Err("codex fallback retry still sent previous_response_id".to_owned());
    }
    if fallback.get("prompt_cache_key").and_then(Value::as_str) != Some(warm_key.as_str()) {
        return Err("codex fallback retry changed prompt_cache_key".to_owned());
    }
    let fallback_json = canonical_json(fallback);
    if !fallback_json.contains(&turn1_marker) {
        return Err(
            "codex fallback retry did not replay full active window from turn 1".to_owned(),
        );
    }
    stats.codex_stateful_checks += 1;
    digest = fnv(digest, fallback_json.as_bytes());

    Ok(digest)
}

struct GeminiMock {
    captured: Atom<Vec<Value>>,
    calls: AtomicU64,
    tool_on_call: AtomicU64,
    high_tokens_on_call: AtomicU64,
    seed: u64,
    summary_text: String,
}

impl GeminiMock {
    fn new(
        seed: u64,
        tool_on_call: u64,
        high_tokens_on_call: u64,
        summary_text: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            captured: Atom::new(Vec::new()),
            calls: AtomicU64::new(0),
            tool_on_call: AtomicU64::new(tool_on_call),
            high_tokens_on_call: AtomicU64::new(high_tokens_on_call),
            seed,
            summary_text,
        })
    }

    fn bodies(&self) -> Vec<Value> {
        (*self.captured.get()).clone()
    }
}

struct GeminiSender(Arc<GeminiMock>);

impl Sender for GeminiSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, LayerError>> {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            self.0.captured.update(|list| list.push(parsed.clone()));
            let call = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let raw_str = String::from_utf8_lossy(&body);
            let is_compaction = raw_str.contains(GEMINI_COMPACTION_CUE);
            let prompt_tokens = if self.0.high_tokens_on_call.load(Ordering::Acquire) == call {
                600_000_u64
            } else {
                120_u64
            };
            let parts = if is_compaction {
                json!([{"text": self.0.summary_text}])
            } else if self.0.tool_on_call.load(Ordering::Acquire) == call {
                json!([
                    {"thought": true, "text": "thinking", "thoughtSignature": "QUJDRA=="},
                    {"functionCall": {"name": TOOL_NAME, "args": {}}}
                ])
            } else {
                json!([
                    {"thought": true, "text": "reasoning", "thoughtSignature": "QUJDRA=="},
                    {"text": format!("ag-ok-{}-{call}", self.0.seed)}
                ])
            };
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": prompt_tokens, "candidatesTokenCount": 15, "totalTokenCount": prompt_tokens + 15},
                "modelVersion": GEMINI_MODEL
            });
            let sse = format!("data: {chunk}\n\n");
            Ok(Response::new(
                StatusCode::OK,
                event_stream_headers(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

async fn build_antigravity_agent(
    seed: u64,
    session_id: &str,
    fresh: bool,
    gates: &Arc<MeteredGates>,
    mock: &Arc<GeminiMock>,
) -> Result<Agent, String> {
    let extract = Arc::new(nanocode_backend_antigravity::AntigravityExtract::new(vec![
        TOOL_NAME.to_owned(),
    ]));
    let facts = open_gate_facts(gates, extract);
    let runtime = nanocode::Nanocode::builder()
        .runner_management(false)
        .gates(facts)
        .tools_factory(move |_| Ok(direct_tools(seed)))
        .workspace(std::env::temp_dir())
        .google(
            nanocode::antigravity::AntigravityHarness::new()
                .direct_tools_for(|_| true)
                .endpoint(nanocode::antigravity::Endpoint {
                    base_url: "http://model.sim".to_owned(),
                    auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
                    user_agent: "sim".to_owned(),
                    route: nanocode::antigravity::Route::GeminiApi,
                    notice: None,
                })
                .sender(Arc::new(GeminiSender(Arc::clone(mock))))
                .app_data(std::env::temp_dir().join("nanocode-sim-crw-ag")),
        )
        .build()
        .map_err(|e| format!("ag runtime: {e}"))?;
    let (agent, _events) = if fresh {
        runtime
            .spawn()
            .session_id(session_id)
            .backend::<crate::antigravitydurable::Gemini>()
            .model(GEMINI_MODEL)
            .build()
            .await
            .map_err(|e| format!("ag spawn: {e}"))?
    } else {
        runtime
            .open_session(session_id)
            .await
            .map_err(|e| format!("ag open: {e}"))?
    };
    Ok(agent)
}

async fn check_antigravity(seed: u64, stats: &mut ColdResumeWireStats) -> Result<u64, String> {
    let mut digest = FNV_OFFSET;
    let session = format!("0190f5a2-7c1e-7000-8020-{seed:012x}");
    let gates = MeteredGates::new();
    let sentinel = format!("AG_PRE_COMPACT_SENTINEL_{seed}");
    let summary_text = format!("AG_COMPACTED_SUMMARY_{seed}");
    let mock = GeminiMock::new(seed, 1, 0, summary_text.clone());

    let w1 = build_antigravity_agent(seed, &session, true, &gates, &mock).await?;
    run_prompt(&w1, "ag-t1", &format!("first ag turn {sentinel}")).await?;
    run_prompt(&w1, "ag-t2", &format!("second ag turn {seed}")).await?;
    drop(w1);

    let warm = mock.bodies().last().unwrap().clone();
    gates.reset_read_window();
    let w2 = build_antigravity_agent(seed, &session, false, &gates, &mock).await?;
    run_prompt(&w2, "ag-t3", &format!("cold ag turn {seed}")).await?;
    w2.compact().await.map_err(|e| format!("ag compact: {e}"))?;
    drop(w2);
    stats.cold_resumes += 1;

    let bodies = mock.bodies();
    let cold = bodies[3].clone();
    if warm.get("systemInstruction") != cold.get("systemInstruction")
        || warm.get("tools") != cold.get("tools")
    {
        return Err("antigravity cold resume mutated systemInstruction or tools".to_owned());
    }
    let warm_contents = warm
        .get("contents")
        .and_then(Value::as_array)
        .ok_or("antigravity warm missing contents")?;
    let cold_contents = cold
        .get("contents")
        .and_then(Value::as_array)
        .ok_or("antigravity cold missing contents")?;
    if cold_contents.len() < warm_contents.len() + 2 {
        return Err("antigravity cold resume lost active contents".to_owned());
    }
    for (idx, item) in warm_contents.iter().enumerate() {
        if &cold_contents[idx] != item {
            return Err(format!(
                "antigravity cold resume contents diverged at {idx}"
            ));
        }
    }
    let cold_json = canonical_json(&cold);
    if !cold_json.contains("QUJDRA==") {
        return Err("antigravity cold resume dropped thoughtSignature".to_owned());
    }
    stats.antigravity_checks += 1;
    digest = fnv(digest, cold_json.as_bytes());

    let w3 = build_antigravity_agent(seed, &session, false, &gates, &mock).await?;
    run_prompt(&w3, "ag-t4", &format!("post compact ag 1 {seed}")).await?;
    drop(w3);
    stats.cold_resumes += 1;
    stats.compactions += 1;
    let post1 = mock.bodies().last().unwrap().clone();
    let post1_json = canonical_json(&post1);
    if post1_json.contains(&format!("spilled-ledger-{seed}-"))
        || post1_json.contains(&format!("ag-ok-{seed}-2"))
    {
        return Err(
            "antigravity post-compaction cold resume leaked pre-compaction tool/assistant turns"
                .to_owned(),
        );
    }
    let _ = &sentinel;
    if !post1_json.contains(&summary_text) {
        return Err("antigravity post-compaction cold resume missing summary".to_owned());
    }

    let w4 = build_antigravity_agent(seed, &session, false, &gates, &mock).await?;
    run_prompt(&w4, "ag-t5", &format!("post compact ag 2 {seed}")).await?;
    drop(w4);
    stats.cold_resumes += 1;
    let post2 = mock.bodies().last().unwrap().clone();
    let p1_c = post1.get("contents").and_then(Value::as_array).unwrap();
    let p2_c = post2.get("contents").and_then(Value::as_array).unwrap();
    for (idx, item) in p1_c.iter().enumerate() {
        if &p2_c[idx] != item {
            return Err(format!(
                "antigravity post-compaction prefix drifted at {idx}"
            ));
        }
    }
    stats.antigravity_checks += 1;
    digest = fnv(digest, post1_json.as_bytes());

    Ok(digest)
}

struct PiMemFiles {
    files: Atom<BTreeMap<PathBuf, Vec<u8>>>,
}

impl PiMemFiles {
    fn new() -> Self {
        Self {
            files: Atom::new(BTreeMap::new()),
        }
    }
}

impl FileHost for PiMemFiles {
    fn read<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let map = self.files.get();
            map.get(path)
                .map(|bytes| String::from_utf8(bytes.clone()).map_err(|e| e.to_string()))
                .transpose()
        })
    }

    fn write<'a>(
        &'a self,
        path: &'a Path,
        content: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        let path = path.to_path_buf();
        let bytes = content.as_bytes().to_vec();
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.insert(path, bytes);
            self.files.set(map);
            Ok(())
        })
    }

    fn remove<'a>(&'a self, path: &'a Path) -> ProcessFuture<'a, Result<(), String>> {
        let path = path.to_path_buf();
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.remove(&path);
            self.files.set(map);
            Ok(())
        })
    }

    fn append<'a>(
        &'a self,
        path: &'a Path,
        contents: &'a str,
    ) -> ProcessFuture<'a, Result<(), String>> {
        let path = path.to_path_buf();
        let bytes = contents.as_bytes().to_vec();
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.entry(path).or_default().extend_from_slice(&bytes);
            self.files.set(map);
            Ok(())
        })
    }

    fn read_bytes<'a>(
        &'a self,
        path: &'a Path,
    ) -> ProcessFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move { Ok(self.files.get().get(path).cloned()) })
    }

    fn write_bytes<'a>(
        &'a self,
        path: &'a Path,
        bytes: &'a [u8],
    ) -> ProcessFuture<'a, Result<(), String>> {
        let path = path.to_path_buf();
        let bytes = bytes.to_vec();
        Box::pin(async move {
            let mut map = (*self.files.get()).clone();
            map.insert(path, bytes);
            self.files.set(map);
            Ok(())
        })
    }
}

struct PiMockShell;

impl ShellExecutor for PiMockShell {
    fn execute<'a>(
        &'a self,
        _request: ExecCommand,
        _workspace: &'a Path,
    ) -> ProcessFuture<'a, ExecCommandResult> {
        Box::pin(async {
            let mut out = ExecCommandResult::failed(Duration::ZERO, String::new());
            out.error = None;
            out.exit_code = Some(0);
            out
        })
    }

    fn write_stdin(&self, _request: WriteStdin) -> ProcessFuture<'_, ExecCommandResult> {
        Box::pin(async { ExecCommandResult::failed(Duration::ZERO, String::new()) })
    }

    fn terminate_all(&self) -> ProcessFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct ScriptedSender {
    replies: Atom<Vec<String>>,
    captured: Atom<Vec<Value>>,
}

impl ScriptedSender {
    fn new(replies: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            replies: Atom::new(replies),
            captured: Atom::new(Vec::new()),
        })
    }

    fn bodies(&self) -> Vec<Value> {
        (*self.captured.get()).clone()
    }
}

impl Sender for ScriptedSender {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, LayerError>> {
        Box::pin(async move {
            if let Some(bytes) = request.body.as_bytes()
                && let Ok(parsed) = serde_json::from_slice::<Value>(bytes)
            {
                self.captured.update(|list| list.push(parsed.clone()));
            }
            let sse = self.replies.update(|list| {
                if list.is_empty() {
                    String::new()
                } else {
                    list.remove(0)
                }
            });
            Ok(Response::new(
                StatusCode::OK,
                event_stream_headers(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

async fn build_pi_agent(
    session_id: &str,
    fresh: bool,
    model: &str,
    gates: &Arc<MeteredGates>,
    sender: &Arc<ScriptedSender>,
    cache_retention: Option<CacheRetention>,
) -> Result<Agent, String> {
    let extract = Arc::new(PiExtract::new(
        ["read", "bash", "edit", "write"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    ));
    let facts = open_gate_facts(gates, extract);
    let tools = host_tools(
        PathBuf::from("/workspace"),
        Arc::new(PiMemFiles::new()),
        Arc::new(PiMockShell),
    )
    .map_err(|e| format!("pi tools: {e}"))?;
    let mut harness = PiHarness::new()
        .anthropic(AnthropicEndpoint {
            base_url: "https://sim.anthropic.local".to_owned(),
            api_key: Some("sim-anth-key".to_owned()),
            subscription: false,
        })
        .anthropic_sender(Arc::clone(sender) as Arc<dyn Sender>)
        .openai(OpenAiEndpoint {
            base_url: "https://sim.openai.local/v1".to_owned(),
            api_key: Some("sim-oai-key".to_owned()),
            subscription: false,
            model_prefix: None,
        })
        .google(GoogleEndpoint {
            base_url: "https://sim.google.local/v1beta".to_owned(),
            api_key: Some("sim-google-key".to_owned()),
        })
        .google_sender(Arc::clone(sender) as Arc<dyn Sender>)
        .sender(Arc::clone(sender) as Arc<dyn Sender>)
        .workspace("/workspace")
        .tools(tools);
    if let Some(retention) = cache_retention {
        harness = harness.cache_retention(retention);
    }
    let runtime = nanocode::Nanocode::builder()
        .runner_management(false)
        .gates(facts)
        .pi(harness)
        .for_backend::<nanocode::pi::Pi>()
        .model(model.to_owned())
        .workspace("/workspace")
        .build()
        .map_err(|e| format!("pi runtime: {e}"))?;
    let (agent, _events) = if fresh {
        runtime
            .spawn()
            .session_id(session_id)
            .build()
            .await
            .map_err(|e| format!("pi spawn: {e}"))?
    } else {
        runtime
            .open_session(session_id)
            .await
            .map_err(|e| format!("pi open: {e}"))?
    };
    Ok(agent)
}

fn pi_anth_sse(id: &str, text: &str) -> String {
    claude_sse_frame(
        json!({"type":"message_start","message":{"id":id,"type":"message","role":"assistant","model":PI_ANTHROPIC_MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":100,"cache_read_input_tokens":50,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}),
    )
}

fn pi_oai_sse(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"model":PI_OPENAI_MODEL,"status":"completed","usage":{"input_tokens":60,"input_tokens_details":{"cached_tokens":20},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":0}}}}),
    )
}

fn pi_google_sse(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"modelVersion":PI_GOOGLE_MODEL,"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"plan","thoughtSignature":"QUJDRA=="},{"text":text}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":90,"cachedContentTokenCount":30,"candidatesTokenCount":10,"thoughtsTokenCount":4}})
    )
}

fn pi_anth_has_1h_ttl(body: &Value) -> bool {
    canonical_json(body).contains("\"ttl\":\"1h\"")
}

async fn check_pi(seed: u64, stats: &mut ColdResumeWireStats) -> Result<u64, String> {
    let mut digest = FNV_OFFSET;

    let anth_session = format!("0190f5a2-7c1e-7000-8030-{seed:012x}");
    let anth_gates = MeteredGates::new();
    let anth_sender = ScriptedSender::new(vec![
        pi_anth_sse("pmsg_1", "pi-anth-1"),
        pi_anth_sse("pmsg_2", "pi-anth-2"),
        pi_anth_sse("pmsg_3", "pi-anth-3"),
    ]);
    let pa1 = build_pi_agent(
        &anth_session,
        true,
        PI_ANTHROPIC_MODEL,
        &anth_gates,
        &anth_sender,
        Some(CacheRetention::Long),
    )
    .await?;
    run_prompt(&pa1, "pa-t1", &format!("pi anth turn 1 {seed}")).await?;
    drop(pa1);

    nanocode_platform::sleep(Duration::from_secs(360)).await;
    let pa2 = build_pi_agent(
        &anth_session,
        false,
        PI_ANTHROPIC_MODEL,
        &anth_gates,
        &anth_sender,
        None,
    )
    .await?;
    run_prompt(&pa2, "pa-t2", &format!("pi anth turn 2 after idle {seed}")).await?;
    drop(pa2);
    stats.cold_resumes += 1;

    nanocode_platform::sleep(Duration::from_secs(10)).await;
    let pa3 = build_pi_agent(
        &anth_session,
        false,
        PI_ANTHROPIC_MODEL,
        &anth_gates,
        &anth_sender,
        None,
    )
    .await?;
    run_prompt(
        &pa3,
        "pa-t3",
        &format!("pi anth turn 3 cold stay 1h {seed}"),
    )
    .await?;
    drop(pa3);
    stats.cold_resumes += 1;

    let pa_bodies = anth_sender.bodies();
    if pa_bodies.len() != 3 {
        return Err(format!(
            "pi anthropic expected 3 requests, got {}",
            pa_bodies.len()
        ));
    }
    if !pi_anth_has_1h_ttl(&pa_bodies[0]) {
        return Err("pi anthropic turn 1 with CacheRetention::Long missed 1h ttl".to_owned());
    }
    if !pi_anth_has_1h_ttl(&pa_bodies[1]) {
        return Err("pi anthropic turn 2 dropped 1h ttl after cold resume".to_owned());
    }
    if !pi_anth_has_1h_ttl(&pa_bodies[2]) {
        return Err("pi anthropic turn 3 dropped 1h ttl on subsequent cold resume".to_owned());
    }
    let mut s1 = pa_bodies[1].get("system").cloned().unwrap_or(Value::Null);
    let mut s2 = pa_bodies[2].get("system").cloned().unwrap_or(Value::Null);
    strip_cache_control(&mut s1);
    strip_cache_control(&mut s2);
    if s1 != s2 || pa_bodies[1].get("tools") != pa_bodies[2].get("tools") {
        return Err("pi anthropic cold resume drifted system/tools prefix".to_owned());
    }
    stats.pi_checks += 1;
    digest = fnv(digest, canonical_json(&pa_bodies[2]).as_bytes());

    let oai_session = format!("0190f5a2-7c1e-7000-8031-{seed:012x}");
    let oai_gates = MeteredGates::new();
    let oai_sender = ScriptedSender::new(vec![
        pi_oai_sse("pi-oai-1"),
        pi_oai_sse("pi-oai-2"),
        pi_oai_sse("pi-oai-3"),
    ]);
    let po1 = build_pi_agent(
        &oai_session,
        true,
        PI_OPENAI_MODEL,
        &oai_gates,
        &oai_sender,
        None,
    )
    .await?;
    run_prompt(&po1, "po-t1", &format!("pi openai turn 1 {seed}")).await?;
    run_prompt(&po1, "po-t2", &format!("pi openai turn 2 {seed}")).await?;
    drop(po1);
    let po2 = build_pi_agent(
        &oai_session,
        false,
        PI_OPENAI_MODEL,
        &oai_gates,
        &oai_sender,
        None,
    )
    .await?;
    run_prompt(&po2, "po-t3", &format!("pi openai cold turn 3 {seed}")).await?;
    drop(po2);
    stats.cold_resumes += 1;

    let po_bodies = oai_sender.bodies();
    if po_bodies.len() != 3 {
        return Err(format!(
            "pi openai expected 3 requests, got {}",
            po_bodies.len()
        ));
    }
    let po_warm = &po_bodies[1];
    let po_cold = &po_bodies[2];
    if po_cold.get("store").and_then(Value::as_bool) != Some(false) {
        return Err("pi openai cold resume did not set store=false".to_owned());
    }
    if po_warm.get("prompt_cache_key") != po_cold.get("prompt_cache_key") {
        return Err("pi openai cold resume changed prompt_cache_key".to_owned());
    }
    if po_warm.get("instructions") != po_cold.get("instructions")
        || po_warm.get("tools") != po_cold.get("tools")
    {
        return Err("pi openai cold resume mutated instructions or tools".to_owned());
    }
    let po_w_in = po_warm.get("input").and_then(Value::as_array).unwrap();
    let po_c_in = po_cold.get("input").and_then(Value::as_array).unwrap();
    for (idx, item) in po_w_in.iter().enumerate() {
        if &po_c_in[idx] != item {
            return Err(format!("pi openai cold resume input diverged at {idx}"));
        }
    }
    stats.pi_checks += 1;
    digest = fnv(digest, canonical_json(po_cold).as_bytes());

    let g_session = format!("0190f5a2-7c1e-7000-8032-{seed:012x}");
    let g_gates = MeteredGates::new();
    let g_sender = ScriptedSender::new(vec![
        pi_google_sse("pi-g-1"),
        pi_google_sse("pi-g-2"),
        pi_google_sse("pi-g-3"),
    ]);
    let pg1 = build_pi_agent(&g_session, true, PI_GOOGLE_MODEL, &g_gates, &g_sender, None).await?;
    run_prompt(&pg1, "pg-t1", &format!("pi google turn 1 {seed}")).await?;
    run_prompt(&pg1, "pg-t2", &format!("pi google turn 2 {seed}")).await?;
    drop(pg1);
    let pg2 = build_pi_agent(
        &g_session,
        false,
        PI_GOOGLE_MODEL,
        &g_gates,
        &g_sender,
        None,
    )
    .await?;
    run_prompt(&pg2, "pg-t3", &format!("pi google cold turn 3 {seed}")).await?;
    drop(pg2);
    stats.cold_resumes += 1;

    let pg_bodies = g_sender.bodies();
    if pg_bodies.len() != 3 {
        return Err(format!(
            "pi google expected 3 requests, got {}",
            pg_bodies.len()
        ));
    }
    let pg_warm = &pg_bodies[1];
    let pg_cold = &pg_bodies[2];
    if pg_warm.get("systemInstruction") != pg_cold.get("systemInstruction")
        || pg_warm.get("tools") != pg_cold.get("tools")
    {
        return Err("pi google cold resume mutated systemInstruction or tools".to_owned());
    }
    let pg_w_c = pg_warm.get("contents").and_then(Value::as_array).unwrap();
    let pg_c_c = pg_cold.get("contents").and_then(Value::as_array).unwrap();
    for (idx, item) in pg_w_c.iter().enumerate() {
        if &pg_c_c[idx] != item {
            return Err(format!("pi google cold resume contents diverged at {idx}"));
        }
    }
    stats.pi_checks += 1;
    digest = fnv(digest, canonical_json(pg_cold).as_bytes());

    Ok(digest)
}

fn run_seed(
    seed: u64,
    mutation: ColdResumeWireMutation,
) -> Result<(u64, ColdResumeWireStats), String> {
    let clock = Arc::new(Clock::new());
    host::entered(seed, &clock, || {
        apply_mutation(mutation);
        let result_cell = std::cell::RefCell::new(None);
        let mut executor = Executor::new(Arc::clone(&clock), Rng::derive(seed, "cold_resume_wire"));
        let task: Task<'_> = Box::pin(async {
            let mut stats = ColdResumeWireStats::default();
            let mut digest = fnv(FNV_OFFSET, &seed.to_le_bytes());
            let run: Result<(), String> = async {
                nanocode_platform::sleep(Duration::from_secs(seed % 86_400)).await;
                let d1 = check_claude(seed, &mut stats).await?;
                digest = fnv(digest, &d1.to_le_bytes());
                let d2 = check_codex_stateless(seed, &mut stats).await?;
                digest = fnv(digest, &d2.to_le_bytes());
                let d3 = check_codex_stateful(seed, &mut stats).await?;
                digest = fnv(digest, &d3.to_le_bytes());
                let d4 = check_antigravity(seed, &mut stats).await?;
                digest = fnv(digest, &d4.to_le_bytes());
                let d5 = check_pi(seed, &mut stats).await?;
                digest = fnv(digest, &d5.to_le_bytes());
                Ok(())
            }
            .await;
            *result_cell.borrow_mut() = Some(run.map(|()| (digest, stats)));
        });
        let _ = executor.run(vec![task], None);
        while !host::spawned().is_empty() {}
        clear_mutations();
        result_cell
            .into_inner()
            .unwrap_or_else(|| Err("cold_resume_wire task did not complete".to_owned()))
    })
}

pub fn judge(
    seed: u64,
    mutation: ColdResumeWireMutation,
    twice: bool,
    verbose: bool,
    totals: &mut ColdResumeWireStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    match first {
        Ok((digest, stats)) => {
            totals.add(&stats);
            if verbose {
                println!("seed {seed} digest {digest:016x} cold_resume_wire stats={stats:?}");
            }
            if !twice {
                return None;
            }
            match run_seed(seed, mutation) {
                Ok((second, _)) if second == digest => None,
                Ok((second, _)) => Some(format!(
                    "cold_resume_wire :: nondeterminism: digest {digest:016x} then {second:016x}"
                )),
                Err(error) => Some(format!("cold_resume_wire :: {error}")),
            }
        }
        Err(error) => Some(format!("cold_resume_wire :: {error}")),
    }
}

pub fn replay(seed: u64, mutation: ColdResumeWireMutation) -> String {
    let mut command = format!("nanocode-sim --scenario cold_resume_wire --seed {seed}");
    if mutation != ColdResumeWireMutation::None {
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
    mutation: ColdResumeWireMutation,
    totals: &ColdResumeWireStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=cold_resume_wire mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
