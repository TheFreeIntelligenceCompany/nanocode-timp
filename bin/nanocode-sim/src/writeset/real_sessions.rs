use std::{
    cell::RefCell,
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    Nanocode, Origin, PromptRequest, Thinking,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    durability::SessionStore,
    session_host::{Submission, Submitted, TurnLog, TurnState},
};
use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{
    AtRisk, ChunkKey, ChunkSink, Codec, Encoded, GateError, GateStore, Hash, Head, LiveSink,
    MemoryGates, Opened, Session, SqlGates, ThinkingRetention, Tip,
};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, Tools, Window};
use nanocode_tool_host::effects::EffectClass;
use serde_json::json;

use super::{Invariant, Run, lite::Lite, workload::Workload};
use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
};

pub const COVERAGE: &[&str] = &[
    "sessions_restarted",
    "sessions_listed",
    "sessions_continued",
    "sessions_opened",
    "sessions_crash_before_reply",
    "sessions_crash_after_reply",
    "sessions_preview_kept",
    "sessions_memory_gates",
    "sessions_sqlite_gates",
    "sessions_printed",
    "sessions_title_survives",
    "sessions_title_kept",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    SessionUnindexed,
    PreviewForgotten,
    HistoryRepliesDropped,
    TitleValueStale,
}

pub const ALL: [Mutation; 4] = [
    Mutation::SessionUnindexed,
    Mutation::PreviewForgotten,
    Mutation::HistoryRepliesDropped,
    Mutation::TitleValueStale,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::TitleValueStale => "runtime_title_value_stale",
            Self::SessionUnindexed | Self::PreviewForgotten | Self::HistoryRepliesDropped => {
                self.gates().name()
            }
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::SessionUnindexed
            | Self::PreviewForgotten
            | Self::HistoryRepliesDropped
            | Self::TitleValueStale => Invariant::D1,
        }
    }

    const fn gates(self) -> nanocode_gates::sim::Mutation {
        match self {
            Self::SessionUnindexed => nanocode_gates::sim::Mutation::SessionUnindexed,
            Self::PreviewForgotten => nanocode_gates::sim::Mutation::PreviewForgotten,
            Self::HistoryRepliesDropped => nanocode_gates::sim::Mutation::HistoryRepliesDropped,
            Self::TitleValueStale => nanocode_gates::sim::Mutation::None,
        }
    }

    const fn runtime(self) -> nanocode_agent::gate_log_sim::Mutation {
        match self {
            Self::TitleValueStale => nanocode_agent::gate_log_sim::Mutation::TitleValueStale,
            Self::SessionUnindexed | Self::PreviewForgotten | Self::HistoryRepliesDropped => {
                nanocode_agent::gate_log_sim::Mutation::None
            }
        }
    }
}

const SCOPE: &str = "write-set-sessions";
const MODEL: &str = "claude-haiku-5-5";
const DONE: &str = "done";
const SESSIONS: (u64, u64) = (2, 4);
const TURNS: (u64, u64) = (3, 8);
const SEEN_TURNS: u64 = 8;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
const EPOCH_LIMIT: Duration = Duration::from_secs(600);

fn session_id(index: u64) -> String {
    format!("0190f5a2-7c1e-7000-8000-{:012x}", 0x5e55_0000 + index)
}

fn prompt(session: u64, turn: u64) -> String {
    format!("session {session} turn {turn}: act on the world")
}

fn chosen(session: u64) -> String {
    format!("named session {session}")
}

fn generated(session: u64) -> String {
    format!("generated title {session}")
}

fn workspace() -> PathBuf {
    std::env::temp_dir()
}

struct Wire {
    requests: AtomicU64,
}

