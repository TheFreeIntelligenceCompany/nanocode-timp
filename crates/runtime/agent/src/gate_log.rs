use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::Arc;

use nanocode_agent_core::{
    ClaudeModel, ClaudeTokens, EstimatedUsdCost, GeminiTokens, Model, NanocodeError, ReportedCost,
    ServiceTier, UsdAmount, estimate_gemini_cost, estimate_tokens,
};
use nanocode_agent_core::backend::{BackendFuture, DurableTurns, TurnAdmission, TurnEnding};
use crate::durability::facts::{
    Decision, EffectResult as FactEffectResult, Fact, FactLog, Input, InputKind, Intent as FactIntent,
    IntentTarget, Marker, ModelOut, Outcome as FactOutcome, StoredFact, TurnStatus, Value,
};
use nanocode_gatelog::Block;
#[cfg(not(nanocode_gates_only))]
use nanocode_gates::cells::GateCells;
use nanocode_gates::{Extract, GateFactLog, GatesError, TurnIndex, prompt_id};
use nanocode_sync::{Actor, OnceCell, Stopped};
#[cfg(not(nanocode_gates_only))]
use nanocode_tool_host::code_mode::{CellJournalSink, CellJournals};
use nanocode_tool_host::embedded::HostFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, value::RawValue};

use crate::{
    SessionEvent,
    durability::StoreError,
    events::AgentEventKind,
    input::Prompt,
    log_common::{logged, raw},
    session_log::{
        LogPage, LoggedEvent, Replaced, Started, Submission, Submitted, TurnRecord, TurnState,
        edited, now, submission_digest,
    },
    turn_log::{EventLog, Guarded, Logged, Recording, TurnLog},
};



use nanocode_sync::Slot;

pub trait TurnFacts: Send + Sync + 'static {
    fn put<'a>(&'a self, fact: StoredFact) -> HostFuture<'a, Result<u64, StoreError>>;
    fn seen(&self, id: [u8; 16]) -> HostFuture<'_, Result<bool, StoreError>>;
    fn resend_turns(&self) -> Option<u64>;
    fn running<'a>(&'a self, _turn: &'a str) -> HostFuture<'a, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }
    fn started(&self, _turn: &str) {}
    fn closed(&self, _turn: &str) {}
}

struct GateFactBridge(Arc<GateFactLog>);

impl TurnFacts for GateFactBridge {
    fn put<'a>(&'a self, fact: StoredFact) -> HostFuture<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            self.0
                .append_at_tip(Box::new(move |_unseen, sink| sink.append(fact)))
                .await
        })
    }

    fn seen(&self, id: [u8; 16]) -> HostFuture<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            self.0.task().await.map_err(refused)?.seen(id).await.map_err(|e| StoreError::NotCommitted(e.to_string()))
        })
    }

    fn resend_turns(&self) -> Option<u64> {
        self.0.resend_turns()
    }

    fn running<'a>(&'a self, turn: &'a str) -> HostFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move { Ok(self.0.acked_open(turn)) })
    }

    fn started(&self, turn: &str) {
        self.0.note_running(turn);
    }

    fn closed(&self, turn: &str) {
        self.0.note_closed(turn);
    }
}

pub struct SyncTurnFacts {
    facts: nanocode_sync::Atom<Vec<StoredFact>>,
    seq: std::sync::atomic::AtomicU64,
}

impl SyncTurnFacts {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            facts: nanocode_sync::Atom::new(Vec::new()),
            seq: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub fn snapshot(&self) -> Vec<StoredFact> {
        self.facts.read(Clone::clone)
    }
}

impl TurnFacts for SyncTurnFacts {
    fn put<'a>(&'a self, fact: StoredFact) -> HostFuture<'a, Result<u64, StoreError>> {
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut held = self.facts.read(Clone::clone); held.push(fact); self.facts.set(held);
        Box::pin(async move { Ok(seq) })
    }

    fn seen(&self, _id: [u8; 16]) -> HostFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn resend_turns(&self) -> Option<u64> {
        None
    }
}

pub mod sim {
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Mutation {
        None,
        TurnsUnhooked,
        EffectsUngated,
        ExtractUnbound,
        RecoveredTurnsDropped,
        TitleValueStale,
        TurnsUnread,
        ResultsUnattributed,
        ArchivedTurnUnread,
        PromptUnacked,
        UnlistedUsesDropped,
        SteerUnacked,
        FencedLogReused,
    }

    static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

    pub fn mutate(mutation: Mutation) {
        MUTATION.store(mutation as u8, Ordering::SeqCst);
    }

    #[must_use]
    pub fn mutated(mutation: Mutation) -> bool {
        MUTATION.load(Ordering::Relaxed) == mutation as u8
    }

    /// Milliseconds an acknowledging `GateLog` sleeps after start() writes
    /// a started turn's prompt, creating a window where the sim's time-based
    /// crash can land between that write and the turn's first gate. Zero
    /// (the default) disables it.
    static CRASH_WINDOW_MS: AtomicU64 = AtomicU64::new(0);

    pub fn set_crash_window(ms: u64) {
        CRASH_WINDOW_MS.store(ms, Ordering::SeqCst);
    }

    pub fn crash_window_ms() -> u64 {
        CRASH_WINDOW_MS.load(Ordering::Relaxed)
    }
}

type Answered = Option<(TurnRecord, Option<LoggedEvent>)>;

#[derive(Serialize)]
struct Lifecycle<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: &'a str,
}

#[derive(Serialize)]
struct Finished<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: &'a str,
    status: &'static str,
    #[serde(flatten)]
    fields: &'a Map<String, Json>,
}

struct State {
    store: Arc<dyn TurnFacts>,
    turns: Vec<TurnRecord>,
    seq: u64,
    edits: HashMap<String, HashMap<String, String>>,
}

#[derive(Serialize)]
struct Replacement<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: &'a str,
    edit_id: &'a str,
    digest: &'a str,
}

/// A session's turn log kept as facts in its gate log.
///
/// Starting a turn appends its prompt as an `Input` fact, which writes
/// nothing by itself: it reaches storage with the next fact that writes a
/// gate (an intent to call an external tool, an at-risk model output, or the
/// turn's end), so the prompt costs no write of its own. Until then a crash
/// loses the turn. A host that tells a caller the turn was accepted or
/// started before it ends, and keeps no durable copy of the prompt itself,
/// opens the log with [`GateLog::acknowledging`], or calls
/// [`GateFactLog::ack`] (or `Agent::acknowledge`) after starting the turn
/// and before it replies; either writes the prompt as one gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LogMode {
    Async,
    Sync,
}

pub struct GateLog {
    mode: LogMode,
    state: OnceCell<Actor<State>>,
    sync_state: Option<Arc<Slot<State>>>,
    facts: Arc<GateFactLog>,
    session_id: Arc<str>,
    resumed: bool,
    acknowledges: bool,
    #[cfg(not(nanocode_gates_only))]
    cells: Option<Arc<GateCells>>,
}

fn refused(error: GatesError) -> StoreError {
    match error {
        GatesError::Store(error) => error,
        GatesError::Fenced(_) => StoreError::Fenced,
        error => StoreError::NotCommitted(error.to_string()),
    }
}

fn stopped(_: Stopped) -> StoreError {
    StoreError::NotCommitted("the session's turn log task stopped".to_owned())
}

fn invalid(what: &str, error: &serde_json::Error) -> StoreError {
    StoreError::NotCommitted(format!("{what}: {error}"))
}

const fn fact_outcome(state: TurnState) -> Option<FactOutcome> {
    match state {
        TurnState::Completed => Some(FactOutcome::Completed),
        TurnState::Failed => Some(FactOutcome::Failed),
        TurnState::Cancelled => Some(FactOutcome::Cancelled),
        TurnState::Queued | TurnState::Running => None,
    }
}

const fn state_of(outcome: &FactOutcome) -> TurnState {
    match outcome {
        FactOutcome::Completed => TurnState::Completed,
        FactOutcome::Failed => TurnState::Failed,
        FactOutcome::Cancelled => TurnState::Cancelled,
    }
}

fn queued(
    request_id: String,
    prompt: Prompt,
    hand: Option<String>,
    metadata: Box<RawValue>,
    seq: u64,
) -> Result<TurnRecord, StoreError> {
    let digest = submission_digest(&prompt, hand.as_deref())?;
    Ok(TurnRecord {
        request_id,
        state: TurnState::Queued,
        digest,
        prompt: Some(prompt),
        hand,
        metadata,
        cancel_requested: false,
        note: None,
        first_seq: seq,
        last_seq: None,
        result: None,
        retry: None,
    })
}

fn result_body(
    record: &TurnRecord,
    state: TurnState,
    fields: &Map<String, Json>,
) -> Result<Box<RawValue>, StoreError> {
    raw(&Finished {
        kind: "result",
        request_id: &record.request_id,
        status: state.as_str(),
        fields,
    })
}

fn close(record: &mut TurnRecord, state: TurnState, body: Box<RawValue>, seq: u64) -> LoggedEvent {
    record.state = state;
    record.note = None;
    record.retry = None;
    record.last_seq = Some(seq);
    record.result = Some(body.clone());
    logged(seq, Some(&record.request_id), now(), body)
}



fn retire<T>(turns: &mut Vec<T>, window: Option<u64>, terminal: impl Fn(&T) -> bool) {
    let Some(window) = window else {
        return;
    };
    let closed = turns.iter().filter(|turn| terminal(turn)).count() as u64;
    let mut retired = closed.saturating_sub(window);
    turns.retain(|turn| {
        let retire = retired > 0 && terminal(turn);
        retired -= u64::from(retire);
        !retire
    });
}

