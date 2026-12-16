use std::fmt;

use super::{AgentRuntime, catalog_error};
use crate::{
    Agent, ExecutionPolicyDisposition, HarnessFamily, NanocodeError, PromptRequest,
    durability::{StoreError, TurnStatus},
    input::Prompt,
    session_log::{TurnRecord, TurnState},
    turn_log::TurnLog,
};
use crate::durability::facts::COMPLETION_REQUEST_PREFIX;

fn gate_error(error: StoreError) -> NanocodeError {
    NanocodeError::Backend {
        backend: "gate log",
        source: std::sync::Arc::new(error),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DurableOutcome {
    Completed(String),
    Failed(String),
    Cancelled,
    Waiting,
    Interrupted,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PromptRejection {
    ReservedRequestId(String),
    HarnessChanged {
        recorded: HarnessFamily,
        requested: HarnessFamily,
    },
}

impl fmt::Display for PromptRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedRequestId(request_id) => write!(
                formatter,
                "request ID `{request_id}` uses the prefix `{COMPLETION_REQUEST_PREFIX}` reserved for subagent completion turns"
            ),
            Self::HarnessChanged {
                recorded,
                requested,
            } => write!(
                formatter,
                "the session runs on the {recorded} harness and cannot continue on {requested}; start a new session"
            ),
        }
    }
}

impl std::error::Error for PromptRejection {}

pub fn admit_prompt(
    recorded: Option<&HarnessFamily>,
    requested: &HarnessFamily,
    request_id: &str,
) -> Result<(), PromptRejection> {
    if request_id.starts_with(COMPLETION_REQUEST_PREFIX) {
        return Err(PromptRejection::ReservedRequestId(request_id.into()));
    }
    match recorded {
        Some(recorded) if recorded != requested => Err(PromptRejection::HarnessChanged {
            recorded: recorded.clone(),
            requested: requested.clone(),
        }),
        _ => Ok(()),
    }
}

impl AgentRuntime {
    fn durable_store(&self) -> Result<&crate::durability::SessionStore, NanocodeError> {
        self.inner.durability.as_ref().ok_or_else(|| {
            NanocodeError::InvalidRequest("runtime durability is not configured".into())
        })
    }

    pub async fn durable_outcome(
        &self,
        session_id: &str,
        request_id: &str,
        result: Result<String, NanocodeError>,
    ) -> DurableOutcome {
        let error = match result {
            Ok(message) => return DurableOutcome::Completed(message),
            Err(error) => error,
        };
        let blocked =
            error.execution_policy_disposition() == Some(ExecutionPolicyDisposition::Retry);
        let Some(store) = self.inner.durability.as_ref() else {
            return if blocked {
                DurableOutcome::Waiting
            } else {
                DurableOutcome::Failed(error.to_string())
            };
        };
        match store
            .turn(session_id, request_id)
            .await
            .map(|turn| turn.map(|turn| turn.status))
        {
            Ok(Some(TurnStatus::Completed)) => self
                .recorded(session_id, request_id)
                .await
                .map_or(DurableOutcome::Interrupted, DurableOutcome::Completed),
            Ok(Some(TurnStatus::Failed)) => DurableOutcome::Failed(error.to_string()),
            Ok(Some(TurnStatus::Cancelled)) => DurableOutcome::Cancelled,
            Ok(Some(TurnStatus::Pending) | None) if blocked => DurableOutcome::Waiting,
            Ok(Some(TurnStatus::Pending) | None)
                if error.rejected()
                    && !crate::turn_inbox::sim::mutated(
                        crate::turn_inbox::sim::Mutation::RejectedTurnRetries,
                    ) =>
            {
                DurableOutcome::Failed(error.to_string())
            }
            Ok(None) if matches!(error, NanocodeError::InvalidRequest(_)) => {
                DurableOutcome::Failed(error.to_string())
            }
            _ => DurableOutcome::Interrupted,
        }
    }

    async fn recorded(&self, session_id: &str, request_id: &str) -> Result<String, NanocodeError> {
        let (agent, _events) = self.open_session(session_id).await?;
        let prompt = self
            .durable_prompt(&agent, request_id)
            .await?
            .ok_or(NanocodeError::ReplayedCheckpointUnavailable)?;
        let turn = agent
            .prompt(PromptRequest::new(prompt).request_id(request_id))
            .await?;
        Ok(turn.result().await?.final_message().to_owned())
    }

