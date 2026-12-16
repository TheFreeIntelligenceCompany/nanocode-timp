use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nanocode_gatelog::Session;
use nanocode_gates::{GateFactLog, GatesError, SharedGates};
use nanocode_sync::Atom;
use nanocode_tool_host::{
    effects::{Carried, EffectClass, Effects, RemoteBarrier},
    embedded::HostFuture,
    hold::{Answer, Answered, HoldCall, HoldError, HoldLedger, LedgerError, Resumption, Running},
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::durability::StoreError;

const HOLD_RECORD_PREFIX: &str = "nanocode-holds:";

fn hold_session(session_id: &str) -> Session {
    Session::new(format!("{HOLD_RECORD_PREFIX}{session_id}"))
}

fn stored(error: GatesError) -> StoreError {
    match error {
        GatesError::Store(error) => error,
        error => StoreError::NotCommitted(error.to_string()),
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct HeldEntry {
    call_id: String,
    tool: String,
    input: Box<RawValue>,
    card: Box<RawValue>,
    turn: Option<String>,
    resolved: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct HoldState {
    holds: BTreeMap<String, HeldEntry>,
    /// Monotonic version for concurrent-mutation detection.
    #[serde(default)]
    version: u64,
}

/// GateHolds manages hold state persisted as a gate-store record,
/// fenced by the GateFactLog's owner claim.
/// Implements HoldLedger and RemoteBarrier.
///
/// # EffectGate
///
/// GateHolds does NOT implement EffectGate. Product paths use GateEffects
/// (backed by GateFactLog) for tool-call effect gating (before/after/abandon).
/// GateHolds is responsible only for the hold/resolve/release lifecycle of
/// approval cards. This separation is intentional: EffectGate gates tool
/// executions via the fact log's intent tracking, while HoldLedger manages
/// the held-call lifecycle independently.
pub struct GateHolds {
    facts: Arc<GateFactLog>,
    store: SharedGates,
    hold_session: Session,
    state: Atom<HoldState>,
    resolved: Atom<BTreeSet<String>>,
    effects: Arc<Atom<Effects>>,
}

impl GateHolds {
    /// Open or create hold state for a session.
    pub async fn open(
        facts: Arc<GateFactLog>,
        store: SharedGates,
        session_id: &str,
    ) -> Result<Self, StoreError> {
        let hold_session = hold_session(session_id);
        let state = if store.keeps_records() {
            let records = store.records().await?;
            match records.into_iter().find(|(id, _)| id == hold_session.id()) {
                Some((_, body)) => serde_json::from_slice::<HoldState>(&body).map_err(|error| {
                    StoreError::Backend(format!(
                        "corrupt gate hold record for {}: {error}",
                        hold_session.id()
                    ))
                })?,
                None => HoldState::default(),
            }
        } else {
            HoldState::default()
        };
        Ok(Self {
            facts,
            store,
            hold_session,
            state: Atom::new(state),
            resolved: Atom::default(),
            effects: Arc::new(Atom::new(Effects::default())),
        })
    }

    pub fn with_effects(mut self, effects: Effects) -> Self {
        self.effects = Arc::new(Atom::new(effects));
        self
    }

    async fn persist(&self, state: &HoldState) -> Result<(), StoreError> {
        if !self.store.keeps_records() {
            return Ok(());
        }
        let epoch = self.facts.head_epoch().await.map_err(stored)?;
        let body =
            serde_json::to_vec(state).map_err(|e| StoreError::NotCommitted(e.to_string()))?;
        self.store
            .put_record_fenced(&self.hold_session, epoch, &body)
            .await
    }

    /// Bytes written by the last persist.
    pub fn last_persist_bytes(&self) -> usize {
        self.state
            .read(|s| serde_json::to_vec(s).map(|b| b.len()).unwrap_or(0))
    }

    pub fn declare(&self, tool: impl Into<String>, class: EffectClass) {
        let tool = tool.into();
        self.effects
            .update(|effects| effects.insert(tool.clone(), class));
    }

    pub fn effect_of(&self, tool: &str) -> EffectClass {
        self.effects.read(|effects| effects.of(tool))
    }

    pub fn uncertain_holds(&self) -> Vec<String> {
        let resolved = self.resolved.get();
        self.state.read(|state| {
            state
                .holds
                .iter()
                .filter(|(_, entry)| !entry.resolved && !resolved.contains(entry.call_id.as_str()))
                .map(|(key, _)| key.clone())
                .collect()
        })
    }
}

impl HoldLedger for GateHolds {
    fn hold<'a>(
        &'a self,
        key: &'a str,
        call: HoldCall<'a>,
        card: &'a RawValue,
    ) -> HostFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            self.facts
                .verify_fence()
                .await
                .map_err(|e| LedgerError::Journal(stored(e).to_string()))?;

            let existing = self.state.read(|s| s.holds.contains_key(key));
            if existing {
                return Err(LedgerError::Hold(HoldError::Answered {
                    key: key.to_owned(),
                    answered: Answered::Approved,
                }));
            }

            let entry = HeldEntry {
                call_id: call.call_id.to_owned(),
                tool: call.tool.to_owned(),
                input: RawValue::from_string(call.input.get().to_owned())
                    .map_err(|e| LedgerError::Journal(e.to_string()))?,
                card: card.to_owned(),
                turn: call.turn_id.map(str::to_owned),
                resolved: false,
            };

            let new_state = self.state.update(|state| {
                state.version += 1;
                state.holds.insert(key.to_owned(), entry.clone());
                state.clone()
            });

            self.persist(&new_state)
                .await
                .map_err(|e| LedgerError::Journal(e.to_string()))?;
            Ok(())
        })
    }

    fn resolve<'a>(
        &'a self,
        key: &'a str,
        answer: Answer,
    ) -> HostFuture<'a, Result<Resumption, LedgerError>> {
        Box::pin(async move {
            self.facts
                .verify_fence()
                .await
                .map_err(|e| LedgerError::Journal(stored(e).to_string()))?;

            let entry = self.state.read(|s| s.holds.get(key).cloned());
            let Some(entry) = entry else {
                return Err(LedgerError::Hold(HoldError::Unknown {
                    key: key.to_owned(),
                }));
            };

            if entry.resolved {
                return Ok(Resumption::Answered {
                    answer,
                    call_id: entry.call_id,
                    tool: entry.tool,
                });
            }

            let input = match &answer {
                Answer::Edited { input } => input.clone(),
                _ => entry.input.clone(),
            };

            let new_state = self.state.update(|state| {
                state.version += 1;
                if let Some(held) = state.holds.get_mut(key) {
                    held.resolved = true;
                }
                state.clone()
            });

            self.persist(&new_state)
                .await
                .map_err(|e| LedgerError::Journal(e.to_string()))?;

            self.resolved.update(|resolved| {
                resolved.insert(key.to_owned());
            });

            Ok(Resumption::Run {
                call_id: entry.call_id,
                input,
                tool: entry.tool,
            })
        })
    }

    fn running<'a>(&'a self, call_id: &'a str) -> HostFuture<'a, Option<Running>> {
        let resolved = self.resolved.get();
        Box::pin(async move {
            self.state.read(|state| {
                state
                    .holds
                    .iter()
                    .find(|(_, entry)| entry.call_id == call_id && !entry.resolved)
                    .and_then(|(key, entry)| {
                        resolved.contains(key).then(|| Running {
                            input: entry.input.clone(),
                            key: key.clone(),
                        })
                    })
            })
        })
    }

    fn claim<'a>(&'a self, key: &'a str) -> HostFuture<'a, bool> {
        Box::pin(async move { self.resolved.update(|resolved| resolved.remove(key)) })
    }

    fn release<'a>(&'a self, key: &'a str) -> HostFuture<'a, Result<(), LedgerError>> {
        Box::pin(async move {
            self.facts
                .verify_fence()
                .await
                .map_err(|e| LedgerError::Journal(stored(e).to_string()))?;

            let changed = self
                .state
                .read(|s| s.holds.get(key).is_some_and(|e| !e.resolved));

            if changed {
                let new_state = self.state.update(|state| {
                    state.version += 1;
                    if let Some(held) = state.holds.get_mut(key) {
                        held.resolved = true;
                    }
                    state.clone()
                });
                self.persist(&new_state)
                    .await
                    .map_err(|e| LedgerError::Journal(e.to_string()))?;
            }
            Ok(())
        })
    }
}

impl RemoteBarrier for GateHolds {
    fn settle(&self) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.facts
                .verify_fence()
                .await
                .map_err(|e| stored(e).to_string())?;
            Ok(())
        })
    }

    fn carry(&self, _carried: Carried) -> HostFuture<'_, Result<bool, String>> {
        // The gate-store persists on every mutation, so there's nothing
        // extra to carry. Return false (not carried, but not needed).
        Box::pin(async move { Ok(false) })
    }
}