fn rebuilt(index: TurnIndex) -> Result<(Vec<TurnRecord>, u64), StoreError> {
    let TurnIndex { turns, seq, steers } = index;
    let steered = steers
        .into_iter()
        .map(|steer| {
            let prompt: Prompt = serde_json::from_str(steer.prompt.get())
                .map_err(|error| invalid("decode a steered turn's prompt", &error))?;
            queued(
                steer.request_id,
                prompt,
                None,
                raw(&Map::new())?,
                steer.first_seq,
            )
        });
    let turns = turns
        .into_iter()
        .map(|held| {
            let prompt: Prompt = serde_json::from_str(held.prompt.get())
                .map_err(|error| invalid("decode a turn prompt", &error))?;
            let mut record = queued(
                held.request_id,
                prompt,
                held.hand,
                held.metadata,
                held.first_seq,
            )?;
            record.state = held.outcome.as_ref().map_or(TurnState::Running, state_of);
            record.note = held.note;
            if let Some(last) = held.last_seq {
                let mut fields = Map::new();
                if let Some(error) = held.error {
                    fields.insert("error".to_owned(), Json::String(error));
                }
                if held.steered {
                    fields.insert("cancelled".to_owned(), Json::Bool(true));
                    fields.insert("steered".to_owned(), Json::Bool(true));
                }
                let body = result_body(&record, record.state, &fields)?;
                record.last_seq = Some(last);
                record.result = Some(body);
            }
            Ok(record)
        })
        .chain(steered)
        .collect::<Result<_, StoreError>>()?;
    Ok((turns, seq))
}

impl State {
    const fn next(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn retire(&mut self) {
        retire(&mut self.turns, self.store.resend_turns(), |record| {
            record.state.is_terminal()
        });
    }

    fn position(&self, request_id: &str) -> Option<usize> {
        self.turns
            .iter()
            .position(|record| record.request_id == request_id)
    }

    async fn submitted(&mut self, submission: &Submission) -> Result<Submitted, StoreError> {
        let digest = submission_digest(&submission.prompt, submission.hand.as_deref())?;
        if let Some(index) = self.position(&submission.request_id) {
            let record = self.turns[index].clone();
            return Ok(if record.digest == digest {
                Submitted::Existing(record)
            } else {
                Submitted::Conflict(record)
            });
        }
        let seq = self.next();
        let mut record = queued(
            submission.request_id.clone(),
            submission.prompt.clone(),
            submission.hand.clone(),
            submission.metadata.clone(),
            seq,
        )?;
        if self.store.seen(prompt_id(&submission.request_id)).await? {
            if self.store.running(&submission.request_id).await? {
                record.state = TurnState::Running;
                self.store.started(&submission.request_id);
                self.turns.push(record.clone());
            } else {
                record.state = TurnState::Completed;
                record.prompt = None;
            }
            return Ok(Submitted::Existing(record));
        }
        let body = raw(&Lifecycle {
            kind: "queued",
            request_id: &record.request_id,
        })?;
        let event = logged(seq, Some(&record.request_id), now(), body);
        self.turns.push(record.clone());
        Ok(Submitted::Accepted { record, event })
    }

    fn replaced(
        &mut self,
        request_id: &str,
        edit_id: &str,
        text: &str,
        steering: bool,
    ) -> Result<Guarded<Replaced>, StoreError> {
        if edit_id.is_empty() {
            return Err(StoreError::NotCommitted(
                "an edit ID must not be empty".into(),
            ));
        }
        let edit = submission_digest(&Prompt::new(text), None)?;
        let Some(index) = self.position(request_id) else {
            return Ok(Guarded::Ready(Replaced::NotQueued));
        };
        if let Some(applied) = self
            .edits
            .get(request_id)
            .and_then(|edits| edits.get(edit_id))
        {
            return Ok(Guarded::Ready(if *applied == edit {
                Replaced::Applied(None)
            } else {
                Replaced::Conflict
            }));
        }
        if steering {
            return Ok(Guarded::Steering);
        }
        let record = &self.turns[index];
        let Some(prompt) = record
            .prompt
            .as_ref()
            .filter(|_| record.state == TurnState::Queued)
        else {
            return Ok(Guarded::Ready(Replaced::NotQueued));
        };
        let prompt = edited(prompt, text)?;
        let digest = submission_digest(&prompt, record.hand.as_deref())?;
        let body = raw(&Replacement {
            kind: "replaced",
            request_id,
            edit_id,
            digest: &edit,
        })?;
        let seq = self.next();
        let record = &mut self.turns[index];
        record.prompt = Some(prompt);
        record.digest = digest;
        self.edits
            .entry(request_id.to_owned())
            .or_default()
            .insert(edit_id.to_owned(), edit);
        Ok(Guarded::Ready(Replaced::Applied(Some(logged(
            seq,
            Some(request_id),
            now(),
            body,
        )))))
    }

    async fn started(&mut self, request_id: &str) -> Result<Option<Started>, StoreError> {
        let Some(index) = self.position(request_id) else {
            return Ok(None);
        };
        let previous = self.turns[index].state;
        if previous.is_terminal() {
            return Ok(None);
        }
        if previous == TurnState::Queued {
            let record = &self.turns[index];
            let prompt = record.prompt.as_ref().ok_or_else(|| {
                StoreError::NotCommitted("a queued turn has no prompt".to_owned())
            })?;
            let fact = Fact::Input(Input {
                turn: record.request_id.clone(),
                kind: InputKind::Prompt,
                value: Value::Inline(raw(prompt)?),
                metadata: Value::Inline(record.metadata.clone()),
                hand: record.hand.clone(),
                first: Some(record.first_seq),
                session_id: None,
                item_id: None,
            });
            self.store.put(fact).await?;
        }
        let seq = self.next();
        self.store.started(request_id);
        let record = &mut self.turns[index];
        record.state = TurnState::Running;
        record.note = None;
        record.retry = None;
        let body = raw(&Lifecycle {
            kind: "running",
            request_id,
        })?;
        Ok(Some(Started {
            previous,
            record: record.clone(),
            event: logged(seq, Some(request_id), now(), body),
        }))
    }

    async fn closed(
        &mut self,
        index: usize,
        state: TurnState,
        fields: &Map<String, Json>,
    ) -> Result<(TurnRecord, LoggedEvent), StoreError> {
        let Some(outcome) = fact_outcome(state) else {
            return Err(StoreError::NotCommitted(format!(
                "a turn cannot finish as {}",
                state.as_str()
            )));
        };
        let body = result_body(&self.turns[index], state, fields)?;
        let seq = self.next();
        if self.turns[index].state == TurnState::Running {
            let cost_usd = finished_cost_usd(fields);
            let fact = Fact::Marker(Marker::Status {
                turn: self.turns[index].request_id.clone(),
                status: TurnStatus::Finished {
                    last: seq,
                    outcome,
                    result: body.clone(),
                    cost_usd,
                },
            });
            self.store.put(fact).await?;
        }
        self.store.closed(&self.turns[index].request_id);
        let record = &mut self.turns[index];
        let event = close(record, state, body, seq);
        let closed = record.clone();
        self.retire();
        Ok((closed, event))
    }

    async fn finished(
        &mut self,
        request_id: &str,
        state: TurnState,
        fields: &Map<String, Json>,
    ) -> Result<Option<(TurnRecord, LoggedEvent)>, StoreError> {
        let Some(index) = self.position(request_id) else {
            return Ok(None);
        };
        if self.turns[index].state.is_terminal() {
            return Ok(None);
        }
        self.closed(index, state, fields).await.map(Some)
    }

    async fn cancelled(
        &mut self,
        request_id: &str,
        fields: &Map<String, Json>,
    ) -> Result<Answered, StoreError> {
        let Some(index) = self.position(request_id) else {
            return Ok(None);
        };
        let record = &mut self.turns[index];
        match record.state {
            TurnState::Queued => {
                let (record, event) = self.closed(index, TurnState::Cancelled, fields).await?;
                Ok(Some((record, Some(event))))
            }
            TurnState::Running => {
                record.cancel_requested = true;
                Ok(Some((record.clone(), None)))
            }
            TurnState::Completed | TurnState::Failed | TurnState::Cancelled => {
                Ok(Some((record.clone(), None)))
            }
        }
    }

    async fn interrupted(&mut self, request_id: &str, note: &str) -> Result<(), StoreError> {
        let Some(index) = self.position(request_id) else {
            return Ok(());
        };
        if self.turns[index].state != TurnState::Running {
            return Ok(());
        }
        let fact = Fact::Marker(Marker::Status {
            turn: request_id.to_owned(),
            status: TurnStatus::Interrupted {
                note: note.to_owned(),
            },
        });
        self.store.put(fact).await?;
        self.turns[index].note = Some(note.to_owned());
        Ok(())
    }

    async fn withdrawn(
        &mut self,
        request_id: &str,
        digest: &str,
    ) -> Result<Option<(TurnRecord, LoggedEvent)>, StoreError> {
        let Some(index) = self.position(request_id) else {
            return Ok(None);
        };
        let record = &self.turns[index];
        if record.state != TurnState::Queued || record.digest != digest {
            return Ok(None);
        }
        let fields = Map::from_iter([
            ("cancelled".to_owned(), Json::Bool(true)),
            ("steered".to_owned(), Json::Bool(true)),
        ]);
        self.closed(index, TurnState::Cancelled, &fields)
            .await
            .map(Some)
    }
}

impl GateLog {
    pub async fn open(facts: Arc<GateFactLog>, session_id: &str) -> Result<Self, StoreError> {
        Ok(Self {
            mode: LogMode::Async,
            state: OnceCell::new(),
            sync_state: None,
            facts,
            session_id: Arc::from(session_id),
            resumed: false,
            acknowledges: false,
            #[cfg(not(nanocode_gates_only))]
            cells: None,
        })
    }

    pub async fn open_recovered(
        facts: Arc<GateFactLog>,
        session_id: &str,
        resumable: nanocode_gates::Resumable,
    ) -> Result<Self, StoreError> {
        facts
            .task_resumable(resumable)
            .await
            .map_err(|error| StoreError::NotCommitted(error.to_string()))?;
        if sim::mutated(sim::Mutation::RecoveredTurnsDropped) {
            return Self::open_resumed(facts, session_id);
        }
        Self::open(facts, session_id).await
    }

