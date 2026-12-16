use nanocode_tool_host::turn_types::Unfit;
use serde::Serialize;
use serde_json::value::RawValue;

use crate::{
    durability::StoreError,
    session_log::{LoggedEvent, TurnRecord},
    turn_inbox::Envelope,
    turn_log::Recording,
};

fn encoding(error: serde_json::Error) -> StoreError {
    StoreError::NotCommitted(format!("encode log record: {error}"))
}

pub(crate) fn raw(value: &impl Serialize) -> Result<Box<RawValue>, StoreError> {
    serde_json::value::to_raw_value(value).map_err(encoding)
}

pub(crate) fn logged(
    seq: u64,
    request_id: Option<&str>,
    at: u64,
    event: Box<RawValue>,
) -> LoggedEvent {
    LoggedEvent {
        seq,
        request_id: request_id.map(str::to_owned),
        created_at: at,
        event,
    }
}

pub(crate) fn encoded_live(
    recording: &Recording<'_>,
) -> Result<Vec<(Box<RawValue>, Option<String>)>, String> {
    let mut encoded = Vec::with_capacity(recording.events.len());
    for (event, request_id) in recording.events.iter().zip(recording.request_ids) {
        let live = serde_json::value::to_raw_value(&Envelope {
            event,
            annotation: recording.annotation,
        })
        .map_err(|error| format!("encode agent event: {error}"))?;
        encoded.push((live, request_id.clone()));
    }
    Ok(encoded)
}

#[derive(Debug)]
pub enum WakeError {
    Full { max: usize },
    Store(StoreError),
    Unfit(Unfit),
}

impl std::fmt::Display for WakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full { max } => write!(
                formatter,
                "this session already holds its {max} wakes: disarm one or raise the policy's wakes_max"
            ),
            Self::Store(error) => error.fmt(formatter),
            Self::Unfit(unfit) => unfit.fmt(formatter),
        }
    }
}

impl std::error::Error for WakeError {}

impl From<StoreError> for WakeError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Heard {
    pub full: Vec<(String, u64)>,
    pub heard: Vec<(String, u64)>,
}

#[derive(Clone, Debug)]
pub enum Fire {
    Fired {
        event: LoggedEvent,
        next: Option<u64>,
        record: TurnRecord,
    },
    NotDue,
    Stale,
    Taken(TurnRecord),
}