impl HttpTransport for Wire {
    fn post(&self, _request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let at = self.requests.fetch_add(1, Ordering::AcqRel);
            let sse = crate::server::events(
                MODEL,
                &format!("msg_sessions_{at}"),
                &json!({"type": "text", "text": ""}),
                Some(json!({"type": "text_delta", "text": DONE})),
                "end_turn",
            );
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                crate::memory::event_stream(),
                Box::pin(nanocode_sync::stream::once(async { Ok(sse.into_bytes()) })),
            ))
        })
    }
}

fn tools() -> nanocode::Tools {
    nanocode::Tools::builder()
        .without_defaults()
        .build()
        .expect("the session tools build")
}

struct Untooled;

impl Tools for Untooled {
    fn effect(&self, _tool: &str) -> EffectClass {
        EffectClass::None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Crash {
    Never,
    Before(u64),
    After(u64),
}

#[derive(Clone)]
pub(crate) enum Media {
    Memory(Arc<MemoryGates>),
    Sqlite(Arc<Lite>),
}

impl Media {
    pub(crate) fn sqlite() -> Result<Self, String> {
        Lite::open().map(Self::Sqlite)
    }

    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::Memory(_) => "memory",
            Self::Sqlite(_) => "sqlite",
        }
    }

    pub(crate) async fn store(&self) -> Result<Arc<dyn GateStore + Send + Sync>, String> {
        Ok(match self {
            Self::Memory(memory) => Arc::clone(memory) as Arc<dyn GateStore + Send + Sync>,
            Self::Sqlite(lite) => Arc::new(
                SqlGates::sole(Arc::clone(lite))
                    .await
                    .map_err(|error| format!("open the sim SQLite gate log: {error}"))?,
            ),
        })
    }
}

struct CrashGates {
    inner: Arc<dyn GateStore + Send + Sync>,
    crash: Crash,
    appends: Arc<AtomicU64>,
}

impl GateStore for CrashGates {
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

    fn append_templated<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let op = self.appends.fetch_add(1, Ordering::AcqRel);
            match self.crash {
                Crash::Before(at) if at == op => std::future::pending().await,
                Crash::After(at) if at == op => {
                    drop(
                        self.inner
                            .append_templated(session, head, gate, templates, uploads)
                            .await,
                    );
                    std::future::pending().await
                }
                Crash::Never | Crash::Before(_) | Crash::After(_) => {
                    self.inner
                        .append_templated(session, head, gate, templates, uploads)
                        .await
                }
            }
        })
    }

    fn open<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        self.inner.open(session, sink)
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

struct Process {
    runtime: Nanocode,
    store: SessionStore,
    facts: Arc<GateFacts>,
}

fn process(gates: Arc<CrashGates>) -> Result<Process, String> {
    let facts = Arc::new(GateFacts::new(GateConfig {
        store: gates,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: AtRisk { max: None },
            seen: Window::Turns(SEEN_TURNS),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
        tools: Arc::new(Untooled),
        workspace: None,
    }));
    let store = nanocode::session_store(GateStateStore::new(Arc::clone(&facts)))
        .map_err(|error| format!("session store: {error}"))?;
    let client = nanocode::ClaudeClient::messages_api(
        "http://model.sim/v1",
        "sk-sim",
        RESPONSE_TIMEOUT,
        RESPONSE_TIMEOUT,
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(Wire {
        requests: AtomicU64::new(0),
    });
    let runtime = Nanocode::builder()
        .tools(tools())
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(workspace())
        .durability(store.clone())
        .claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| true))
        .build()
        .map_err(|error| format!("runtime build: {error}"))?;
    Ok(Process {
        runtime,
        store,
        facts,
    })
}