    pub fn open_resumed(facts: Arc<GateFactLog>, session_id: &str) -> Result<Self, StoreError> {
        Ok(Self {
            mode: LogMode::Async,
            state: OnceCell::new(),
            sync_state: None,
            facts,
            session_id: Arc::from(session_id),
            resumed: true,
            acknowledges: false,
            #[cfg(not(nanocode_gates_only))]
            cells: None,
        })
    }

    pub fn new_sync(facts: Arc<GateFactLog>, sync_store: Arc<dyn TurnFacts>) -> Self {
        let state = State {
            store: sync_store,
            turns: Vec::new(),
            seq: 0,
            edits: HashMap::new(),
        };
        Self {
            mode: LogMode::Sync,
            state: OnceCell::new(),
            sync_state: Some(Arc::new(Slot::new(Some(state)))),
            facts,
            session_id: Arc::from("sync"),
            resumed: false,
            acknowledges: false,
            #[cfg(not(nanocode_gates_only))]
            cells: None,
        }
    }


    /// Create a durable sync GateLog that writes through to the GateFactLog
    /// and rebuilds its turn state from the store on open, so a reopen on
    /// the same store recovers every committed turn.
    pub async fn new_sync_durable(facts: Arc<GateFactLog>, session_id: &str) -> Result<Self, StoreError> {
        let (turns, seq) = rebuilt(facts.turn_index().await?)?;
        let store: Arc<dyn TurnFacts> = Arc::new(GateFactBridge(Arc::clone(&facts)));
        for turn in turns.iter().filter(|turn| turn.state == TurnState::Running) {
            store.started(&turn.request_id);
        }
        let state = State {
            store,
            turns,
            seq,
            edits: HashMap::new(),
        };
        Ok(Self {
            mode: LogMode::Sync,
            state: OnceCell::new(),
            sync_state: Some(Arc::new(Slot::new(Some(state)))),
            facts,
            session_id: Arc::from(session_id),
            resumed: false,
            acknowledges: false,
            #[cfg(not(nanocode_gates_only))]
            cells: None,
        })
    }

    async fn state(&self) -> Result<&Actor<State>, StoreError> {
        self.state
            .get_or_try_init(|| async {
                let (turns, seq) = if self.resumed {
                    (Vec::new(), 0)
                } else {
                    rebuilt(self.facts.turn_index().await?)?
                };
                let store: Arc<dyn TurnFacts> = Arc::new(GateFactBridge(Arc::clone(&self.facts)));
                for turn in turns.iter().filter(|turn| turn.state == TurnState::Running) {
                    store.started(&turn.request_id);
                }
                let state = State {
                    store,
                    turns,
                    seq,
                    edits: HashMap::new(),
                };
                Actor::spawn(state)
                    .map_err(|error| StoreError::NotCommitted(error.to_string()))
            })
            .await
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub const fn facts(&self) -> &Arc<GateFactLog> {
        &self.facts
    }

    /// Has [`TurnLog::start`] write each started turn's prompt as a gate
    /// before it returns, for a host that reports a turn accepted or running
    /// before the turn ends and keeps no durable copy of the prompt itself.
    ///
    /// Off by default: a started turn's prompt then reaches storage with the
    /// turn's first gate, so a host with a durable queue of the turns it
    /// accepted pays no write per turn. A host can instead write the prompts
    /// itself with [`GateFactLog::ack`] (or `Agent::acknowledge`).
    #[must_use]
    pub const fn acknowledging(mut self, acknowledges: bool) -> Self {
        self.acknowledges = acknowledges;
        self
    }

    async fn acknowledge_started(
        &self,
        started: &Result<Option<Started>, StoreError>,
    ) -> Result<(), StoreError> {
        match started {
            Ok(Some(started)) => self.acknowledged(&started.record.request_id).await,
            _ => Ok(()),
        }
    }

    async fn acknowledged(&self, request_id: &str) -> Result<(), StoreError> {
        if !self.acknowledges {
            return Ok(());
        }
        if !sim::mutated(sim::Mutation::PromptUnacked) {
            self.facts.ack().await.map_err(refused)?;
            self.facts.note_acked(request_id);
        }
        let window = sim::crash_window_ms();
        if window > 0 {
            nanocode_platform::sleep(std::time::Duration::from_millis(window)).await;
        }
        Ok(())
    }

    /// Attach cell journal support backed by the gate store.
    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn with_cells(mut self, cells: Arc<GateCells>) -> Self {
        self.cells = Some(cells);
        self
    }

    /// A CellJournalSink backed by the gate store, when the session keeps cells.
    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn sink(&self) -> Option<Arc<dyn CellJournalSink>> {
        self.cells.as_ref().map(|cells| Arc::clone(cells) as Arc<dyn CellJournalSink>)
    }

    /// CellJournals backed by the gate store, when the session keeps cells.
    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn journals(&self) -> Option<CellJournals> {
        self.sink().map(CellJournals::with_sink)
    }


    async fn with_sync<R>(&self, op: impl FnOnce(&mut State) -> R) -> R {
        let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
        let mut state = slot.take().expect("the sync state is available");
        let result = op(&mut state);
        slot.put(state);
        result
    }

    async fn started_unacked(&self, request_id: &str) -> Result<Option<Started>, StoreError> {
        let id = request_id.to_owned();
        if self.mode == LogMode::Sync {
            let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
            let mut sh = slot.take().expect("the sync state is available");
            let result = sh.started(&id).await;
            slot.put(sh);
            return result;
        }
        self.state()
            .await?
            .run(move |state| Box::pin(async move { state.started(&id).await }))
            .await
            .map_err(stopped)?
    }

    pub async fn submit(&self, submission: &Submission) -> Result<Submitted, StoreError> {
        if self.mode == LogMode::Sync {
            let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
            let mut state = slot.take().expect("the sync state is available");
            let submission = submission.clone();
            let result = state.submitted(&submission).await;
            slot.put(state);
            return result;
        }
        let submission = submission.clone();
        self.state().await?
            .run(move |state| Box::pin(async move { state.submitted(&submission).await }))
            .await
            .map_err(stopped)?
    }

    pub async fn interrupted(&self, request_id: &str, note: &str) -> Result<(), StoreError> {
        if self.mode == LogMode::Sync {
            let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
            let mut state = slot.take().expect("the sync state is available");
            let id = request_id.to_owned();
            let note = note.to_owned();
            let result = state.interrupted(&id, &note).await;
            slot.put(state);
            return result;
        }
        let id = request_id.to_owned();
        let note = note.to_owned();
        self.state().await?
            .run(move |state| Box::pin(async move { state.interrupted(&id, &note).await }))
            .await
            .map_err(stopped)?
    }

    async fn recorded(&self, recording: Recording<'_>) -> Result<Vec<LoggedEvent>, String> {
        #[derive(Deserialize)]
        struct RecordedContextNotice {
            role: String,
            text: String,
            #[serde(default)]
            after_model_call_index: Option<u64>,
        }

        let encoded = crate::log_common::encoded_live(&recording)?;
        let mut notices: Vec<(Option<String>, RecordedContextNotice)> = Vec::new();
        for (event, request_id) in recording.events.iter().zip(recording.request_ids) {
            if let SessionEvent::Agent { event, .. } = event
                && event.kind == AgentEventKind::ContextNotice
                && let Ok(notice) = event.decode_payload::<RecordedContextNotice>()
            {
                let turn = request_id.clone().or_else(|| {
                    (!event.request_id.is_empty()).then(|| event.request_id.to_string())
                });
                notices.push((turn, notice));
            }
        }
        let at = now();
        let state = self.state().await.map_err(|error| error.to_string())?;
        let need_fallback = notices.iter().any(|(turn, _)| turn.is_none());
        let (first, encoded, fallback_turn) = state
            .run(move |state| {
                Box::pin(async move {
                    let first = state.seq + 1;
                    state.seq += encoded.len() as u64;
                    let fallback_turn = if need_fallback {
                        state
                            .turns
                            .iter()
                            .rev()
                            .find(|turn| turn.state == TurnState::Running)
                            .map(|turn| turn.request_id.clone())
                    } else {
                        None
                    };
                    (first, encoded, fallback_turn)
                })
            })
            .await
            .map_err(|error| stopped(error).to_string())?;
        for (turn, notice) in notices {
            let Some(turn) = turn.or_else(|| fallback_turn.clone()) else {
                continue;
            };
            let fact = Fact::Marker(Marker::ContextNotice {
                turn,
                role: notice.role,
                text: notice.text,
                after_model_call_index: notice.after_model_call_index,
            });
            self.facts
                .append_at_tip(Box::new(move |_unseen, sink| sink.append(fact)))
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(encoded
            .into_iter()
            .zip(first..)
            .map(|((live, request_id), seq)| logged(seq, request_id.as_deref(), at, live))
            .collect())
    }
}

impl EventLog for GateLog {
    fn record<'a>(
        &'a self,
        recording: Recording<'a>,
    ) -> HostFuture<'a, Result<Vec<LoggedEvent>, String>> {
        Box::pin(self.recorded(recording))
    }

    fn flush(&self) -> Logged<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}


// ----- Event page derivation from gate entries -----
// Produces the Stored<SessionEvent> wire shape:
//   { source: "agent", event: { type: "...", payload: {...} } }
// with model.call.completed usage parsed from each backend's ModelOut response
// (Claude, Codex/OpenAI Responses, Gemini/Antigravity), and assistant.message
// derived from ModelOut content blocks.
//
// Cursors: each gate fact at sequence `s` produces sub-cursors `s * SUB + i`
// (i in 0..SUB-1). This gives every derived event its own stable cursor that
// survives compaction and pagination at any page boundary.

const SUB: u64 = 1 << 16;

#[derive(Serialize)]
struct StoredAgentEvent<'a> {
    source: &'static str,
    event: EventBody<'a>,
}

#[derive(Serialize)]
struct EventBody<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    payload: &'a RawValue,
}

#[derive(Serialize)]
struct ModelCallPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    call_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    usage: ModelCallUsage,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_to_first_event_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_to_first_output_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing: Option<TimingPayload>,
}

