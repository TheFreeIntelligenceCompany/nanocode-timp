mod blob;
mod fact;
mod fact_log;
mod migrated;
mod payload;
pub mod sim;
mod sql;
mod staged;
mod state;
mod store;
mod text;
mod wake;

pub use blob::{BlobKey, BlobStore, BlobUrl, SharedBlobStore, base64_data_url, get_blob};
pub use fact::{
    AgentMessageInput, Base, BlobRef, BlockRef, COMPLETION_REQUEST_PREFIX, ContentRef,
    DIGEST_BYTES, Decision, Digest, Divergence, DurableFold, EffectResult, Fact, FactSink,
    FoldError, Folded, Input, InputKind, Intent, IntentTarget, MARKER_FORMATS, MOVED, Marker,
    MarkerFormat, ModelOut, Outcome, OwnedFact, PENDING_AFTER, PackRead, PackSource, Packed,
    SectionSource, Seen, Snapshot, Split, Start, StoredFact, TurnStatus, VALUE_INLINE_BYTES, Value,
    Values, moved_after, pending_after, referenced,
};
pub use fact_log::{
    Append, FactHistory, FactLog, FactLogs, FactToolOutcome, FactTranscriptItem, FactTurn,
    FactTurnStatus, Opening, Replay, commit_fact, commit_fact_with, fold_facts,
};
pub use migrated::Migrated;
pub use payload::EncodedPayload;
pub use sql::{
    Collected, ConcurrentIndex, Migration, MissingColumn, Purged, Schema, Sql, SqlAccess,
    SqlDialect, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, SqlStore, Unreachable,
    build_index_concurrently, drop_index_concurrently, migrate_format, migrate_format_after_miss,
    migrate_format_then,
};
pub use staged::{StagedStore, StagedWrites};
pub use state::{
    CoveredPage, DurableCheckpoint, FirstReceipt, IdentifiedSteerReceipt, JournalState,
    OperationState, OperationStatus, Operations, RetainedCheckpoint, SteerScan, SteerState,
    StepState, StepStatus, Transition,
};
pub use store::{
    BriefFilter, BriefState, ChildPlace, ChildScopes, Colocation, Committed, EventCursor, EventHit,
    EventHits, EventOrder, EventPage, EventQuery, EventRange, IndexedState, KnownSummary, Lease,
    ListedState, ListedSummary, Loading, MemoryBudgeted, OwnedCommit, OwnedState, OwnerId,
    OwnerToken, Settle, StateCommit, StateCursor, StatePage, StateQuery, StateReader, StateStore,
    StateSummary, StoreError, StoreEvent, StoreFuture, StoreHandles, StoreRecord, StoreReplacement,
    StoreUpdate, StoredEvent, StoredState, SummaryFilter, SummaryUpdate, preview_text,
    prompt_preview, prompt_text,
};
pub use text::Text;
pub use wake::{Statements, WakeRider, WakeSummary};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    SteerConflict {
        message_id: String,
    },

    SteerWithdrawn {
        message_id: String,
    },

    SteerUnknown {
        message_id: String,
    },

    SteerRangeExhausted {
        operation_id: String,
    },

    Store(StoreError),

    Decode {
        revision: u64,

        source: serde_json::Error,
    },

    InvalidState(String),

    StepChanged {
        operation_id: String,
        step_id: String,
    },

    OperationConflict {
        operation_id: String,
    },

    OperationBlocked {
        operation_id: String,

        pending_id: String,
    },

    StepNotStarted {
        operation_id: String,

        step_id: String,
    },

    OperationTerminal {
        operation_id: String,
    },

    OperationActive {
        operation_id: String,
    },

    ModelOwnerActive,

    ModelOwnerFenced,

    OperationNotClaimed {
        operation_id: String,
    },

    AttemptNotStarted {
        operation_id: String,
    },

    AttemptActive {
        operation_id: String,
    },

    CancellationCheckpointRequired {
        operation_id: String,
    },

    RuntimeUnavailable,

    DriverStopped,

    UnsupportedFamily(String),

    SessionNotFound {
        session_id: String,
    },

    SessionExists {
        session_id: String,
    },

    InvalidPayload(serde_json::Error),

    MissingPayload {
        part: PayloadPart,
        key: String,
        of: Option<String>,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SteerConflict { message_id } => write!(
                formatter,
                "steering message `{message_id}` already has different input"
            ),
            Self::SteerWithdrawn { message_id } => {
                write!(formatter, "steering message `{message_id}` was withdrawn")
            }
            Self::SteerUnknown { message_id } => write!(
                formatter,
                "steering message `{message_id}` cannot be carried: the session pruned receipts that may hold it"
            ),
            Self::SteerRangeExhausted { operation_id } => write!(
                formatter,
                "carried steers would exceed operation `{operation_id}`'s steer counter range"
            ),
            Self::Store(value) => std::fmt::Display::fmt(value, formatter),
            Self::Decode { revision, source } => write!(
                formatter,
                "durability state at revision {revision} is invalid: {source}"
            ),
            Self::InvalidState(value) => write!(formatter, "invalid durability state: {value}"),
            Self::StepChanged {
                operation_id,
                step_id,
            } => write!(
                formatter,
                "invalid durability state: step `{step_id}` in operation `{operation_id}` changed definition"
            ),
            Self::OperationConflict { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` already has different input"
            ),
            Self::OperationBlocked {
                operation_id,
                pending_id,
            } => write!(
                formatter,
                "durable operation `{operation_id}` is blocked by unfinished operation `{pending_id}`"
            ),
            Self::StepNotStarted {
                operation_id,
                step_id,
            } => write!(
                formatter,
                "durable step `{step_id}` in operation `{operation_id}` was not started"
            ),
            Self::OperationTerminal { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` is already terminal"
            ),
            Self::OperationActive { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` is already active"
            ),
            Self::ModelOwnerActive => {
                formatter.write_str("durability state has a live authoritative model owner")
            }
            Self::ModelOwnerFenced => {
                formatter.write_str("durability model owner was fenced by a newer owner")
            }
            Self::OperationNotClaimed { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` is not claimed by this owner"
            ),
            Self::AttemptNotStarted { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` has not begun an attempt"
            ),
            Self::AttemptActive { operation_id } => write!(
                formatter,
                "durable operation `{operation_id}` already has an active attempt"
            ),
            Self::CancellationCheckpointRequired { operation_id } => write!(
                formatter,
                "active durable operation `{operation_id}` cancellation requires a checkpoint"
            ),
            Self::RuntimeUnavailable => {
                formatter.write_str("durability requires an active Tokio runtime")
            }
            Self::DriverStopped => formatter.write_str("durability driver stopped"),
            Self::UnsupportedFamily(value) => write!(
                formatter,
                "no checkpoint format is registered for harness family `{value}`"
            ),
            Self::SessionNotFound { session_id } => {
                write!(formatter, "unknown session `{session_id}`")
            }
            Self::SessionExists { session_id } => write!(
                formatter,
                "session `{session_id}` already exists; open it instead"
            ),
            Self::InvalidPayload(value) => {
                write!(formatter, "durability payload is invalid JSON: {value}")
            }
            Self::MissingPayload { part, key, of } => {
                write!(
                    formatter,
                    "invalid durability state: missing payload {part} {key}"
                )?;
                match of {
                    Some(of) => write!(formatter, " of {of}"),
                    None => Ok(()),
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayloadPart {
    Record,
    Chunk,
    Manifest,
}

impl std::fmt::Display for PayloadPart {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Record => "record",
            Self::Chunk => "chunk",
            Self::Manifest => "manifest",
        })
    }
}

impl Error {
    #[must_use]
    pub fn missing_payload(part: PayloadPart, key: impl Into<String>, of: Option<String>) -> Self {
        let missing = Self::MissingPayload {
            part,
            key: key.into(),
            of,
        };
        if sim::mutated(sim::Mutation::PayloadMissingUntyped) {
            return Self::InvalidState(
                missing
                    .to_string()
                    .trim_start_matches("invalid durability state: ")
                    .to_owned(),
            );
        }
        missing
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(value) => std::error::Error::source(value),
            Self::Decode { source, .. } => Some(source),
            Self::InvalidPayload(value) => Some(value),
            _ => None,
        }
    }
}

impl From<StoreError> for Error {
    fn from(source: StoreError) -> Self {
        Self::Store(source)
    }
}

impl From<serde_json::Error> for Error {
    fn from(source: serde_json::Error) -> Self {
        Self::InvalidPayload(source)
    }
}