    pub(crate) async fn request_pending(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool, NanocodeError> {
        if let Some(turns) = self.gate_turns(session_id).await?
            && let Some(record) = TurnLog::turn(turns.log(), request_id)
                .await
                .map_err(gate_error)?
        {
            if record.state == TurnState::Running {
                return Ok(true);
            }
            if record.state.is_terminal() {
                return Ok(false);
            }
        }
        let Some(store) = self.inner.durability.as_ref() else {
            return Ok(false);
        };
        Ok(store
            .pending_turns(session_id)
            .await
            .map_err(catalog_error)?
            .iter()
            .any(|turn| turn.id == request_id))
    }

    pub async fn pending_turns(&self, session_id: &str) -> Result<Vec<String>, NanocodeError> {
        let mut pending: Vec<String> = self
            .durable_store()?
            .pending_turns(session_id)
            .await
            .map_err(catalog_error)?
            .into_iter()
            .map(|turn| turn.id)
            .collect();
        for record in self.gate_pending(session_id).await? {
            if !pending.contains(&record.request_id) {
                pending.push(record.request_id);
            }
        }
        Ok(pending)
    }

    async fn gate_turns(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::GateTurns>, NanocodeError> {
        let Some(gated) = &self.inner.gated else {
            return Ok(None);
        };
        if crate::gate_log::sim::mutated(crate::gate_log::sim::Mutation::TurnsUnread) {
            return Ok(None);
        }
        gated.turns(session_id).await.map(Some)
    }

    async fn gate_pending(&self, session_id: &str) -> Result<Vec<TurnRecord>, NanocodeError> {
        let Some(turns) = self.gate_turns(session_id).await? else {
            return Ok(Vec::new());
        };
        let pending = TurnLog::pending(turns.log()).await.map_err(gate_error)?;
        Ok(pending
            .into_iter()
            .filter(|record| record.state == TurnState::Running)
            .collect())
    }

    pub(crate) fn durable_turns(&self) -> bool {
        self.inner
            .durability
            .as_ref()
            .is_some_and(|store| !store.facts_only())
    }

    pub async fn durable_prompt(
        &self,
        agent: &Agent,
        request_id: &str,
    ) -> Result<Option<Prompt>, NanocodeError> {
        let store = self.durable_store()?;
        let stored = match store.facts_only() {
            true => None,
            false => store
                .turn(agent.session_id(), request_id)
                .await
                .map_err(catalog_error)?,
        };
        match stored {
            Some(turn) => agent.decode_durable_prompt(turn.input).map(Some),
            None => {
                let Some(turns) = self.gate_turns(agent.session_id()).await? else {
                    return Ok(None);
                };
                Ok(TurnLog::turn(turns.log(), request_id)
                    .await
                    .map_err(gate_error)?
                    .and_then(|record| record.prompt))
            }
        }
    }

    #[cfg(feature = "full")]
    pub(crate) async fn completed_after(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Vec<String>, NanocodeError> {
        self.durable_store()?
            .completed_after(session_id, request_id)
            .await
            .map_err(catalog_error)
    }

    #[cfg(feature = "full")]
    pub(crate) async fn answers_after(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<Option<Vec<(String, String)>>, NanocodeError> {
        self.durable_store()?
            .answers_after(session_id, request_id)
            .await
            .map_err(catalog_error)
    }

    pub(crate) async fn steer_read(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<bool>, NanocodeError> {
        self.durable_store()?
            .steer_read(session_id, message_id)
            .await
            .map_err(catalog_error)
    }

    pub(crate) async fn steers_read(
        &self,
        session_id: &str,
        message_ids: &[String],
    ) -> Result<Vec<String>, NanocodeError> {
        let Some(store) = self.inner.durability.as_ref() else {
            return Ok(Vec::new());
        };
        let mut read = Vec::with_capacity(message_ids.len());
        for message_id in message_ids {
            let answer = store
                .steer_read(session_id, message_id)
                .await
                .map_err(catalog_error)?;
            if answer == Some(true) {
                read.push(message_id.clone());
            }
        }
        assert!(read.len() <= message_ids.len());
        Ok(read)
    }

    pub async fn settle(&self, session_id: &str) -> Result<bool, NanocodeError> {
        #[cfg(feature = "full")]
        {
            let Some(control) = self.delegates() else {
                return Ok(self.pending_turns(session_id).await?.is_empty());
            };
            let before = control.activity(session_id).await;
            if !before.is_quiescent() || !self.pending_turns(session_id).await?.is_empty() {
                return Ok(false);
            }
            control
                .persist(session_id)
                .await
                .map_err(|error| NanocodeError::Backend {
                    backend: "subagents",
                    source: std::sync::Arc::new(error),
                })?;
            let after = control.activity(session_id).await;
            Ok(after.revision == before.revision
                && after.is_quiescent()
                && self.pending_turns(session_id).await?.is_empty())
        }
        #[cfg(not(feature = "full"))]
        {
            Ok(self.pending_turns(session_id).await?.is_empty())
        }
    }
}