#[derive(Serialize)]
struct TimingPayload {
    replayed: bool,
}

#[derive(Serialize)]
struct ModelCallUsage {
    input_tokens: u64,
    input_tokens_details: InputTokensDetails,
    output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens_details: Option<OutputTokensDetails>,
    total_tokens: u64,
}

#[derive(Serialize)]
struct InputTokensDetails {
    cached_tokens: u64,
    cache_write_tokens: u64,
}

#[derive(Serialize)]
struct OutputTokensDetails {
    reasoning_tokens: u64,
}

#[derive(Serialize)]
struct InputAcceptedPayload<'a> {
    kind: &'static str,
    request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_id: Option<&'a str>,
}

#[derive(Serialize)]
struct RunStartedPayload<'a> {
    request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    orchestration: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    websocket_url: Option<&'a str>,
}

#[derive(Serialize)]
struct ToolCallPayload<'a> {
    call_id: &'a str,
    tool: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_call_id: Option<&'a str>,
}

#[derive(Serialize)]
struct ToolResultPayload<'a> {
    call_id: &'a str,
    result: &'a RawValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_after_ns: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_call_id: Option<&'a str>,
}

#[derive(Deserialize)]
struct OutputCodeMetadata {
    #[serde(default)]
    metadata: Option<CodeMetadataField>,
}

#[derive(Deserialize)]
struct CodeMetadataField {
    #[serde(default, rename = "_nanocode_code")]
    code: Option<NestedCodeBlock>,
}

#[derive(Deserialize)]
struct NestedCodeBlock {
    #[serde(default)]
    origin_call_id: Option<String>,
    #[serde(default)]
    calls: Vec<NestedCodeCall>,
}

#[derive(Deserialize)]
struct NestedCodeCall {
    call_id: String,
    name: String,
    #[serde(default)]
    input: Option<Box<RawValue>>,
    #[serde(default)]
    output: Option<Box<RawValue>>,
    #[serde(default)]
    structured_result: Option<Box<RawValue>>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    started_after_ns: Option<u64>,
    #[serde(default)]
    duration_ns: Option<u64>,
}

#[derive(Serialize)]
struct TextResult<'a> {
    text: Option<&'a RawValue>,
}

#[derive(Serialize)]
struct RunCompletedPayload<'a> {
    request_id: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct ContextNoticePayload<'a> {
    role: &'a str,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_model_call_index: Option<u64>,
}

#[derive(Serialize)]
struct AssistantMessagePayload<'a> {
    text: &'a str,
    model_call_index: u64,
}

fn event_body(kind: &'static str, payload: &impl Serialize) -> Result<Box<RawValue>, StoreError> {
    let payload_raw = raw(payload)?;
    raw(&StoredAgentEvent {
        source: "agent",
        event: EventBody {
            kind,
            payload: &payload_raw,
        },
    })
}

struct ParsedUsage {
    usage: ModelCallUsage,
    model: Option<String>,
    stop_reason: Option<String>,
}

