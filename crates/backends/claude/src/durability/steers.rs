use std::{collections::BTreeSet, ops::RangeInclusive};

use nanocode_agent_core::{NanocodeError, Result as AgentResult, SteerReceiptStatus};
use nanocode_durability::{
    BeginStep, DurableOwner, EncodedPayload, Error, StepRecovery, agent_error,
    facts::{Fact, Input, InputKind},
};
use serde_json::{Value, value::RawValue};

use super::{ClaudeFacts, fold::SteerReceipt};

const MODEL_STEP: &str = "model";
const MODEL_CALL: &str = "model_call";

fn raw(json: &str) -> AgentResult<Box<RawValue>> {
    serde_json::from_str(json).map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

fn same(held: &str, input_json: &str) -> bool {
    held == input_json
        || serde_json::from_str::<Value>(held)
            .ok()
            .zip(serde_json::from_str::<Value>(input_json).ok())
            .is_some_and(|(held, input)| held == input)
}

enum Held {
    Placed(String),
    Unplaced(String),
    Seen,
}

async fn held(facts: &ClaudeFacts, message_id: &str) -> AgentResult<Option<Held>> {
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerFoldIgnored) {
        return Ok(None);
    }
    let message_id_owned = message_id.to_owned();
    let message_id = message_id.to_owned();
    let folded = facts
        .read(move |fold| {
            fold.steer(&message_id).map(|receipt| match receipt {
                SteerReceipt::Placed(input) => Held::Placed(input.to_owned()),
                SteerReceipt::Unplaced(input) => Held::Unplaced(input.to_owned()),
            })
        })
        .await?;
    if folded.is_some() {
        return Ok(folded);
    }
    let seen = facts
        .holds(InputKind::Steer {
            message_id: Some(message_id_owned),
        })
        .await?;
    Ok(seen.then_some(Held::Seen))
}

async fn read(facts: &ClaudeFacts, message_id: &str) -> AgentResult<bool> {
    if !facts.reconciles()
        || message_id.starts_with(nanocode_durability::facts::COMPLETION_REQUEST_PREFIX)
    {
        return Ok(held(facts, message_id).await?.is_some());
    }
    facts
        .holds(InputKind::Steer {
            message_id: Some(message_id.to_owned()),
        })
        .await
}

async fn journaled(
    owner: &DurableOwner,
    message_id: &str,
    input_json: &str,
) -> AgentResult<SteerReceiptStatus> {
    owner
        .steer_receipt(message_id.to_owned(), &raw(input_json)?)
        .await
        .map_err(agent_error)
}

const fn unheld(status: SteerReceiptStatus) -> bool {
    matches!(
        status,
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
    )
}

pub(super) async fn receipt(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    message_id: String,
    input_json: String,
) -> AgentResult<SteerReceiptStatus> {
    let journal = journaled(owner, &message_id, &input_json).await?;
    if !unheld(journal) {
        return Ok(journal);
    }
    Ok(match held(facts, &message_id).await? {
        Some(Held::Placed(held) | Held::Unplaced(held)) if same(&held, &input_json) => {
            SteerReceiptStatus::Accepted
        }
        Some(Held::Seen) => SteerReceiptStatus::Accepted,
        Some(_) => SteerReceiptStatus::Different,
        None => SteerReceiptStatus::Absent,
    })
}

pub(super) async fn carry(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    operation_id: String,
    steers: Vec<(String, String, String)>,
) -> AgentResult<Vec<Option<(u32, u32)>>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (message_id, identity_json, input_json) in steers {
        match held(facts, &message_id).await? {
            Some(Held::Placed(held) | Held::Unplaced(held)) if !same(&held, &input_json) => {
                return Err(agent_error(Error::SteerConflict { message_id }));
            }
            Some(Held::Placed(_) | Held::Seen)
                if !crate::sim::mutated(crate::sim::Mutation::FactsPlacedSteerCarried) =>
            {
                carried.push(None);
                continue;
            }
            Some(Held::Placed(_) | Held::Unplaced(_) | Held::Seen) | None => {}
        }
        let journal = journaled(owner, &message_id, &identity_json).await?;
        let identity = raw(&identity_json)?;
        let input = raw(&input_json)?;
        if !unheld(journal) {
            let mut known = owner
                .carry_steers(operation_id.clone(), &[(message_id, identity, input)])
                .await
                .map_err(agent_error)?;
            carried.push(known.pop().flatten());
            continue;
        }
        let accepted = owner
            .accept_identified_steer_at(operation_id.clone(), message_id, 0, &identity, &input)
            .await
            .map_err(agent_error)?;
        carried.push(accepted);
    }
    Ok(carried)
}

pub(super) async fn consume(owner: &DurableOwner, operation_id: &str) -> AgentResult<()> {
    if crate::sim::mutated(crate::sim::Mutation::FactsSteersUnconsumed) {
        return Ok(());
    }
    let calls: BTreeSet<u32> = owner
        .retained_steers(operation_id.to_owned())
        .await
        .map_err(agent_error)?
        .into_iter()
        .filter_map(|steer| steer.state.model_call_index)
        .collect();
    for call in calls {
        let step_id = format!("{MODEL_STEP}-{call}");
        let begun = owner
            .admit_step(
                operation_id.to_owned(),
                Vec::new(),
                step_id.clone(),
                MODEL_CALL.to_owned(),
                EncodedPayload::encode(&Value::Null).map_err(agent_error)?,
                StepRecovery::Rerun,
            )
            .await
            .map_err(agent_error)?;
        if !matches!(begun, BeginStep::Replay(_)) {
            owner
                .complete_step(operation_id.to_owned(), step_id, &Value::Null)
                .await
                .map_err(agent_error)?;
        }
    }
    Ok(())
}

pub(super) async fn write(
    facts: &ClaudeFacts,
    turn: String,
    message_id: String,
    value: Box<RawValue>,
    after: u32,
) -> AgentResult<()> {
    if message_id.starts_with(nanocode_durability::facts::COMPLETION_REQUEST_PREFIX)
        || held(facts, &message_id).await?.is_some()
    {
        return Ok(());
    }
    facts
        .commit(Fact::Input(Input {
            turn,
            kind: InputKind::Steer {
                message_id: Some(message_id),
            },
            value,
            metadata: raw(&serde_json::json!({ nanocode_durability::facts::PENDING_AFTER: after, nanocode_durability::facts::MOVED: true }).to_string())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }))
        .await?;
    Ok(())
}

pub(super) async fn bind(
    owner: &DurableOwner,
    facts: &ClaudeFacts,
    operation_id: String,
    steers: RangeInclusive<u32>,
    boundary: u32,
) -> AgentResult<()> {
    let bound: Vec<_> = owner
        .retained_steers(operation_id.clone())
        .await
        .map_err(agent_error)?
        .into_iter()
        .filter(|steer| steers.contains(&steer.index))
        .collect();
    owner
        .bind_steers(operation_id.clone(), steers, boundary)
        .await
        .map_err(agent_error)?;
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerUnwritten) {
        return Ok(());
    }
    for steer in bound {
        let Some(message_id) = steer.state.message_id else {
            continue;
        };
        if read(facts, &message_id).await? {
            continue;
        }
        let value = raw(steer.state.input.json().map_err(agent_error)?)?;
        facts
            .commit(Fact::Input(Input {
                turn: operation_id.clone(),
                kind: InputKind::Steer {
                    message_id: Some(message_id),
                },
                value,
                metadata: raw("null")?,
                hand: None,
                first: None,
                session_id: None,
                item_id: None,
            }))
            .await?;
    }
    Ok(())
}
