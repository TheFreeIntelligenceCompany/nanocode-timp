//! The turn records a gate log names, folded once so a resumed session reads them from its fold
//! snapshot instead of decoding every turn's input again.
//!
//! A session host (the agent runtime's gate log) keeps a record of each recent turn: its prompt,
//! hand and metadata while it runs, and how it finished. It used to rebuild them on every open
//! from all the turn facts the live gates hold, which decodes every prompt a session ever took.
//! [TurnIndex] is that rebuild as a fold over the facts, so it can stop and resume: a fold
//! snapshot carries the index through its live gates ([SnapshotTurns]), and a reopened session
//! applies only the gates after it.

use nanocode_durability_core::{
    Fact, Input, InputKind, Marker, Outcome as FactOutcome, StoredFact, TurnStatus, Value,
    moved_after, pending_after,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// One turn a session host keeps a record of.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IndexedTurn {
    pub request_id: String,
    pub prompt: Box<RawValue>,
    pub metadata: Box<RawValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand: Option<String>,
    pub first_seq: u64,
    /// How the turn finished; none while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<FactOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steered: bool,
}

/// A queued turn the session accepted as a steer into a running turn, kept until that turn reads
/// it (the queued turn closes as steered) or the queued turn starts on its own.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IndexedSteer {
    pub request_id: String,
    pub prompt: Box<RawValue>,
    pub first_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bound: bool,
}

/// The turns a session host keeps, and the event sequence its turn facts reach.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TurnIndex {
    pub turns: Vec<IndexedTurn>,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steers: Vec<IndexedSteer>,
}

impl TurnIndex {
    /// Folds one fact in. A prompt opens a turn once (a prompt for a turn it holds is ignored); a
    /// finished status closes it and retires the oldest closed turns past window; an interrupted
    /// status notes it. Every other fact leaves the index as it is.
    pub fn apply(&mut self, fact: &StoredFact, window: Option<u64>) {
        match fact {
            Fact::Input(Input {
                turn,
                kind: InputKind::Prompt,
                value: Value::Inline(value),
                metadata: Value::Inline(metadata),
                hand,
                first,
                ..
            }) => {
                if self.turns.iter().any(|held| held.request_id == *turn) {
                    return;
                }
                self.steers.retain(|steer| steer.request_id != *turn);
                let first_seq = first.unwrap_or(self.seq + 1);
                self.seq = self.seq.max(first_seq);
                self.turns.push(IndexedTurn {
                    request_id: turn.clone(),
                    prompt: value.clone(),
                    metadata: metadata.clone(),
                    hand: hand.clone(),
                    first_seq,
                    outcome: None,
                    note: None,
                    last_seq: None,
                    error: None,
                    steered: false,
                });
            }
            Fact::Input(Input {
                turn,
                kind:
                    InputKind::Steer {
                        message_id: Some(message_id),
                    },
                value: Value::Inline(value),
                metadata: Value::Inline(metadata),
                ..
            }) => self.steer(turn, message_id, value, metadata),
            Fact::ModelOut(_) => self.read(window),
            Fact::Marker(Marker::Status { turn, status }) => {
                if let TurnStatus::Finished { outcome, .. } = status {
                    self.target_finished(turn, *outcome, window);
                }
                let Some(held) = self.turns.iter_mut().find(|held| held.request_id == *turn) else {
                    return;
                };
                match status {
                    TurnStatus::Finished { outcome, result, .. } => {
                        self.seq += 1;
                        held.outcome = Some(*outcome);
                        held.note = None;
                        held.last_seq = Some(self.seq);
                        held.error = finished_error(result);
                        self.retire(window);
                    }
                    TurnStatus::Interrupted { note } => held.note = Some(note.clone()),
                    TurnStatus::Running | TurnStatus::Cancelling | TurnStatus::Retrying { .. } => {}
                }
            }
            Fact::Input(_)
            | Fact::Intent(_)
            | Fact::EffectResult(_)
            | Fact::Decision(_)
            | Fact::Base(_)
            | Fact::Marker(_) => {}
        }
    }

    fn steer(
        &mut self,
        turn: &str,
        message_id: &str,
        value: &RawValue,
        metadata: &RawValue,
    ) {
        if moved_after(metadata).is_none() {
            if pending_after(metadata).is_some() {
                return;
            }
            if let Some(steer) = self
                .steers
                .iter_mut()
                .find(|steer| steer.request_id == message_id && steer.into.as_deref() == Some(turn))
            {
                steer.bound = true;
            }
            return;
        }
        if self.turns.iter().any(|held| held.request_id == message_id)
            || self.steers.iter().any(|steer| steer.request_id == message_id)
        {
            return;
        }
        self.seq += 1;
        self.steers.push(IndexedSteer {
            request_id: message_id.to_owned(),
            prompt: value.to_owned(),
            first_seq: self.seq,
            into: Some(turn.to_owned()),
            bound: false,
        });
    }

    fn read(&mut self, window: Option<u64>) {
        while let Some(at) = self.steers.iter().position(|steer| steer.bound) {
            let steer = self.steers.remove(at);
            self.steered(steer, window);
        }
    }

    fn target_finished(&mut self, turn: &str, outcome: FactOutcome, window: Option<u64>) {
        let completed = matches!(outcome, FactOutcome::Completed);
        let mut at = 0;
        while at < self.steers.len() {
            let steer = &mut self.steers[at];
            if steer.into.as_deref() != Some(turn) {
                at += 1;
                continue;
            }
            if completed && steer.bound {
                let steer = self.steers.remove(at);
                self.steered(steer, window);
                continue;
            }
            steer.into = None;
            steer.bound = false;
            at += 1;
        }
    }

    fn steered(&mut self, steer: IndexedSteer, window: Option<u64>) {
        self.seq += 1;
        self.turns.push(IndexedTurn {
            request_id: steer.request_id,
            prompt: steer.prompt,
            metadata: RawValue::from_string("{}".to_owned()).expect("an empty object is JSON"),
            hand: None,
            first_seq: steer.first_seq,
            outcome: Some(FactOutcome::Cancelled),
            note: None,
            last_seq: Some(self.seq),
            error: None,
            steered: true,
        });
        self.retire(window);
    }

    fn retire(&mut self, window: Option<u64>) {
        let Some(window) = window else {
            return;
        };
        let closed = self
            .turns
            .iter()
            .filter(|turn| turn.outcome.is_some())
            .count() as u64;
        let mut retired = closed.saturating_sub(window);
        self.turns.retain(|turn| {
            let retire = retired > 0 && turn.outcome.is_some();
            retired -= u64::from(retire);
            !retire
        });
    }

    /// The index as JSON, so two indexes compare by what they hold.
    #[must_use]
    pub fn digest(&self) -> String {
        serde_json::to_string(self).expect("a turn index serializes")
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

/// Where a walk of the live gates' turn facts stands between two entries: the turn the last
/// input named, the prompt that opened it, and whether a summary skips the entries after it.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct TurnCursor {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) turn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) started: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) summarized: bool,
}

/// A turn index through the first entries of a live context, as a fold snapshot carries it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SnapshotTurns {
    /// The window the index retired closed turns by.
    pub(crate) window: Option<u64>,
    /// The sequence of the live context's first gate: a compaction starts a new one.
    pub(crate) first: u64,
    /// How many live entries the index covers.
    pub(crate) entries: u64,
    /// Where the last covered entry sits (gate sequence and entry index).
    pub(crate) last: Option<(u64, u64)>,
    pub(crate) cursor: TurnCursor,
    pub(crate) index: TurnIndex,
}