fn parse_usage(response: &RawValue) -> ParsedUsage {
    let parsed: Result<Json, _> = serde_json::from_str(response.get());
    let obj = match &parsed {
        Ok(Json::Object(obj)) => obj,
        _ => {
            return ParsedUsage {
                usage: ModelCallUsage {
                    input_tokens: 0,
                    input_tokens_details: InputTokensDetails {
                        cached_tokens: 0,
                        cache_write_tokens: 0,
                    },
                    output_tokens: 0,
                    output_tokens_details: None,
                    total_tokens: 0,
                },
                model: None,
                stop_reason: None,
            };
        }
    };

    // Claude: { usage: { input_tokens, output_tokens, cache_read_input_tokens, ... }, model, stop_reason }
    //   where input_tokens excludes cache_read_input_tokens and cache_creation_input_tokens.
    // Codex/OpenAI Responses: { usage: { input_tokens, input_tokens_details: { cached_tokens, ... },
    //   output_tokens, output_tokens_details: { reasoning_tokens }, total_tokens }, model, status }
    //   where input_tokens already includes cached_tokens.
    if let Some(usage) = obj.get("usage") {
        let input = usage
            .get("input_tokens")
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let exclusive_cache = usage.get("cache_read_input_tokens").is_some()
            || usage.get("cache_creation_input_tokens").is_some()
            || usage.get("cached_input_tokens").is_some()
            || usage.get("cache_write_input_tokens").is_some();
        let cached = usage
            .get("cache_read_input_tokens")
            .or_else(|| usage.get("cached_input_tokens"))
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
            })
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let cache_write = usage
            .get("cache_creation_input_tokens")
            .or_else(|| usage.get("cache_write_input_tokens"))
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cache_write_tokens"))
            })
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let total_input = if exclusive_cache {
            input.saturating_add(cached).saturating_add(cache_write)
        } else {
            input
        };
        let output_tokens_details = usage
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .or_else(|| usage.get("reasoning_output_tokens"))
            .and_then(Json::as_u64)
            .filter(|tokens| *tokens > 0 || usage.get("output_tokens_details").is_some())
            .map(|reasoning_tokens| OutputTokensDetails { reasoning_tokens });
        let model = obj
            .get("model")
            .or_else(|| obj.get("reported_model"))
            .and_then(Json::as_str)
            .map(str::to_owned);
        let stop = obj
            .get("stop_reason")
            .or_else(|| obj.get("status"))
            .and_then(Json::as_str)
            .map(str::to_owned);
        return ParsedUsage {
            usage: ModelCallUsage {
                input_tokens: total_input,
                input_tokens_details: InputTokensDetails {
                    cached_tokens: cached,
                    cache_write_tokens: cache_write,
                },
                output_tokens: output,
                output_tokens_details,
                total_tokens: total_input.saturating_add(output),
            },
            model,
            stop_reason: stop,
        };
    }

    // Antigravity/Gemini: { counters: { usage: { input, cached, output, reasoning, total } } }
    if let Some(counters) = obj.get("counters") {
        let usage = counters.get("usage");
        let input = usage
            .and_then(|u| u.get("input"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let cached = usage
            .and_then(|u| u.get("cached"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let output = usage
            .and_then(|u| u.get("output"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let reasoning = usage
            .and_then(|u| u.get("reasoning"))
            .and_then(Json::as_u64)
            .unwrap_or(0);
        let total_output = output.saturating_add(reasoning);
        return ParsedUsage {
            usage: ModelCallUsage {
                input_tokens: input,
                input_tokens_details: InputTokensDetails {
                    cached_tokens: cached,
                    cache_write_tokens: 0,
                },
                output_tokens: total_output,
                output_tokens_details: None,
                total_tokens: input.saturating_add(total_output),
            },
            model: None,
            stop_reason: None,
        };
    }

    ParsedUsage {
        usage: ModelCallUsage {
            input_tokens: 0,
            input_tokens_details: InputTokensDetails {
                cached_tokens: 0,
                cache_write_tokens: 0,
            },
            output_tokens: 0,
            output_tokens_details: None,
            total_tokens: 0,
        },
        model: obj.get("model").and_then(Json::as_str).map(str::to_owned),
        stop_reason: obj.get("status").and_then(Json::as_str).map(str::to_owned),
    }
}

fn extract_backend_decision_model(raw: &RawValue) -> Option<String> {
    let parsed: Json = serde_json::from_str(raw.get()).ok()?;
    let model = parsed.get("settings")?.get("model")?;
    if let Some(name) = model.as_str() {
        return (!name.is_empty()).then(|| name.to_owned());
    }
    let name = model.get("model")?.as_str()?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn estimate_model_out_cost(response: &RawValue, fallback_model: Option<&str>) -> Option<UsdAmount> {
    let obj: Json = serde_json::from_str(response.get()).ok()?;
    let model_str = obj
        .get("model")
        .or_else(|| obj.get("reported_model"))
        .and_then(Json::as_str)
        .or(fallback_model);

    if let Some(usage) = obj.get("usage") {
        if let Some(cost) = usage
            .get("estimated_cost")
            .and_then(|v| serde_json::from_value::<EstimatedUsdCost>(v.clone()).ok())
        {
            return Some(cost.amount());
        }
        if let Some(cost) = usage
            .get("reported_cost")
            .and_then(|v| serde_json::from_value::<ReportedCost>(v.clone()).ok())
        {
            return Some(cost.usd);
        }
        if let Some(usd) = usage
            .get("cost")
            .and_then(Json::as_f64)
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let nano_usd = (usd * 1e9).round() as u64;
            return Some(UsdAmount::from_nano_usd(nano_usd));
        }

        let model_str = model_str?;
        if let Ok(claude_model) = model_str.parse::<ClaudeModel>() {
            let input_tokens = usage.get("input_tokens").and_then(Json::as_u64).unwrap_or(0);
            let cache_read_input_tokens = usage
                .get("cache_read_input_tokens")
                .or_else(|| usage.get("cached_input_tokens"))
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let (cache_write_5m_input_tokens, cache_write_1h_input_tokens) =
                if let Some(created) = usage.get("cache_creation") {
                    (
                        created
                            .get("ephemeral_5m_input_tokens")
                            .and_then(Json::as_u64)
                            .unwrap_or(0),
                        created
                            .get("ephemeral_1h_input_tokens")
                            .and_then(Json::as_u64)
                            .unwrap_or(0),
                    )
                } else {
                    (
                        usage
                            .get("cache_creation_input_tokens")
                            .or_else(|| usage.get("cache_write_input_tokens"))
                            .and_then(Json::as_u64)
                            .unwrap_or(0),
                        0,
                    )
                };
            let fast_mode = obj.get("service_tier").and_then(Json::as_str) == Some("fast");
            return claude_model
                .estimate_cost(
                    ClaudeTokens {
                        input_tokens,
                        cache_read_input_tokens,
                        cache_write_5m_input_tokens,
                        cache_write_1h_input_tokens,
                        output_tokens,
                    },
                    fast_mode,
                )
                .map(|c| c.amount());
        }

        if let Some(codex_model) = Model::known(model_str) {
            if matches!(codex_model, Model::Custom(_) | Model::DaybreakBlue) {
                return None;
            }
            let raw_input = usage.get("input_tokens").and_then(Json::as_u64).unwrap_or(0);
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let cached_tokens = usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .or_else(|| usage.get("cached_input_tokens"))
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let cache_write_tokens = usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .or_else(|| usage.get("cache_write_input_tokens"))
                .and_then(Json::as_u64)
                .unwrap_or(0);
            let exclusive_cache = usage.get("cached_input_tokens").is_some()
                || usage.get("cache_write_input_tokens").is_some();
            let input_tokens = if exclusive_cache {
                raw_input
                    .saturating_add(cached_tokens)
                    .saturating_add(cache_write_tokens)
            } else {
                raw_input
            };
            let service_tier = match obj.get("service_tier").and_then(Json::as_str) {
                Some("priority") => ServiceTier::Priority,
                Some("fast") => ServiceTier::Fast,
                Some("ultrafast") => ServiceTier::Ultrafast,
                _ => ServiceTier::Standard,
            };
            return Some(
                estimate_tokens(
                    input_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    output_tokens,
                    codex_model,
                    service_tier,
                )
                .amount(),
            );
        }

        if let Some(cost) = estimate_gemini_cost(
            model_str,
            GeminiTokens {
                input_tokens: {
                    let raw_input = usage.get("input_tokens").and_then(Json::as_u64).unwrap_or(0);
                    let cached = usage
                        .get("cached_input_tokens")
                        .and_then(Json::as_u64)
                        .unwrap_or(0);
                    if usage.get("cached_input_tokens").is_some() {
                        raw_input.saturating_add(cached)
                    } else {
                        raw_input
                    }
                },
                cached_input_tokens: usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .or_else(|| usage.get("cached_input_tokens"))
                    .and_then(Json::as_u64)
                    .unwrap_or(0),
                output_tokens: usage
                    .get("output_tokens")
                    .and_then(Json::as_u64)
                    .unwrap_or(0),
            },
        ) {
            return Some(cost.amount());
        }
        return None;
    }

    if let Some(usage) = obj.get("counters").and_then(|c| c.get("usage")) {
        let model_str = model_str?;
        let input = usage.get("input").and_then(Json::as_u64).unwrap_or(0);
        let cached = usage.get("cached").and_then(Json::as_u64).unwrap_or(0);
        let output = usage.get("output").and_then(Json::as_u64).unwrap_or(0);
        let reasoning = usage.get("reasoning").and_then(Json::as_u64).unwrap_or(0);
        return estimate_gemini_cost(
            model_str,
            GeminiTokens {
                input_tokens: input,
                cached_input_tokens: cached,
                output_tokens: output.saturating_add(reasoning),
            },
        )
        .map(|c| c.amount());
    }

    None
}

fn extract_text(response: &RawValue) -> Option<String> {
    let parsed: Json = serde_json::from_str(response.get()).ok()?;

    // Claude: { content: [{ type: "text", text: "..." }, ...] }
    if let Some(content) = parsed.get("content").and_then(Json::as_array) {
        let mut text = String::new();
        for block in content {
            if block.get("type").and_then(Json::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Json::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
    }

    // Codex/OpenAI Responses: { output: [{ type: "message", content: [{ type: "output_text", text }] }] }
    if let Some(output) = parsed.get("output").and_then(Json::as_array) {
        let mut text = String::new();
        for item in output {
            let kind = item.get("type").and_then(Json::as_str);
            if kind == Some("message") {
                if let Some(content) = item.get("content").and_then(Json::as_array) {
                    for block in content {
                        if block.get("type").and_then(Json::as_str) == Some("output_text") {
                            if let Some(t) = block.get("text").and_then(Json::as_str) {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                        }
                    }
                }
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
    }

    // Antigravity/Gemini: { parts: [{ text: "..." }, ...] }
    if let Some(parts) = parsed.get("parts").and_then(Json::as_array) {
        let mut text = String::new();
        for part in parts {
            if let Some(t) = part.get("text").and_then(Json::as_str) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
        if !text.is_empty() {
            return Some(text);
        }
    }

    None
}

#[derive(Deserialize)]
struct Instructed<'a> {
    #[serde(borrow)]
    instruction: &'a RawValue,
}

fn instruction(value: &RawValue) -> Option<&RawValue> {
    serde_json::from_str::<Instructed<'_>>(value.get())
        .ok()
        .map(|prompt| prompt.instruction)
}

fn arguments(
    paging: &Paging,
    extract: &dyn Extract,
    call_id: &str,
    model_out: u64,
) -> Option<Box<RawValue>> {
    let (_, response) = paging.outputs.iter().find(|(seq, _)| *seq == model_out)?;
    let extracted = extract.blocks(response).ok()?;
    let input = extracted.blocks.iter().find_map(|block| match block {
        Block::ToolUse { id, input, .. } if id == call_id => Some(input),
        _ => None,
    })?;
    let bytes = extract.arguments(input).ok()?;
    RawValue::from_string(String::from_utf8(bytes).ok()?).ok()
}

#[derive(Deserialize)]
struct Succeeded {
    success: bool,
}

fn succeeded(output: &RawValue) -> Option<&'static str> {
    serde_json::from_str::<Succeeded>(output.get())
        .ok()
        .map(|output| {
            if output.success {
                "completed"
            } else {
                "failed"
            }
        })
}

fn derive_events(
    seq: u64,
    fact: &StoredFact,
    paging: &Paging,
    extract: &dyn Extract,
) -> Vec<Result<LoggedEvent, StoreError>> {
    let at = now();
    let base = seq.saturating_mul(SUB);
    match fact {
        Fact::Input(input @ Input {
            turn,
            kind: InputKind::Prompt,
            ..
        }) => {
            let cursor0 = seq.saturating_mul(SUB);
            let cursor1 = cursor0.saturating_add(1);
            let mut events = Vec::with_capacity(2);
            let body = event_body(
                "input.accepted",
                &InputAcceptedPayload {
                    kind: "prompt",
                    request_id: turn,
                    session_id: input.session_id.as_deref(),
                    input: match &input.value {
                        Value::Inline(value) => instruction(value),
                        Value::Blob(_) => None,
                    },
                    item_id: input.item_id.as_deref(),
                },
            );
            events.push(body.map(|body| logged(cursor0, Some(turn), at, body)));
            let started_body = event_body(
                "run.started",
                &RunStartedPayload {
                    request_id: turn,
                    model: None,
                    orchestration: None,
                    transport: None,
                    effort: None,
                    websocket_url: None,
                },
            );
            events.push(started_body.map(|body| logged(cursor1, Some(turn), at, body)));
            events
        }
        Fact::Input(
            input @ Input {
                turn,
                kind: InputKind::Steer { message_id },
                ..
            },
        ) => {
            let body = event_body(
                "input.accepted",
                &InputAcceptedPayload {
                    kind: "steer",
                    request_id: message_id.as_deref().unwrap_or(turn),
                    session_id: input.session_id.as_deref(),
                    input: match &input.value {
                        Value::Inline(value) => instruction(value),
                        Value::Blob(_) => None,
                    },
                    item_id: input.item_id.as_deref(),
                },
            );
            vec![body.map(|body| logged(base, Some(turn), at, body))]
        }
        Fact::ModelOut(model_out @ ModelOut {
            turn, response, ..
        }) => {
            let response_json = match response {
                Value::Inline(v) => v,
                _ => return Vec::new(),
            };
            let parsed = parse_usage(response_json);
            let mut events = Vec::new();

            let timing = if model_out.replayed {
                Some(TimingPayload { replayed: true })
            } else {
                None
            };
            let payload = ModelCallPayload {
                call_index: Some(seq),
                model: parsed.model.as_deref(),
                status: parsed.stop_reason.as_deref(),
                usage: parsed.usage,
                duration_ns: model_out.duration_ns,
                attempt: model_out.attempt.as_deref(),
                time_to_first_event_ns: model_out.time_to_first_event_ns,
                time_to_first_output_ns: model_out.time_to_first_output_ns,
                timing,
            };
            let body = event_body("model.call.completed", &payload);
            events.push(body.map(|body| logged(base, Some(turn), at, body)));

            if let Some(text) = extract_text(response_json) {
                let msg_payload = AssistantMessagePayload {
                    text: &text,
                    model_call_index: seq,
                };
                let msg_body = event_body("assistant.message", &msg_payload);
                events.push(
                    msg_body.map(|body| logged(base.saturating_add(1), Some(turn), at, body)),
                );
            }

            events
        }
        Fact::Intent(FactIntent {
            turn,
            call_id,
            tool,
            target,
            ..
        }) => {
            let used = match target {
                IntentTarget::ToolUse(used) => arguments(paging, extract, call_id, used.model_out),
                IntentTarget::Nested { .. } => None,
            };
            let (input, parent_call_id) = match target {
                IntentTarget::Nested { parent, input } => {
                    let v = match input {
                        Value::Inline(v) => Some(v.as_ref()),
                        _ => None,
                    };
                    (v, Some(parent.as_str()))
                }
                IntentTarget::ToolUse(_) => (used.as_deref(), None),
            };
            let body = event_body(
                "tool.call",
                &ToolCallPayload {
                    call_id,
                    tool,
                    arguments: input,
                    parent_call_id,
                },
            );
            vec![body.map(|body| logged(base, turn.as_deref(), at, body))]
        }
        Fact::EffectResult(FactEffectResult {
            call_id, output, duration_ns, status, tool, structured_result,
        }) => {
            let output_value = match output {
                Value::Inline(v) => v,
                _ => return Vec::new(),
            };
            let called = paging.calls.get(call_id);
            let turn = paging.turn_of(fact);
            let mut events = Vec::new();
            let mut offset: u64 = 0;
            if output_value.get().contains("_nanocode_code")
                && let Ok(parsed) = serde_json::from_str::<OutputCodeMetadata>(output_value.get())
                && let Some(code) = parsed.metadata.and_then(|meta| meta.code)
            {
                let parent_id = code.origin_call_id.as_deref().unwrap_or(call_id.as_str());
                // Reserve SUB - 1 for run.completed when this fact is the turn's last fact.
                let max_nested = usize::try_from((SUB - 2) / 2).unwrap_or(0);
                for nested in code.calls.iter().take(max_nested) {
                    if paging.calls.contains_key(nested.call_id.as_str()) {
                        continue;
                    }
                    let call_body = event_body(
                        "tool.call",
                        &ToolCallPayload {
                            call_id: nested.call_id.as_str(),
                            tool: nested.name.as_str(),
                            arguments: nested.input.as_deref(),
                            parent_call_id: Some(parent_id),
                        },
                    );
                    events.push(
                        call_body
                            .map(|body| logged(base.saturating_add(offset), turn, at, body)),
                    );
                    let result_body = raw(&TextResult {
                        text: nested.output.as_deref(),
                    })
                    .and_then(|result_raw| {
                        event_body(
                            "tool.result",
                            &ToolResultPayload {
                                call_id: nested.call_id.as_str(),
                                result: &result_raw,
                                duration_ns: nested.duration_ns,
                                started_after_ns: nested.started_after_ns,
                                status: nested
                                    .success
                                    .map(|ok| if ok { "completed" } else { "failed" }),
                                tool: Some(nested.name.as_str()),
                                structured_result: nested
                                    .structured_result
                                    .as_deref()
                                    .filter(|v| v.get() != "null"),
                                parent_call_id: Some(parent_id),
                            },
                        )
                    });
                    events.push(
                        result_body
                            .map(|body| logged(base.saturating_add(offset + 1), turn, at, body)),
                    );
                    offset = offset.saturating_add(2);
                }
            }
            let body = event_body(
                "tool.result",
                &ToolResultPayload {
                    call_id,
                    result: output_value,
                    duration_ns: *duration_ns,
                    started_after_ns: None,
                    status: status.as_deref().or_else(|| succeeded(output_value)),
                    tool: tool
                        .as_deref()
                        .or_else(|| called.map(|called| called.tool.as_str())),
                    structured_result: structured_result.as_deref(),
                    parent_call_id: None,
                },
            );
            events.push(
                body.map(|body| logged(base.saturating_add(offset), turn, at, body)),
            );
            events
        }
        Fact::Marker(Marker::Status {
            turn,
            status: TurnStatus::Finished { last, outcome, result, cost_usd },
        }) => {
            let status_str = match outcome {
                FactOutcome::Completed => "completed",
                FactOutcome::Failed => "failed",
                FactOutcome::Cancelled => "cancelled",
            };
            let event_type = match outcome {
                FactOutcome::Failed => "run.failed",
                _ => "run.completed",
            };
            let event_cursor = last.saturating_mul(SUB).saturating_add(SUB - 1);
            let body = event_body(
                event_type,
                &RunCompletedPayload {
                    request_id: turn,
                    status: status_str,
                    cost_usd: (*cost_usd).or_else(|| paging.estimated_cost(turn)),
                    error: finished_error(result),
                },
            );
            vec![body.map(|body| logged(event_cursor, Some(turn), at, body))]
        }
        Fact::Marker(Marker::ContextNotice {
            turn, role, text, after_model_call_index,
        }) => {
            let mapped_after = after_model_call_index.map(|index| {
                if paging.answering.as_deref() == Some(turn.as_str()) {
                    usize::try_from(index)
                        .ok()
                        .and_then(|ordinal| ordinal.checked_sub(1))
                        .and_then(|ordinal| paging.outputs.get(ordinal))
                        .map_or(index, |(model_seq, _)| *model_seq)
                } else {
                    index
                }
            });
            let body = event_body(
                "context.notice",
                &ContextNoticePayload {
                    role, text,
                    after_model_call_index: mapped_after,
                },
            );
            vec![body.map(|body| logged(base, Some(turn), at, body))]
        }
        Fact::Marker(Marker::RunConfig {
            turn, model, orchestration, transport, effort, websocket_url,
        }) => {
            let body = event_body(
                "run.started",
                &RunStartedPayload {
                    request_id: turn,
                    model: model.as_deref(),
                    orchestration: orchestration.as_deref(),
                    transport: transport.as_deref(),
                    effort: effort.as_deref(),
                    websocket_url: websocket_url.as_deref(),
                },
            );
            vec![body.map(|body| logged(base, Some(turn), at, body))]
        }
        _ => Vec::new(),
    }
}

impl GateLog {
    pub async fn page(&self, after: u64, limit: usize) -> Result<LogPage, StoreError> {
        self.paged(None, after, limit, None).await
    }

    pub async fn page_bounded(
        &self,
        after: u64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<LogPage, StoreError> {
        self.paged(None, after, limit, Some(max_bytes)).await
    }

    pub async fn turn_page(
        &self,
        request_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<LogPage, StoreError> {
        self.paged(Some(request_id), after, limit, None).await
    }

    pub async fn turn_page_bounded(
        &self,
        request_id: &str,
        after: u64,
        limit: usize,
        max_bytes: usize,
    ) -> Result<LogPage, StoreError> {
        self.paged(Some(request_id), after, limit, Some(max_bytes))
            .await
    }

    async fn compacted_away(&self, request_id: &str) -> Result<Option<TurnRecord>, StoreError> {
        let task = self.facts.task().await.map_err(refused)?;
        if !task.seen(prompt_id(request_id)).await.map_err(refused)? {
            return Ok(None);
        }
        Ok(Some(TurnRecord {
            request_id: request_id.to_owned(),
            state: TurnState::Completed,
            digest: String::new(),
            prompt: None,
            hand: None,
            metadata: raw(&Map::new())?,
            cancel_requested: false,
            note: None,
            first_seq: 0,
            last_seq: None,
            result: None,
            retry: None,
        }))
    }

    async fn archived(&self, request_id: &str) -> Result<Option<TurnRecord>, StoreError> {
        let wanted = request_id.to_owned();
        let found = self
            .facts
            .visit_from(0, Some(request_id), Archived::default(), move |held, _, fact| {
                held.visited(&wanted, fact)
            })
            .await?;
        if found.prompt.as_ref().is_some_and(|prompt| prompt.first.is_none()) {
            let wanted = request_id.to_owned();
            let index = self
                .facts
                .fold_turns(TurnIndex::default(), |index, fact| index.apply(fact, None))
                .await?;
            let (turns, _) = rebuilt(index)?;
            return Ok(turns.into_iter().find(|record| record.request_id == wanted));
        }
        found.record(request_id)
    }

    async fn paged(
        &self,
        request_id: Option<&str>,
        after: u64,
        limit: usize,
        max_bytes: Option<usize>,
    ) -> Result<LogPage, StoreError> {
        let query = Query {
            wanted: request_id.map(str::to_owned),
            after,
            through: (after.saturating_add(1) / SUB).saturating_sub(1),
            limit,
            max_bytes,
        };
        let extract = self.facts.extract();
        let paging = self
            .facts
            .visit_from(
                query.through,
                request_id,
                Paging::default(),
                move |page, seq, fact| page.visited(&query, &*extract, seq, fact),
            )
            .await?;
        let next_cursor = paging.events.last().map_or(after, |event| event.seq);
        Ok(LogPage {
            events: paging.events,
            next_cursor,
            has_more: paging.has_more,
        })
    }
}

struct Prompted {
    prompt: Box<RawValue>,
    metadata: Box<RawValue>,
    hand: Option<String>,
    first: Option<u64>,
}

#[derive(Default)]
struct Archived {
    prompt: Option<Prompted>,
    state: Option<TurnState>,
    note: Option<String>,
    last: Option<u64>,
    error: Option<String>,
}

impl Archived {
    fn visited(&mut self, wanted: &str, fact: &StoredFact) -> ControlFlow<()> {
        match fact {
            Fact::Input(Input {
                turn,
                kind: InputKind::Prompt,
                value: Value::Inline(value),
                metadata: Value::Inline(metadata),
                hand,
                first,
                ..
            }) if turn == wanted && self.prompt.is_none() => {
                self.prompt = Some(Prompted {
                    prompt: value.to_owned(),
                    metadata: metadata.to_owned(),
                    hand: hand.clone(),
                    first: *first,
                });
            }
            Fact::Marker(Marker::Status { turn, status })
                if turn == wanted && self.prompt.is_some() =>
            {
                match status {
                    TurnStatus::Finished { outcome, last, result, .. } => {
                        self.state = Some(state_of(outcome));
                        self.note = None;
                        self.last = Some(*last);
                        self.error = finished_error(result);
                        return ControlFlow::Break(());
                    }
                    TurnStatus::Interrupted { note } => self.note = Some(note.clone()),
                    TurnStatus::Running | TurnStatus::Cancelling | TurnStatus::Retrying { .. } => {}
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn record(self, request_id: &str) -> Result<Option<TurnRecord>, StoreError> {
        let Some(Prompted {
            prompt,
            metadata,
            hand,
            first,
        }) = self.prompt
        else {
            return Ok(None);
        };
        let prompt: Prompt = serde_json::from_str(prompt.get())
            .map_err(|error| invalid("decode a turn prompt", &error))?;
        let mut record = queued(
            request_id.to_owned(),
            prompt,
            hand,
            metadata,
            first.unwrap_or_default(),
        )?;
        record.state = self.state.unwrap_or(TurnState::Running);
        record.note = self.note;
        if let Some(last) = self.last {
            let mut fields = Map::new();
            if let Some(error) = self.error {
                fields.insert("error".to_owned(), Json::String(error));
            }
            let body = result_body(&record, record.state, &fields)?;
            record.last_seq = Some(last);
            record.result = Some(body);
        }
        Ok(Some(record))
    }
}

struct Query {
    wanted: Option<String>,
    after: u64,
    through: u64,
    limit: usize,
    max_bytes: Option<usize>,
}

#[derive(Default)]
struct TurnCost {
    nano_usd: u64,
    calls: usize,
    unpriced: bool,
}

#[derive(Default)]
struct Paging {
    events: Vec<LoggedEvent>,
    bytes: usize,
    has_more: bool,
    calls: HashMap<String, Called>,
    outputs: Vec<(u64, Box<RawValue>)>,
    answering: Option<String>,
    session_model: Option<String>,
    turn_models: HashMap<String, String>,
    costs: HashMap<String, TurnCost>,
}

struct Called {
    turn: Option<String>,
    tool: String,
}

impl Paging {
    fn visited(
        &mut self,
        query: &Query,
        extract: &dyn Extract,
        seq: u64,
        fact: &StoredFact,
    ) -> ControlFlow<()> {
        self.track_session_model(fact);
        let wanted = query.wanted.as_deref();
        if wanted.is_some_and(|wanted| self.turn_of(fact) != Some(wanted)) {
            return ControlFlow::Continue(());
        }
        self.track(seq, fact);
        let derived = if reach(seq, fact) <= query.through {
            Vec::new()
        } else {
            derive_events(seq, fact, self, extract)
        };
        self.settle(fact);
        for result in derived {
            let Ok(event) = result else {
                continue;
            };
            if event.seq <= query.after
                || wanted.is_some_and(|wanted| event.request_id.as_deref() != Some(wanted))
            {
                continue;
            }
            let size = event.event.get().len();
            if self.events.len() == query.limit
                || query
                    .max_bytes
                    .is_some_and(|max| !self.events.is_empty() && self.bytes + size > max)
            {
                self.has_more = true;
                return ControlFlow::Break(());
            }
            self.bytes += size;
            self.events.push(event);
        }
        ControlFlow::Continue(())
    }

    fn track_session_model(&mut self, fact: &StoredFact) {
        match fact {
            Fact::Decision(Decision::Route { model }) => {
                self.session_model = Some(model.clone());
            }
            Fact::Decision(Decision::Backend(raw)) => {
                if let Some(model) = extract_backend_decision_model(raw) {
                    self.session_model = Some(model);
                }
            }
            _ => {}
        }
    }

    fn track(&mut self, seq: u64, fact: &StoredFact) {
        match fact {
            Fact::Marker(Marker::RunConfig {
                turn,
                model: Some(model),
                ..
            }) => {
                self.turn_models.insert(turn.clone(), model.clone());
            }
            Fact::ModelOut(ModelOut {
                turn,
                response: Value::Inline(response),
                replayed,
                ..
            }) => {
                if self.answering.as_deref() != Some(turn) {
                    self.outputs.clear();
                    self.answering = Some(turn.clone());
                }
                self.outputs.push((seq, response.clone()));
                if !*replayed {
                    let entry = self.costs.entry(turn.clone()).or_default();
                    entry.calls += 1;
                    let fallback_model = self
                        .turn_models
                        .get(turn)
                        .or(self.session_model.as_ref())
                        .map(String::as_str);
                    match estimate_model_out_cost(response, fallback_model) {
                        Some(amount) => {
                            entry.nano_usd = entry.nano_usd.saturating_add(amount.nano_usd());
                        }
                        None => entry.unpriced = true,
                    }
                }
            }
            Fact::ModelOut(ModelOut {
                turn,
                replayed: false,
                ..
            }) => {
                let entry = self.costs.entry(turn.clone()).or_default();
                entry.calls += 1;
                entry.unpriced = true;
            }
            Fact::Intent(FactIntent {
                turn,
                call_id,
                tool,
                ..
            }) => {
                self.calls.insert(
                    call_id.clone(),
                    Called {
                        turn: turn.clone(),
                        tool: tool.clone(),
                    },
                );
            }
            Fact::Input(_)
            | Fact::ModelOut(_)
            | Fact::EffectResult(_)
            | Fact::Decision(_)
            | Fact::Base(_)
            | Fact::Marker(_) => {}
        }
    }

    fn estimated_cost(&self, turn: &str) -> Option<f64> {
        let cost = self.costs.get(turn)?;
        (cost.calls > 0 && !cost.unpriced)
            .then(|| UsdAmount::from_nano_usd(cost.nano_usd).as_f64())
    }

    fn settle(&mut self, fact: &StoredFact) {
        match fact {
            Fact::EffectResult(FactEffectResult { call_id, .. }) => {
                self.calls.remove(call_id);
            }
            Fact::Marker(Marker::Status {
                turn,
                status: TurnStatus::Finished { .. },
            }) => {
                self.costs.remove(turn);
                self.turn_models.remove(turn);
            }
            _ => {}
        }
    }

    fn turn_of<'a>(&'a self, fact: &'a StoredFact) -> Option<&'a str> {
        match fact {
            Fact::Input(Input { turn, .. })
            | Fact::ModelOut(ModelOut { turn, .. })
            | Fact::Marker(
                Marker::Status { turn, .. }
                | Marker::ContextNotice { turn, .. }
                | Marker::RunConfig { turn, .. },
            ) => Some(turn),
            Fact::Intent(FactIntent { turn, .. }) => turn.as_deref(),
            Fact::EffectResult(FactEffectResult { call_id, .. })
                if !sim::mutated(sim::Mutation::ResultsUnattributed) =>
            {
                self.calls
                    .get(call_id)
                    .and_then(|called| called.turn.as_deref())
            }
            Fact::EffectResult(_) | Fact::Decision(_) | Fact::Base(_) | Fact::Marker(_) => None,
        }
    }
}

fn reach(seq: u64, fact: &StoredFact) -> u64 {
    match fact {
        Fact::Marker(Marker::Status {
            status: TurnStatus::Finished { last, .. },
            ..
        }) => seq.max(*last),
        _ => seq,
    }
}

impl TurnLog for GateLog {
    fn turn<'a>(&'a self, request_id: &'a str) -> Logged<'a, Option<TurnRecord>> {
        let id = request_id.to_owned();
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                return self.with_sync(|state| {
                    Ok(state.position(&id).map(|index| state.turns[index].clone()))
                }).await;
            }
            let held = self
                .state()
                .await?
                .run(move |state| {
                    Box::pin(
                        async move { state.position(&id).map(|index| state.turns[index].clone()) },
                    )
                })
                .await
                .map_err(stopped)?;
            match held {
                Some(record) => Ok(Some(record)),
                None if sim::mutated(sim::Mutation::ArchivedTurnUnread) => Ok(None),
                None => match self.archived(request_id).await? {
                    Some(record) => Ok(Some(record)),
                    None => self.compacted_away(request_id).await,
                },
            }
        })
    }

    fn pending(&self) -> Logged<'_, Vec<TurnRecord>> {
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                return self.with_sync(|state| {
                    Ok(state.turns.iter().filter(|r| !r.state.is_terminal()).cloned().collect())
                }).await;
            }
            self.state().await?
                .run(|state| {
                    Box::pin(async move {
                        state
                            .turns
                            .iter()
                            .filter(|record| !record.state.is_terminal())
                            .cloned()
                            .collect()
                    })
                })
                .await
                .map_err(stopped)
        })
    }

    fn start<'a>(&'a self, request_id: &'a str) -> Logged<'a, Option<Started>> {
        Box::pin(async move {
            let result = self.started_unacked(request_id).await;
            self.acknowledge_started(&result).await?;
            result
        })
    }

    fn start_unacked<'a>(&'a self, request_id: &'a str) -> Logged<'a, Option<Started>> {
        Box::pin(self.started_unacked(request_id))
    }

    fn acknowledge(&self) -> Logged<'_, ()> {
        Box::pin(async move {
            if sim::mutated(sim::Mutation::SteerUnacked) {
                return Ok(());
            }
            self.facts.ack().await.map(drop).map_err(refused)
        })
    }

    fn acknowledge_start<'a>(&'a self, request_id: &'a str) -> Logged<'a, ()> {
        Box::pin(self.acknowledged(request_id))
    }

    fn finish<'a>(
        &'a self,
        request_id: &'a str,
        state: TurnState,
        fields: &'a Map<String, Json>,
    ) -> Logged<'a, Option<(TurnRecord, LoggedEvent)>> {
        let id = request_id.to_owned();
        let fields = fields.clone();
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
                let mut sh = slot.take().expect("the sync state is available");
                let result = sh.finished(&id, state, &fields).await;
                slot.put(sh);
                return result;
            }
            self.state().await?
                .run(move |held| Box::pin(async move { held.finished(&id, state, &fields).await }))
                .await
                .map_err(stopped)?
        })
    }

    fn cancel<'a>(
        &'a self,
        request_id: &'a str,
        fields: &'a Map<String, Json>,
    ) -> Logged<'a, Answered> {
        let id = request_id.to_owned();
        let fields = fields.clone();
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
                let mut sh = slot.take().expect("the sync state is available");
                let result = sh.cancelled(&id, &fields).await;
                slot.put(sh);
                return result;
            }
            self.state().await?
                .run(move |state| Box::pin(async move { state.cancelled(&id, &fields).await }))
                .await
                .map_err(stopped)?
        })
    }

    fn replace_queued<'a>(
        &'a self,
        request_id: &'a str,
        edit_id: &'a str,
        text: &'a str,
        steering: bool,
    ) -> Logged<'a, Guarded<Replaced>> {
        let (id, edit, text) = (request_id.to_owned(), edit_id.to_owned(), text.to_owned());
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                return self
                    .with_sync(|state| state.replaced(&id, &edit, &text, steering))
                    .await;
            }
            self.state()
                .await?
                .run(move |state| {
                    Box::pin(async move { state.replaced(&id, &edit, &text, steering) })
                })
                .await
                .map_err(stopped)?
        })
    }

    fn withdraw_steered<'a>(
        &'a self,
        request_id: &'a str,
        digest: &'a str,
    ) -> Logged<'a, Option<(TurnRecord, LoggedEvent)>> {
        let id = request_id.to_owned();
        let digest = digest.to_owned();
        Box::pin(async move {
            if self.mode == LogMode::Sync {
                let slot = self.sync_state.as_ref().expect("sync mode has a sync_state");
                let mut sh = slot.take().expect("the sync state is available");
                let result = sh.withdrawn(&id, &digest).await;
                slot.put(sh);
                return result;
            }
            self.state().await?
                .run(move |state| Box::pin(async move { state.withdrawn(&id, &digest).await }))
                .await
                .map_err(stopped)?
        })
    }
}

