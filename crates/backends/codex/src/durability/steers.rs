use nanocode_agent_core::{Result as AgentResult, SteerReceiptStatus};
use nanocode_durability::{
    DurableOwner, Error, agent_error,
    facts::{Fact, Input, InputKind},
};
use serde_json::Value;

use super::{CodexFacts, fold::SteerReceipt, raw};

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

async fn held(facts: &CodexFacts, message_id: &str) -> AgentResult<Option<Held>> {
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

async fn bound(facts: &CodexFacts, message_id: &str) -> AgentResult<bool> {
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
        .steer_receipt(message_id.to_owned(), &raw(input_json.to_owned())?)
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
    facts: &CodexFacts,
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
    facts: &CodexFacts,
    operation_id: String,
    steers: Vec<(String, String)>,
) -> AgentResult<Vec<Option<(u32, u32)>>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (message_id, input_json) in steers {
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
        let journal = journaled(owner, &message_id, &input_json).await?;
        let input = raw(input_json)?;
        if !unheld(journal) {
            let mut known = owner
                .carry_steers(operation_id.clone(), &[(message_id, input.clone(), input)])
                .await
                .map_err(agent_error)?;
            carried.push(known.pop().flatten());
            continue;
        }
        let accepted = owner
            .accept_steer_at(operation_id.clone(), 0, &input, Some(message_id))
            .await
            .map_err(agent_error)?;
        carried.push(accepted);
    }
    Ok(carried)
}

pub(super) async fn bind(
    owner: &DurableOwner,
    facts: &CodexFacts,
    operation_id: String,
    steer_index: u32,
    model_call_index: u32,
) -> AgentResult<()> {
    let steer = owner
        .retained_steers(operation_id.clone())
        .await
        .map_err(agent_error)?
        .into_iter()
        .find(|steer| steer.index == steer_index);
    owner
        .bind_steer(operation_id.clone(), steer_index, model_call_index)
        .await
        .map_err(agent_error)?;
    let Some((message_id, input)) = steer.and_then(|steer| {
        steer
            .state
            .message_id
            .map(|message_id| (message_id, steer.state.input))
    }) else {
        return Ok(());
    };
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerUnwritten)
        || bound(facts, &message_id).await?
    {
        return Ok(());
    }
    let value = raw(input.json().map_err(agent_error)?.to_owned())?;
    facts
        .commit(Fact::Input(Input {
            turn: operation_id,
            kind: InputKind::Steer {
                message_id: Some(message_id),
            },
            value,
            metadata: raw(Value::Null.to_string())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }))
        .await
        .map(drop)
}

pub(super) async fn write(
    facts: &CodexFacts,
    turn: String,
    message_id: String,
    input_json: String,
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
            value: raw(input_json)?,
            metadata: raw(
                serde_json::json!({ nanocode_durability::facts::PENDING_AFTER: after, nanocode_durability::facts::MOVED: true }).to_string(),
            )?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }))
        .await
        .map(drop)
}
