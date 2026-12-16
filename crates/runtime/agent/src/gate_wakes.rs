use crate::turn_log::TurnLog;
use std::collections::BTreeMap;
use std::sync::Arc;

use nanocode_gatelog::Session;
use nanocode_gates::{GateFactLog, GatesError, SharedGates};
use nanocode_sync::Atom;
use nanocode_tool_host::turn_types::{ArmedWake, Wake};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    durability::{StoreError, WakeRider, WakeSummary},
    log_common::{Fire, Heard, WakeError},
    session_log::Submission,
};

const WAKE_RECORD_PREFIX: &str = "nanocode-wakes:";

fn wake_session(session_id: &str) -> Session {
    Session::new(format!("{WAKE_RECORD_PREFIX}{session_id}"))
}

fn fenced(error: GatesError) -> WakeError {
    match error {
        GatesError::Store(error) => WakeError::Store(error),
        error => WakeError::Store(StoreError::NotCommitted(error.to_string())),
    }
}

fn stored(error: GatesError) -> StoreError {
    match error {
        GatesError::Store(error) => error,
        error => StoreError::NotCommitted(error.to_string()),
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredWake {
    generation: u64,
    wake: Wake,
    heard: Vec<Box<RawValue>>,
}

impl From<&ArmedWake> for StoredWake {
    fn from(armed: &ArmedWake) -> Self {
        Self {
            generation: armed.generation,
            wake: armed.wake.clone(),
            heard: armed.heard.clone(),
        }
    }
}

impl From<StoredWake> for ArmedWake {
    fn from(stored: StoredWake) -> Self {
        Self {
            generation: stored.generation,
            wake: stored.wake,
            heard: stored.heard,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct WakeState {
    wakes: BTreeMap<String, StoredWake>,
    next_generation: u64,
    /// Monotonic version incremented on every mutation; a stale read-modify-write
    /// from a concurrent session is rejected by the store's epoch fence.
    #[serde(default)]
    version: u64,
}

impl WakeState {
    fn armed(&self, key: &str) -> Option<ArmedWake> {
        self.wakes
            .get(key)
            .map(|stored| ArmedWake::from(stored.clone()))
    }

    fn all(&self) -> BTreeMap<String, ArmedWake> {
        self.wakes
            .iter()
            .map(|(key, stored)| (key.clone(), ArmedWake::from(stored.clone())))
            .collect()
    }

    fn summary(&self) -> WakeSummary {
        let mut topics: Vec<String> = self
            .wakes
            .values()
            .map(|s| ArmedWake::from(s.clone()))
            .filter(|armed| !armed.full())
            .filter_map(|armed| armed.wake.on.as_ref().map(|on| on.topic.clone()))
            .collect();
        topics.sort();
        topics.dedup();
        WakeSummary {
            next_due: self
                .wakes
                .values()
                .map(|s| ArmedWake::from(s.clone()))
                .filter_map(|armed| armed.due_at())
                .min(),
            topics,
        }
    }
}

/// GateWakes manages wake state persisted as a gate-store record,
/// fenced by the GateFactLog's owner claim.
pub struct GateWakes {
    facts: Arc<GateFactLog>,
    store: SharedGates,
    wake_session: Session,
    state: Atom<WakeState>,
    index: Atom<Option<Arc<dyn WakeRider>>>,
    wakes_max: Option<usize>,
}

impl GateWakes {
    /// Open or create wake state for a session.
    pub async fn open(
        facts: Arc<GateFactLog>,
        store: SharedGates,
        session_id: &str,
        wakes_max: Option<usize>,
    ) -> Result<Self, StoreError> {
        let wake_session = wake_session(session_id);
        let state = if store.keeps_records() {
            let records = store.records().await?;
            match records.into_iter().find(|(id, _)| id == wake_session.id()) {
                Some((_, body)) => serde_json::from_slice::<WakeState>(&body).map_err(|error| {
                    StoreError::Backend(format!(
                        "corrupt gate wake record for {}: {error}",
                        wake_session.id()
                    ))
                })?,
                None => WakeState::default(),
            }
        } else {
            WakeState::default()
        };
        Ok(Self {
            facts,
            store,
            wake_session,
            state: Atom::new(state),
            index: Atom::new(None),
            wakes_max,
        })
    }

    async fn persist(&self, state: &WakeState) -> Result<(), StoreError> {
        if !self.store.keeps_records() {
            return Ok(());
        }
        let epoch = self.facts.head_epoch().await.map_err(stored)?;
        let body =
            serde_json::to_vec(state).map_err(|e| StoreError::NotCommitted(e.to_string()))?;
        self.store
            .put_record_fenced(&self.wake_session, epoch, &body)
            .await
    }

    /// Bytes written by the last persist; useful for measuring cost.
    pub fn last_persist_bytes(&self) -> usize {
        self.state
            .read(|s| serde_json::to_vec(s).map(|b| b.len()).unwrap_or(0))
    }

    async fn sync_index(&self, state: &WakeState) {
        if let Some(index) = self.index.read(Clone::clone) {
            let summary = state.summary();
            if let Err(error) = index.write(self.wake_session.id(), &summary).await {
                nanocode_trace::warn!(
                    %error,
                    "a gate wake index write failed; it stays stale until index_wakes"
                );
            }
        }
    }

    pub async fn index_wakes(&self, index: Arc<dyn WakeRider>) -> Result<(), StoreError> {
        index.prepare().await?;
        let summary = self.state.read(|s| s.summary());
        index.write(self.wake_session.id(), &summary).await?;
        self.index.set(Some(index));
        Ok(())
    }

    pub async fn arm(&self, key: &str, wake: Wake) -> Result<u64, WakeError> {
        wake.fit().map_err(WakeError::Unfit)?;
        self.facts.verify_fence().await.map_err(fenced)?;

        let (generation, new_state) = self.state.update(|state| {
            let held = state.wakes.len();
            let prior = state.wakes.contains_key(key);
            if let Some(max) = self.wakes_max
                && !prior
                && held >= max
            {
                return Err(WakeError::Full { max });
            }
            state.next_generation += 1;
            state.version += 1;
            let generation = state.next_generation;
            state.wakes.insert(
                key.to_owned(),
                StoredWake {
                    generation,
                    wake: wake.clone(),
                    heard: Vec::new(),
                },
            );
            Ok((generation, state.clone()))
        })?;

        self.persist(&new_state).await?;
        self.sync_index(&new_state).await;
        Ok(generation)
    }

    pub async fn disarm(&self, key: &str) -> Result<Option<u64>, StoreError> {
        self.facts.verify_fence().await.map_err(stored)?;

        let (generation, changed, new_state) = self.state.update(|state| {
            let generation = state.wakes.remove(key).map(|w| w.generation);
            if generation.is_some() {
                state.version += 1;
            }
            (generation, generation.is_some(), state.clone())
        });

        if changed {
            self.persist(&new_state).await?;
            self.sync_index(&new_state).await;
        }
        Ok(generation)
    }

    pub async fn hear(
        &self,
        topic: &str,
        fields: &Map<String, Value>,
        event: Box<RawValue>,
    ) -> Result<Heard, StoreError> {
        self.facts.verify_fence().await.map_err(stored)?;

        let (heard, new_state) = self.state.update(|state| {
            let mut heard = Heard::default();
            for (key, stored) in state.wakes.iter_mut() {
                let armed = ArmedWake::from(stored.clone());
                if !armed.hears(topic, fields) {
                    continue;
                }
                assert!(armed.wake.on.is_some(), "a wake that hears has a trigger");
                let found = (key.clone(), stored.generation);
                if armed.full() {
                    heard.full.push(found);
                } else {
                    stored.heard.push(event.clone());
                    heard.heard.push(found);
                }
            }
            if !heard.heard.is_empty() {
                state.version += 1;
            }
            (heard, state.clone())
        });

        if !heard.heard.is_empty() {
            self.persist(&new_state).await?;
            self.sync_index(&new_state).await;
        }
        Ok(heard)
    }

    pub fn wake(&self, key: &str) -> Option<ArmedWake> {
        self.state.read(|s| s.armed(key))
    }

    pub fn due_wakes(&self, now_ms: u64) -> Vec<(String, ArmedWake)> {
        self.state.read(|s| {
            s.all()
                .into_iter()
                .filter(|(_, armed)| armed.due(now_ms))
                .collect()
        })
    }

    pub fn next_due(&self) -> Option<u64> {
        self.state.read(|s| s.summary().next_due)
    }

    /// Fire a wake: disarm it, optionally rearm with 'next', and submit a turn.
    pub async fn fire(
        &self,
        key: &str,
        generation: u64,
        now_ms: u64,
        gate_log: &crate::gate_log::GateLog,
        submission: &Submission,
        next: Option<Wake>,
    ) -> Result<Fire, WakeError> {
        if let Some(next) = &next {
            next.fit().map_err(WakeError::Unfit)?;
        }

        // Check if the wake is current and due
        let armed = match self.wake(key) {
            Some(armed) if armed.generation == generation => armed,
            Some(_) | None => return Ok(Fire::Stale),
        };
        if !armed.due(now_ms) {
            return Ok(Fire::NotDue);
        }

        // Try to submit the turn
        let submitted = gate_log.submit(submission).await?;
        match submitted {
            crate::session_log::Submitted::TooLarge { .. } => {
                return Err(WakeError::Store(StoreError::NotCommitted(
                    "the fired wake's submission is too large".to_owned(),
                )));
            }
            crate::session_log::Submitted::Existing(record)
            | crate::session_log::Submitted::Conflict(record) => {
                // Turn already exists; complete the fire anyway
                self.complete_fire(key, next).await?;
                Ok(Fire::Taken(record))
            }
            crate::session_log::Submitted::Accepted {
                record: _,
                event: _,
            } => {
                let had_next = next.is_some();
                self.complete_fire(key, next).await?;
                // Start the turn
                let started = gate_log.start(&submission.request_id).await?;
                match started {
                    Some(started) => {
                        let next_gen = if had_next {
                            self.state.read(|s| s.wakes.get(key).map(|w| w.generation))
                        } else {
                            None
                        };
                        Ok(Fire::Fired {
                            event: started.event,
                            next: next_gen,
                            record: started.record,
                        })
                    }
                    None => Ok(Fire::Stale),
                }
            }
        }
    }

    async fn complete_fire(&self, key: &str, next: Option<Wake>) -> Result<(), WakeError> {
        let new_state = self.state.update(|state| {
            state.wakes.remove(key);
            state.version += 1;
            if let Some(next_wake) = &next {
                state.next_generation += 1;
                let generation = state.next_generation;
                state.wakes.insert(
                    key.to_owned(),
                    StoredWake {
                        generation,
                        wake: next_wake.clone(),
                        heard: Vec::new(),
                    },
                );
            }
            state.clone()
        });
        self.persist(&new_state).await?;
        self.sync_index(&new_state).await;
        Ok(())
    }
}