#[derive(Clone)]
pub struct GateTurns {
    log: Arc<GateLog>,
}

fn turn_error(error: StoreError) -> NanocodeError {
    NanocodeError::Backend {
        backend: "gate log",
        source: Arc::new(error),
    }
}

impl GateTurns {
    pub async fn open(facts: Arc<GateFactLog>, session_id: &str) -> Result<Self, StoreError> {
        Ok(Self {
            log: Arc::new(GateLog::open(facts, session_id).await?),
        })
    }

    #[must_use]
    pub fn log(&self) -> &GateLog {
        &self.log
    }

    /// Has starting a turn write its prompt as a gate before it returns:
    /// see [`GateLog::acknowledging`].
    #[must_use]
    pub fn acknowledging(self, acknowledges: bool) -> Self {
        let log = Arc::try_unwrap(self.log)
            .unwrap_or_else(|_arc| panic!("acknowledging called after the GateLog was shared"))
            .acknowledging(acknowledges);
        Self { log: Arc::new(log) }
    }

    pub async fn interrupted(&self) -> Result<Vec<(String, Prompt)>, StoreError> {
        Ok(TurnLog::pending(&*self.log)
            .await?
            .into_iter()
            .filter(|record| record.state == TurnState::Running)
            .filter_map(|record| record.prompt.map(|prompt| (record.request_id, prompt)))
            .collect())
    }