async fn turn(
    process: &Process,
    agent: &nanocode::Agent,
    session: u64,
    at: u64,
) -> Result<(), String> {
    let id = session_id(session);
    let request = format!("sessions-{session}-{at}");
    let log = nanocode_agent::GateLog::open(process.facts.log(&id), &id)
        .await
        .map_err(|error| format!("open session {session}'s gate log: {error}"))?;
    let submission = Submission {
        request_id: request.clone(),
        prompt: nanocode::backend::Prompt::new(prompt(session, at)),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({})).expect("json"),
    };
    match log.submit(&submission).await {
        Ok(Submitted::Accepted { .. }) => {}
        answer => return Err(format!("submit session {session} turn {at}: {answer:?}")),
    }
    log.start(&request)
        .await
        .map_err(|error| format!("start session {session} turn {at}: {error}"))?;
    let running = agent
        .prompt(
            PromptRequest::new(prompt(session, at)).request_id(&request),
        )
        .await
        .map_err(|error| format!("prompt session {session} turn {at}: {error}"))?;
    let text = running
        .result()
        .await
        .map(|result| result.final_message().to_owned())
        .map_err(|error| format!("session {session} turn {at} result: {error}"))?;
    if text != DONE {
        return Err(format!("session {session} turn {at} answered {text:?}"));
    }
    match log
        .finish(&request, TurnState::Completed, &serde_json::Map::new())
        .await
    {
        Ok(Some(_)) => Ok(()),
        answer => Err(format!("finish session {session} turn {at}: {answer:?}")),
    }
}

struct Plan {
    sessions: u64,
    named: Vec<bool>,
    steps: Vec<u64>,
    crash: u64,
    after: bool,
}

async fn first_run(
    process: Process,
    plan: &Plan,
    turns: &RefCell<BTreeMap<u64, u64>>,
) -> Result<(), String> {
    let mut agents = BTreeMap::new();
    for &session in &plan.steps {
        let spawned = agents.get(&session).cloned();
        let agent = match spawned {
            Some(agent) => agent,
            None => {
                let (agent, events) = process
                    .runtime
                    .spawn()
                    .backend::<nanocode::Claude>()
                    .model(nanocode::ClaudeModel::Haiku55)
                    .session_id(session_id(session))
                    .build()
                    .await
                    .map_err(|error| format!("spawn session {session}: {error}"))?;
                drop(events);
                if plan.named[usize::try_from(session).expect("few sessions")] {
                    let titled = agent
                        .set_title(nanocode::SessionTitle::Chosen(chosen(session)))
                        .await
                        .map_err(|error| format!("name session {session}: {error}"))?;
                    if titled.as_deref() != Some(chosen(session).as_str()) {
                        return Err(format!("naming session {session} answered {titled:?}"));
                    }
                }
                agents.insert(session, agent.clone());
                agent
            }
        };
        let at = turns.borrow().get(&session).copied().unwrap_or(0);
        turn(&process, &agent, session, at).await?;
        turns.borrow_mut().insert(session, at + 1);
    }
    let agent = agents
        .get(&plan.crash)
        .cloned()
        .ok_or("the crashing session was never spawned")?;
    let at = turns.borrow().get(&plan.crash).copied().unwrap_or(0);
    turn(&process, &agent, plan.crash, at).await?;
    drop(process);
    Err("the crashing turn finished".to_owned())
}

type Briefs = Vec<(String, Option<String>)>;

