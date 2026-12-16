use std::{collections::BTreeMap, future::Future, path::PathBuf, sync::Arc};

use nanocode_agent_core::{
    Agent, AgentEvents, BackendRegistration, BackendRequest, ExecutionPolicyDisposition,
    HarnessFamily, Lineage, ModelSelection, NanocodeError, Origin, Result as AgentResult,
    ServiceTier, Thinking, backend::BackendFuture, input::PromptMessage,
};
pub use nanocode_durability_core::{
    BlobKey, BlobStore, BlobUrl, BriefFilter, BriefState, Committed, ConcurrentIndex,
    EncodedPayload, Error, EventHits, EventPage, EventQuery, EventRange, FactLog, FactLogs,
    KnownSummary, ListedState, Migrated, Migration, MissingColumn, OperationStatus, OwnedCommit,
    OwnedState, OwnerId, OwnerToken, Result, Schema, Settle, SharedBlobStore, Sql, SqlAccess,
    SqlDialect, SqlRow, SqlStatement, StateCommit, StatePage, StateQuery, StateReader, StateStore,
    StateSummary, Statements, StepStatus, StoreError, StoreEvent, StoreFuture, StoreRecord,
    StoreUpdate, StoredState, SummaryFilter, SummaryUpdate, Transition, WakeRider, WakeSummary,
    base64_data_url, build_index_concurrently, drop_index_concurrently, get_blob, migrate_format,
    preview_text,
};
use nanocode_sync::{AtomMap, Budget, mpsc, oneshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod facts {
    pub use nanocode_durability_core::{
        Append, Base, BlobRef, BlockRef, COMPLETION_REQUEST_PREFIX, ContentRef, Decision, Digest,
        Divergence, DurableFold, EffectResult, Fact, FactLog, FactLogs, FactSink, FoldError,
        Folded, Input, InputKind, Intent, IntentTarget, MOVED, Marker, ModelOut, Opening, Outcome,
        OwnedFact, PENDING_AFTER, PackRead, PackSource, Packed, Replay, SectionSource, Seen,
        Snapshot, Split, Start, StoredFact, TurnStatus, VALUE_INLINE_BYTES, Value, Values,
        commit_fact, commit_fact_with, fold_facts, referenced,
    };
}

pub use nanocode_durability_core::TurnStatus as FactTurnStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnStatus {
    Pending,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredTurn {
    pub id: String,
    pub preview: Option<String>,
    pub status: TurnStatus,
    pub input: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepRecovery {
    Rerun,
    AtMostOnce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultTiming {
    Now,
    NextCommit,
}

impl ResultTiming {
    #[must_use]
    pub const fn of_batch(calls: usize) -> Self {
        if calls == 1 {
            Self::NextCommit
        } else {
            Self::Now
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialSettings {
    pub thinking: Thinking,
    pub service_tier: ServiceTier,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchBoundary {
    pub source_session_id: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_turn: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,

    pub model: ModelSelection,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    pub lineage: Lineage,

    #[serde(default)]
    pub created_at_ms: u64,

    #[serde(default)]
    pub updated_at_ms: u64,

    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_pruned: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<BranchBoundary>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_checkpoint: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial: Option<InitialSettings>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inherited_transcript: Vec<PromptMessage>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,

    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_events: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_preview: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited: Option<String>,
}

impl SessionRecord {
    #[must_use]
    pub fn root(
        session_id: impl Into<String>,
        model: ModelSelection,
        workspace: Option<PathBuf>,
    ) -> Self {
        let session_id = session_id.into();
        let now = nanocode_platform::unix_millis();
        Self {
            lineage: Lineage::root(session_id.clone()),
            session_id,
            model,
            provider: None,
            workspace,
            title: None,
            created_at_ms: now,
            updated_at_ms: now,
            history_pruned: false,
            branch: None,
            start_checkpoint: None,
            initial: None,
            inherited_transcript: Vec::new(),
            metadata: BTreeMap::new(),
            has_events: false,
            event_preview: None,
            inherited: None,
        }
    }

    #[must_use]
    pub fn family(&self) -> HarnessFamily {
        self.model.family()
    }

    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    #[must_use]
    pub fn with_lineage(mut self, lineage: Lineage) -> Self {
        self.lineage = lineage;
        self
    }

    #[must_use]
    pub fn with_inherited_transcript(mut self, transcript: Vec<PromptMessage>) -> Self {
        self.inherited_transcript = transcript;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub record: SessionRecord,
    pub preview: Option<String>,
}

fn origin_name(origin: Origin) -> Result<String> {
    let encoded = serde_json::to_value(origin)?;
    encoded
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidState("session origin did not serialize as a string".into()))
}

fn described(record: &SessionRecord, preview: Option<String>) -> Result<StateSummary> {
    let attributes = BTreeMap::from([
        ("model".to_owned(), record.model.to_string()),
        ("family".to_owned(), record.family().to_string()),
        ("origin".to_owned(), origin_name(record.lineage.origin)?),
    ]);
    Ok(StateSummary {
        scope: record
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.to_str())
            .map(str::to_owned),
        parent: record.lineage.parent_session_id.clone(),
        title: record.title.clone(),
        preview: preview.or_else(|| record.event_preview.clone()),
        attributes,
        updated_at_ms: record.updated_at_ms,
        value: serde_json::to_string(record)?,
    })
}

pub trait CheckpointFormat: Send + Sync + 'static {}

#[derive(Clone)]
pub struct SharedStore(Arc<StoreSlot>);

enum StoreCommand {
    ReadSummary {
        state_id: String,
        reply: oneshot::Sender<std::result::Result<Option<StateSummary>, StoreError>>,
    },
    RememberSummaries {
        summaries: Vec<KnownSummary>,
        reply: oneshot::Sender<std::result::Result<(), StoreError>>,
    },
}

struct StoreSlot {
    commands: mpsc::UnboundedSender<StoreCommand>,
    facts: Option<Arc<dyn FactLogs>>,
    facts_only: bool,
    supports_summaries: bool,
    summaries: AtomMap<String, StateSummary>,
    live: AtomMap<String, ()>,
}

impl StoreSlot {
    fn new<S: StateStore + 'static>(mut store: S) -> Self {
        let facts = store.facts();
        let facts_only = store.facts_only();
        let supports_summaries = store.supports_summaries();
        let (tx, mut rx) = mpsc::unbounded_channel::<StoreCommand>();
        nanocode_platform::spawn(async move {
            while let Some(command) = rx.recv().await {
                match command {
                    StoreCommand::ReadSummary { state_id, reply } => {
                        let _ = reply.send(store.read_summary(&state_id).await);
                    }
                    StoreCommand::RememberSummaries { summaries, reply } => {
                        let _ = reply.send(store.remember_summaries(summaries).await);
                    }
                }
            }
        });
        Self {
            commands: tx,
            facts,
            facts_only,
            supports_summaries,
            summaries: AtomMap::default(),
            live: AtomMap::default(),
        }
    }

    async fn read_summary(
        &self,
        state_id: &str,
    ) -> std::result::Result<Option<StateSummary>, StoreError> {
        if let Some(cached) = self.summaries.get(state_id) {
            return Ok(Some(cached));
        }
        if !self.supports_summaries {
            return Ok(None);
        }
        let (reply, rx) = oneshot::channel();
        self.commands
            .send(StoreCommand::ReadSummary {
                state_id: state_id.to_owned(),
                reply,
            })
            .map_err(|_| StoreError::Backend("store closed".into()))?;
        let found = rx
            .await
            .map_err(|_| StoreError::Backend("store closed".into()))??;
        if let Some(ref summary) = found {
            self.summaries.insert(state_id.to_owned(), summary.clone());
        }
        Ok(found)
    }

    async fn remember_summaries(
        &self,
        summaries: Vec<KnownSummary>,
    ) -> std::result::Result<(), StoreError> {
        for item in &summaries {
            if let Some(ref summary) = item.summary {
                self.summaries
                    .insert(item.state_id.clone(), summary.clone());
            } else {
                self.summaries.remove_if(&item.state_id, |_| true);
            }
        }
        if !self.supports_summaries || summaries.is_empty() {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        self.commands
            .send(StoreCommand::RememberSummaries { summaries, reply })
            .map_err(|_| StoreError::Backend("store closed".into()))?;
        rx.await
            .map_err(|_| StoreError::Backend("store closed".into()))?
    }
}

#[derive(Clone)]
pub struct SessionStore {
    slot: Arc<StoreSlot>,
    records: Arc<AtomMap<String, SessionRecord>>,
    memory_budget: Option<Arc<Budget>>,
}

impl SessionStore {
    pub fn new(store: impl StateStore + 'static) -> Result<Self> {
        Ok(Self {
            slot: Arc::new(StoreSlot::new(store)),
            records: Arc::new(AtomMap::default()),
            memory_budget: None,
        })
    }

    #[must_use]
    pub fn same_store(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
    }

    #[must_use]
    pub fn with_memory_budget(mut self, budget: Budget) -> Self {
        self.memory_budget = Some(Arc::new(budget));
        self
    }

    pub async fn flush(&self) -> Result<()> {
        Ok(())
    }

    pub fn register_format(&self, _format: Arc<dyn CheckpointFormat>) -> Result<()> {
        Ok(())
    }

    #[must_use]
    pub fn facts_only(&self) -> bool {
        self.slot.facts_only
    }

    #[must_use]
    pub fn facts(&self) -> Option<Arc<dyn FactLogs>> {
        self.slot.facts.clone()
    }

    #[must_use]
    pub fn memory_budget(&self) -> Option<Arc<Budget>> {
        self.memory_budget.clone()
    }

    pub async fn summary(&self, id: &str) -> Result<Option<SessionSummary>> {
        if let Some(record) = self.records.get(id) {
            return Ok(Some(SessionSummary {
                preview: record.event_preview.clone(),
                record,
            }));
        }
        if let Some(summary) = self.slot.read_summary(id).await? {
            if let Ok(record) = serde_json::from_str::<SessionRecord>(&summary.value) {
                self.records.insert(id.to_owned(), record.clone());
                return Ok(Some(SessionSummary {
                    record,
                    preview: summary.preview,
                }));
            }
        }
        Ok(None)
    }

    pub async fn record(&self, id: &str) -> Result<Option<SessionRecord>> {
        Ok(self.summary(id).await?.map(|summary| summary.record))
    }

    pub async fn session(&self, record: SessionRecord) -> Result<DurableSession> {
        let id = record.session_id.clone();
        let summary = described(&record, None)?;
        self.slot.summaries.insert(id.clone(), summary);
        self.records.insert(id.clone(), record.clone());
        Ok(self.durable_session(id, Some(record)))
    }

    pub async fn prepare_session(&self, record: SessionRecord) -> Result<DurableSession> {
        self.session(record).await
    }

    pub fn open_durable(
        &self,
        id: impl Into<String>,
        record: Option<SessionRecord>,
    ) -> DurableSession {
        self.durable_session(id.into(), record)
    }

    fn durable_session(&self, state_id: String, record: Option<SessionRecord>) -> DurableSession {
        self.slot.live.insert(state_id.clone(), ());
        DurableSession {
            state_id,
            slot: Arc::clone(&self.slot),
            memory_budget: self.memory_budget.clone(),
            record,
        }
    }

    async fn facts_turns(&self, id: &str) -> Result<Option<Vec<StoredTurn>>> {
        let Some(facts) = self.slot.facts.as_ref() else {
            return Ok(None);
        };
        if let Some(history) = facts.typed_history(id.to_owned()).await? {
            let turns = history
                .turns
                .into_iter()
                .map(|turn| StoredTurn {
                    id: turn.id,
                    preview: turn.preview,
                    status: match turn.status {
                        nanocode_durability_core::FactTurnStatus::Completed => {
                            TurnStatus::Completed
                        }
                        nanocode_durability_core::FactTurnStatus::Failed => TurnStatus::Failed,
                        nanocode_durability_core::FactTurnStatus::Cancelled => {
                            TurnStatus::Cancelled
                        }
                        nanocode_durability_core::FactTurnStatus::Pending => TurnStatus::Pending,
                    },
                    input: turn.input,
                })
                .collect();
            return Ok(Some(turns));
        }
        let Some(mut history) = facts.history(id.to_owned()).await? else {
            return Ok(None);
        };
        let Value::Array(listed) = history["turns"].take() else {
            return Err(Error::InvalidState(
                "a gate log history carries no turns".to_owned(),
            ));
        };
        let turns = listed
            .into_iter()
            .map(|mut turn| {
                let status = match turn["status"].as_str() {
                    Some("completed") => TurnStatus::Completed,
                    Some("failed") => TurnStatus::Failed,
                    Some("cancelled") => TurnStatus::Cancelled,
                    Some("pending") => TurnStatus::Pending,
                    other => {
                        return Err(Error::InvalidState(format!(
                            "a gate log turn has status {other:?}"
                        )));
                    }
                };
                let id = turn["id"]
                    .as_str()
                    .ok_or_else(|| Error::InvalidState("a gate log turn has no id".to_owned()))?
                    .to_owned();
                Ok(StoredTurn {
                    id,
                    preview: turn["preview"].as_str().map(str::to_owned),
                    status,
                    input: turn["input"].take(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(turns))
    }

    pub async fn pending_turns(&self, id: &str) -> Result<Vec<StoredTurn>> {
        if self.slot.live.get(id).is_some() {
            return Ok(Vec::new());
        }
        match self.facts_turns(id).await? {
            Some(turns) => Ok(turns
                .into_iter()
                .filter(|turn| turn.status == TurnStatus::Pending)
                .collect()),
            None => Ok(Vec::new()),
        }
    }

    pub async fn turn(&self, id: &str, request_id: &str) -> Result<Option<StoredTurn>> {
        match self.facts_turns(id).await? {
            Some(turns) => Ok(turns.into_iter().find(|turn| turn.id == request_id)),
            None => Ok(None),
        }
    }

    pub async fn completed_after(&self, _id: &str, _request_id: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    pub async fn answers_after(
        &self,
        id: &str,
        request_id: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        let Some(facts) = self.slot.facts.as_ref() else {
            return Ok(None);
        };
        Ok(facts
            .answers_after(id.to_owned(), request_id.to_owned())
            .await?)
    }

    pub async fn steer_read(&self, id: &str, message_id: &str) -> Result<Option<bool>> {
        let Some(facts) = self.slot.facts.as_ref() else {
            return Ok(None);
        };
        if let Some(read) = facts
            .steer_read(id.to_owned(), message_id.to_owned())
            .await?
        {
            return Ok(read);
        }
        Ok(None)
    }
}

pub trait IntoSessionStore {
    fn into_session_store(self) -> Result<SessionStore>;
}

impl IntoSessionStore for SessionStore {
    fn into_session_store(self) -> Result<SessionStore> {
        Ok(self)
    }
}

impl<S: StateStore + 'static> IntoSessionStore for S {
    fn into_session_store(self) -> Result<SessionStore> {
        SessionStore::new(self)
    }
}

#[derive(Clone)]
pub struct DurableSession {
    state_id: String,
    slot: Arc<StoreSlot>,
    memory_budget: Option<Arc<Budget>>,
    record: Option<SessionRecord>,
}

impl DurableSession {
    #[must_use]
    pub fn state_id(&self) -> &str {
        &self.state_id
    }

    #[must_use]
    pub fn facts(&self) -> Option<Arc<dyn FactLogs>> {
        self.slot.facts.clone()
    }

    #[must_use]
    pub fn facts_only(&self) -> bool {
        self.slot.facts_only
    }

    #[must_use]
    pub fn memory_budget(&self) -> Option<Arc<Budget>> {
        self.memory_budget.clone()
    }

    #[must_use]
    pub fn record(&self) -> Option<&SessionRecord> {
        self.record.as_ref()
    }

    #[must_use]
    pub fn with_memory_budget(mut self, budget: Option<Arc<Budget>>) -> Self {
        self.memory_budget = budget;
        self
    }

    pub async fn read_summary(&self) -> std::result::Result<Option<StateSummary>, StoreError> {
        self.slot.read_summary(&self.state_id).await
    }

    pub async fn remember_summary(
        &self,
        summary: StateSummary,
    ) -> std::result::Result<(), StoreError> {
        self.slot
            .remember_summaries(vec![KnownSummary {
                state_id: self.state_id.clone(),
                revision: 0,
                summary: Some(summary),
            }])
            .await
    }

    #[must_use]
    pub fn shared_store(&self) -> SharedStore {
        SharedStore(Arc::clone(&self.slot))
    }

    pub async fn open_shared_described(
        store: SharedStore,
        state_id: String,
        memory_budget: Option<Arc<Budget>>,
        record: Option<SessionRecord>,
    ) -> Result<Self> {
        if let Some(ref record) = record {
            let summary = described(record, None)?;
            store.0.summaries.insert(state_id.clone(), summary);
        }
        Ok(Self {
            state_id,
            slot: store.0,
            memory_budget,
            record,
        })
    }
}

pub trait DurableAgentExt: Sized {
    fn durability(self, state: DurableSession) -> impl Future<Output = AgentResult<Self>>;
}

pub trait DurableBackendRegistration: BackendRegistration {
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        None
    }

    fn build_durable(
        &self,
        _request: BackendRequest,
        _state: DurableSession,
    ) -> BackendFuture<AgentResult<(Agent, AgentEvents)>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "durability",
            })
        })
    }
}

#[must_use]
pub fn agent_store_error(error: StoreError) -> NanocodeError {
    agent_error(error.into())
}

pub fn agent_error(error: Error) -> NanocodeError {
    if matches!(
        error,
        Error::SteerConflict { .. }
            | Error::SteerWithdrawn { .. }
            | Error::SteerUnknown { .. }
            | Error::SteerRangeExhausted { .. }
            | Error::SessionExists { .. }
    ) {
        return NanocodeError::InvalidRequest(error.to_string());
    }
    let disposition = match &error {
        Error::Store(StoreError::NotCommitted(_) | StoreError::Queued { .. })
        | Error::OperationBlocked { .. }
        | Error::OperationActive { .. } => ExecutionPolicyDisposition::Retry,
        Error::Store(
            StoreError::Fenced
            | StoreError::Unadmitted { .. }
            | StoreError::Conflict { .. }
            | StoreError::Backend(_)
            | StoreError::Unanswered { .. },
        )
        | Error::ModelOwnerFenced
        | Error::DriverStopped => ExecutionPolicyDisposition::Reopen,
        _ => ExecutionPolicyDisposition::Fatal,
    };
    NanocodeError::execution_policy_with_disposition("durability", disposition, error)
}