    /// Attach cell journal support to the underlying gate log.
    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn with_cells(mut self, cells: Arc<GateCells>) -> Self {
        let log = Arc::try_unwrap(self.log)
            .unwrap_or_else(|_arc| {
                // This should only be called right after open, before any clones.
                panic!("with_cells called after the GateLog was shared");
            })
            .with_cells(cells);
        self.log = Arc::new(log);
        self
    }

    /// A CellJournalSink backed by the gate store.
    #[cfg(not(nanocode_gates_only))]
    #[must_use]
    pub fn sink(&self) -> Option<Arc<dyn CellJournalSink>> {
        self.log.sink()
    }
}

async fn admitted(
    log: &GateLog,
    request_id: String,
    prompt: Prompt,
    start: bool,
) -> nanocode_agent_core::Result<TurnAdmission> {
    let submission = Submission {
        request_id,
        prompt,
        hand: None,
        metadata: raw(&Map::new()).map_err(turn_error)?,
    };
    match log.submit(&submission).await.map_err(turn_error)? {
        Submitted::Accepted { .. } => {}
        Submitted::Existing(record) if record.state.is_terminal() => {
            return Ok(TurnAdmission::Finished {
                report: record.report().map_err(turn_error)?,
            });
        }
        Submitted::Existing(_) => {}
        Submitted::Conflict(_) => {
            return Err(NanocodeError::InvalidRequest(format!(
                "request ID `{}` was submitted before with a different prompt",
                submission.request_id
            )));
        }
        Submitted::TooLarge { bytes, limit } => {
            return Err(NanocodeError::InvalidRequest(format!(
                "the prompt takes {bytes} bytes, over the session log's {limit}"
            )));
        }
    }
    if start {
        TurnLog::start(log, &submission.request_id)
            .await
            .map_err(turn_error)?;
    }
    Ok(TurnAdmission::Run)
}