type Spoken = Vec<(&'static str, String)>;

fn spoken(content: &str) -> String {
    content
        .rfind("session ")
        .map_or(content, |at| &content[at..])
        .to_owned()
}

type Titles = BTreeMap<u64, (Option<String>, Option<String>)>;

struct Restarted {
    briefs: Briefs,
    titles: Titles,
    newest: Option<String>,
    transcripts: BTreeMap<u64, Vec<String>>,
    printed: BTreeMap<u64, (Spoken, Spoken, Vec<String>)>,
}

async fn listed(store: &SessionStore) -> Result<Briefs, String> {
    Ok(store
        .brief_page(None, usize::MAX, |_| true)
        .await
        .map_err(|error| format!("list sessions: {error}"))?
        .into_iter()
        .map(|brief| (brief.session_id, brief.preview))
        .collect())
}

async fn restarted(
    process: Process,
    plan: &Plan,
    turns: &BTreeMap<u64, u64>,
) -> Result<Restarted, String> {
    let briefs = listed(&process.store).await?;
    let newest = process
        .store
        .brief_page(Some(&workspace()), 1, |origin| origin == Origin::Root)
        .await
        .map_err(|error| format!("continue: {error}"))?
        .into_iter()
        .next()
        .map(|brief| brief.session_id);
    let mut transcripts = BTreeMap::new();
    let mut printed = BTreeMap::new();
    let mut titles = BTreeMap::new();
    for session in 0..plan.sessions {
        let stored = process
            .store
            .load(&session_id(session))
            .await
            .map_err(|error| format!("load session {session}: {error}"))?;
        let statuses: Vec<String> = stored
            .turns
            .iter()
            .map(|turn| format!("{:?}", turn.status))
            .collect();
        let items: Spoken = stored
            .into_transcript()
            .map_err(|error| format!("session {session}'s stored transcript: {error}"))?
            .into_iter()
            .filter_map(|item| match item {
                nanocode::durability::TranscriptItem::User(text) => Some(("user", spoken(&text))),
                nanocode::durability::TranscriptItem::Assistant(text) => {
                    Some(("assistant", spoken(&text)))
                }
                _ => None,
            })
            .collect();
        let (agent, events) = process
            .runtime
            .open_session(&session_id(session))
            .await
            .map_err(|error| format!("open session {session}: {error}"))?;
        drop(events);
        let reopened = agent
            .title()
            .await
            .map_err(|error| format!("session {session}'s title: {error}"))?;
        let kept = agent
            .set_title(nanocode::SessionTitle::Generated(generated(session)))
            .await
            .map_err(|error| format!("title session {session}: {error}"))?;
        titles.insert(session, (reopened, kept));
        let users = agent
            .transcript()
            .await
            .map_err(|error| format!("session {session} transcript: {error}"))?
            .into_iter()
            .filter(|message| message.role() == nanocode::oai::PromptMessageRole::User)
            .map(|message| {
                let content = message.content();
                content
                    .rfind("session ")
                    .map_or(content, |at| &content[at..])
                    .to_owned()
            })
            .collect();
        transcripts.insert(session, users);
        let live: Spoken = agent
            .transcript()
            .await
            .map_err(|error| format!("session {session} transcript: {error}"))?
            .into_iter()
            .map(|message| {
                let role = if message.role() == nanocode::oai::PromptMessageRole::User {
                    "user"
                } else {
                    "assistant"
                };
                (role, spoken(message.content()))
            })
            .collect();
        printed.insert(session, (items, live, statuses));
        let at = turns.get(&session).copied().unwrap_or(0) + 1;
        turn(&process, &agent, session, at).await?;
        drop(agent.flush().await);
    }
    drop(process.runtime.shutdown().await);
    Ok(Restarted {
        briefs,
        titles,
        newest,
        transcripts,
        printed,
    })
}

async fn relisted(process: Process, plan: &Plan) -> Result<(Briefs, Vec<Option<String>>), String> {
    let briefs = listed(&process.store).await?;
    let pages = process
        .store
        .list_page(None, usize::MAX, |_| true)
        .await
        .map_err(|error| format!("list session titles: {error}"))?;
    let titles = (0..plan.sessions)
        .map(|session| {
            pages
                .iter()
                .find(|page| page.record.session_id == session_id(session))
                .and_then(|page| page.record.title.clone())
        })
        .collect();
    drop(process.runtime.shutdown().await);
    Ok((briefs, titles))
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

fn plan(run: &mut Run) -> Plan {
    let sessions = run.rng.range(SESSIONS.0, SESSIONS.1);
    let mut steps: Vec<u64> = (0..sessions).collect();
    let extra = run.rng.range(TURNS.0, TURNS.1);
    steps.extend((0..extra).map(|_| run.rng.below(sessions)));
    let crash = run.rng.below(sessions);
    let after = run.rng.below(2) == 0;
    let named = (0..sessions).map(|_| run.rng.below(2) == 0).collect();
    Plan {
        sessions,
        named,
        steps,
        crash,
        after,
    }
}

fn previews_wrong(plan: &Plan, briefs: &Briefs, when: &str, wrong: &mut Vec<String>) -> bool {
    let before = wrong.len();
    for session in 0..plan.sessions {
        let id = session_id(session);
        match briefs.iter().find(|(listed, _)| *listed == id) {
            Some((_, preview)) if preview.as_deref() == Some(prompt(session, 0).as_str()) => {}
            Some((_, preview)) => wrong.push(format!(
                "session {session} lists preview {preview:?} {when}"
            )),
            None => wrong.push(format!("session {session} is not listed {when}")),
        }
    }
    wrong.len() > before
}

fn titles_wrong(
    plan: &Plan,
    second: &Restarted,
    third: &[Option<String>],
    wrong: &mut Vec<String>,
) -> bool {
    let before = wrong.len();
    for session in 0..plan.sessions {
        let named = plan.named[usize::try_from(session).expect("few sessions")];
        let first = named.then(|| chosen(session));
        let last = Some(if named { chosen(session) } else { generated(session) });
        let (reopened, kept) = second.titles.get(&session).cloned().unwrap_or_default();
        if reopened != first {
            wrong.push(format!(
                "session {session} reopens titled {reopened:?}, not {first:?}"
            ));
        }
        if kept != last {
            wrong.push(format!(
                "a generated title of session {session} answered {kept:?}, not {last:?}"
            ));
        }
        let listed = third.get(usize::try_from(session).expect("few sessions")).cloned().flatten();
        if listed != last {
            wrong.push(format!(
                "session {session} lists title {listed:?} after a restart, not {last:?}"
            ));
        }
    }
    wrong.len() > before
}

fn printed_wrong(second: &Restarted, wrong: &mut Vec<String>) -> bool {
    let before = wrong.len();
    for (session, (printed, live, statuses)) in &second.printed {
        if printed != live {
            wrong.push(format!(
                "session {session} prints {printed:?} after a restart, but reopens with {live:?}"
            ));
        }
        let prompts = live.iter().filter(|(role, _)| *role == "user").count();
        if statuses.len() != prompts || statuses.iter().any(|status| status != "Completed") {
            wrong.push(format!(
                "session {session} lists turns {statuses:?} after a restart for {prompts} durable prompts"
            ));
        }
    }
    wrong.len() > before
}

fn transcripts_wrong(
    plan: &Plan,
    turns: &BTreeMap<u64, u64>,
    second: &Restarted,
    wrong: &mut Vec<String>,
) -> bool {
    let before = wrong.len();
    for session in 0..plan.sessions {
        let done = turns.get(&session).copied().unwrap_or(0);
        let expected: Vec<String> = (0..done).map(|at| prompt(session, at)).collect();
        let crashed = prompt(session, done);
        let read = second.transcripts.get(&session).cloned().unwrap_or_default();
        let kept = read.len() >= expected.len() && read[..expected.len()] == expected[..];
        let extra = &read[expected.len().min(read.len())..];
        let allowed = session == plan.crash && plan.after && extra == [crashed.clone()];
        if !kept || !(extra.is_empty() || allowed) {
            let crash = if plan.after { "after" } else { "before" };
            wrong.push(format!(
                "session {session} reopens with prompts {read:?}, expected {expected:?} (crash {crash} the reply of {crashed:?} in session {})",
                plan.crash
            ));
        }
    }
    wrong.len() > before
}

fn scenario(run: &mut Run) -> Result<(), String> {
    let plan = plan(run);
    let seed = run.seed;
    let clock = Clock::new();
    let media = if run.rng.below(2) == 0 {
        run.cover("sessions_memory_gates");
        Media::Memory(Arc::new(MemoryGates::new()))
    } else {
        run.cover("sessions_sqlite_gates");
        Media::sqlite()?
    };
    let appends = Arc::new(AtomicU64::new(0));
    let ledger = RefCell::new(BTreeMap::new());
    let steps = plan.steps.len() as u64;
    let crash = if plan.after {
        run.cover("sessions_crash_after_reply");
        Crash::After(steps)
    } else {
        run.cover("sessions_crash_before_reply");
        Crash::Before(steps)
    };
    let gates = async |crash| -> Result<Arc<CrashGates>, String> {
        Ok(Arc::new(CrashGates {
            inner: media.store().await?,
            crash,
            appends: Arc::clone(&appends),
        }))
    };
    let first = crate::host::entered(seed, &clock, || {
        epoch(seed, &clock, async {
            first_run(process(gates(crash).await?)?, &plan, &ledger).await
        })
    });
    if !matches!(first, (Ended::Crashed | Ended::Stuck, None)) {
        return Err(format!(
            "the first run never crashed at gate append {steps}: it ended {:?} with {:?}",
            first.0,
            first.1.map(Result::err)
        ));
    }
    let turns = ledger.take();
    run.cover("sessions_restarted");
    let second = finished(
        "the restarted run",
        crate::host::entered(seed, &clock, || {
            epoch(seed, &clock, async {
                restarted(process(gates(Crash::Never).await?)?, &plan, &turns).await
            })
        }),
    )?;
    run.checked(Invariant::D1);
    let mut wrong = Vec::new();
    if !previews_wrong(&plan, &second.briefs, "after a restart", &mut wrong) {
        run.cover("sessions_listed");
    }
    let newest = session_id(plan.crash);
    if second.newest.as_deref() == Some(newest.as_str()) {
        run.cover("sessions_continued");
    } else {
        wrong.push(format!(
            "continue picks {:?}, not the last active session {newest}",
            second.newest
        ));
    }
    if !transcripts_wrong(&plan, &turns, &second, &mut wrong) {
        run.cover("sessions_opened");
    }
    if !printed_wrong(&second, &mut wrong) {
        run.cover("sessions_printed");
    }
    let third = finished(
        "the second restart",
        crate::host::entered(seed, &clock, || {
            epoch(seed, &clock, async {
                relisted(process(gates(Crash::Never).await?)?, &plan).await
            })
        }),
    )?;
    let (third, titled) = third;
    if !previews_wrong(&plan, &third, "after a second restart", &mut wrong) {
        run.cover("sessions_preview_kept");
    }
    if !titles_wrong(&plan, &second, &titled, &mut wrong) {
        run.cover("sessions_title_survives");
        if plan.named.iter().any(|named| *named) {
            run.cover("sessions_title_kept");
        }
    }
    run.mix(format!("{titled:?}").as_bytes());
    run.mix(format!("{:?}", second.briefs).as_bytes());
    run.mix(format!("{:?}", second.transcripts).as_bytes());
    run.mix(format!("{:?}", second.printed).as_bytes());
    if let Some(first) = wrong.first() {
        run.fail(Invariant::D1, format!("sessions: {first}"));
    }
    Ok(())
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Sessions(*mutation)));
    nanocode_gates::sim::mutate(
        mutation.map_or(nanocode_gates::sim::Mutation::None, Mutation::gates),
    );
    nanocode_agent::gate_log_sim::mutate(
        mutation.map_or(nanocode_agent::gate_log_sim::Mutation::None, Mutation::runtime),
    );
    let scenario = scenario(run);
    nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
    nanocode_agent::gate_log_sim::mutate(nanocode_agent::gate_log_sim::Mutation::None);
    if let Err(error) = scenario {
        run.fail(Invariant::D1, format!("sessions: {error}"));
    }
}