impl DurableTurns for GateTurns {
    fn begin(
        &self,
        request_id: String,
        prompt: Prompt,
    ) -> BackendFuture<nanocode_agent_core::Result<TurnAdmission>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move { admitted(&log, request_id, prompt, true).await })
    }

    fn queue(
        &self,
        request_id: String,
        prompt: Prompt,
    ) -> BackendFuture<nanocode_agent_core::Result<TurnAdmission>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move { admitted(&log, request_id, prompt, false).await })
    }

    fn routed(
        &self,
        request_id: String,
        started: bool,
    ) -> BackendFuture<nanocode_agent_core::Result<()>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            if started {
                return TurnLog::start_unacked(&*log, &request_id)
                    .await
                    .map(drop)
                    .map_err(turn_error);
            }
            let fields = Map::from_iter([("steered".to_owned(), Json::Bool(true))]);
            TurnLog::cancel(&*log, &request_id, &fields)
                .await
                .map(drop)
                .map_err(turn_error)
        })
    }

    fn end(
        &self,
        request_id: String,
        ending: TurnEnding,
    ) -> BackendFuture<nanocode_agent_core::Result<()>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            let (state, fields) = match ending {
                TurnEnding::Completed { final_message, usage } => {
                    let mut fields = Map::new();
                    fields.insert("final_message".to_owned(), Json::String(final_message));
                    if let Some(usage) = usage {
                        if let Ok(v) = serde_json::to_value(&usage) {
                            fields.insert("usage".to_owned(), v);
                        }
                    }
                    (TurnState::Completed, fields)
                }
                TurnEnding::Cancelled => (
                    TurnState::Cancelled,
                    Map::from_iter([("cancelled".to_owned(), Json::Bool(true))]),
                ),
                TurnEnding::Failed(error) => (
                    TurnState::Failed,
                    Map::from_iter([("error".to_owned(), Json::String(error))]),
                ),
            };
            TurnLog::finish(&*log, &request_id, state, &fields)
                .await
                .map(drop)
                .map_err(turn_error)
        })
    }

    fn acknowledge(&self) -> BackendFuture<nanocode_agent_core::Result<()>> {
        let log = Arc::clone(&self.log);
        Box::pin(async move {
            log.facts
                .ack()
                .await
                .map(drop)
                .map_err(|error| turn_error(refused(error)))
        })
    }
}



fn finished_error(result: &RawValue) -> Option<String> {
    #[derive(Deserialize)]
    struct ErrorField {
        error: Option<String>,
    }
    serde_json::from_str::<ErrorField>(result.get())
        .ok()
        .and_then(|field| field.error)
        .filter(|error| !error.is_empty())
}

fn finished_cost_usd(fields: &Map<String, Json>) -> Option<f64> {
    fields
        .get("cost_usd")
        .and_then(Json::as_f64)
        .or_else(|| {
            fields
                .get("ok")
                .and_then(|ok| ok.get("usage"))
                .and_then(|usage| usage.get("estimated_cost"))
                .and_then(|cost| cost.get("usd"))
                .and_then(|usd| usd.as_f64().or_else(|| usd.as_str()?.parse::<f64>().ok()))
        })
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn parse_usage_claude_sums_cache_tokens_and_omits_reasoning() {
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "model": "claude-sonnet-4-6",
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 60,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 10,
                "output_tokens": 12
            }
        }))
        .unwrap();
        let parsed = parse_usage(&raw);
        let json = serde_json::to_value(&parsed.usage).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(parsed.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(json["input_tokens"], 100);
        assert_eq!(json["input_tokens_details"]["cached_tokens"], 30);
        assert_eq!(json["input_tokens_details"]["cache_write_tokens"], 10);
        assert_eq!(json["output_tokens"], 12);
        assert_eq!(json["total_tokens"], 112);
        assert!(json.get("output_tokens_details").is_none());
    }

    #[test]
    fn parse_usage_codex_keeps_inclusive_input_and_reasoning_tokens() {
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5.4",
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": { "cached_tokens": 40 },
                "output_tokens": 7,
                "output_tokens_details": { "reasoning_tokens": 3 },
                "total_tokens": 107
            }
        }))
        .unwrap();
        let parsed = parse_usage(&raw);
        let json = serde_json::to_value(&parsed.usage).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(parsed.stop_reason.as_deref(), Some("completed"));
        assert_eq!(json["input_tokens"], 100);
        assert_eq!(json["input_tokens_details"]["cached_tokens"], 40);
        assert_eq!(json["input_tokens_details"]["cache_write_tokens"], 0);
        assert_eq!(json["output_tokens"], 7);
        assert_eq!(json["output_tokens_details"]["reasoning_tokens"], 3);
        assert_eq!(json["total_tokens"], 107);
    }

    #[test]
    fn finished_cost_usd_reads_direct_or_nested_ok_usage_cost() {
        let direct: Map<String, Json> = serde_json::from_value(serde_json::json!({
            "cost_usd": 0.125
        }))
        .unwrap();
        assert_eq!(finished_cost_usd(&direct), Some(0.125));

        let nested_str: Map<String, Json> = serde_json::from_value(serde_json::json!({
            "ok": {
                "usage": {
                    "estimated_cost": { "usd": "0.00001836" }
                }
            }
        }))
        .unwrap();
        assert_eq!(finished_cost_usd(&nested_str), Some(0.00001836));

        let nested_num: Map<String, Json> = serde_json::from_value(serde_json::json!({
            "ok": {
                "usage": {
                    "estimated_cost": { "usd": 0.5 }
                }
            }
        }))
        .unwrap();
        assert_eq!(finished_cost_usd(&nested_num), Some(0.5));
    }

    #[test]
    fn parse_usage_and_cost_support_pi_model_response_shape() {
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "content": [{ "type": "text", "text": "done" }],
            "usage": {
                "input_tokens": 100,
                "cached_input_tokens": 50,
                "cache_write_input_tokens": 10,
                "output_tokens": 25,
                "reasoning_output_tokens": 8
            },
            "stop_reason": "end_turn",
            "reported_model": "gpt-6.2-astra"
        }))
        .unwrap();
        let parsed = parse_usage(&raw);
        let json = serde_json::to_value(&parsed.usage).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(parsed.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(json["input_tokens"], 160);
        assert_eq!(json["input_tokens_details"]["cached_tokens"], 50);
        assert_eq!(json["input_tokens_details"]["cache_write_tokens"], 10);
        assert_eq!(json["output_tokens"], 25);
        assert_eq!(json["output_tokens_details"]["reasoning_tokens"], 8);
        assert_eq!(json["total_tokens"], 185);
        assert!(estimate_model_out_cost(&raw, None).is_some());
    }
}
