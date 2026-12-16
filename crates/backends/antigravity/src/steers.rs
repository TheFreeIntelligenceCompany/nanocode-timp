use crate::facts::AntigravityFacts;
use crate::fold::SteerReceipt;
use nanocode_agent_core::{Result, SteerReceiptStatus, input::Prompt};
use nanocode_durability::{DurableOwner, Error, agent_error, facts::InputKind};
use serde_json::Value;

pub(crate) enum Held {
    Placed(String),
    Unplaced(String),
    Seen,
}

fn same(held: &str, prompt: &Prompt) -> bool {
    let held = serde_json::from_str::<Value>(held).ok();
    let input = serde_json::to_value(prompt).ok();
    held.is_some() && held == input
}

pub(crate) async fn held(facts: &AntigravityFacts, message_id: &str) -> Result<Option<Held>> {
    if crate::sim::mutated(crate::sim::Mutation::FactsSteerFoldIgnored) {
        return Ok(None);
    }
    let id = message_id.to_owned();
    let folded = facts
        .read(move |fold| {
            fold.steer(&id).map(|receipt| match receipt {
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
            message_id: Some(message_id.to_owned()),
        })
        .await?;
    Ok(seen.then_some(Held::Seen))
}

const fn unheld(status: SteerReceiptStatus) -> bool {
    matches!(
        status,
        SteerReceiptStatus::Absent | SteerReceiptStatus::Unknown
    )
}

pub(crate) async fn receipt(
    owner: &DurableOwner,
    facts: &AntigravityFacts,
    message_id: String,
    prompt: &Prompt,
) -> Result<SteerReceiptStatus> {
    let journal = owner
        .steer_receipt(message_id.clone(), prompt)
        .await
        .map_err(agent_error)?;
    if !unheld(journal) {
        return Ok(journal);
    }
    Ok(match held(facts, &message_id).await? {
        Some(Held::Placed(held) | Held::Unplaced(held)) if same(&held, prompt) => {
            SteerReceiptStatus::Accepted
        }
        Some(Held::Seen) => SteerReceiptStatus::Accepted,
        Some(_) => SteerReceiptStatus::Different,
        None => SteerReceiptStatus::Absent,
    })
}

pub(crate) async fn carried(
    facts: &AntigravityFacts,
    steers: &[(String, Prompt)],
) -> Result<Vec<(String, Prompt)>> {
    let mut carried = Vec::with_capacity(steers.len());
    for (message_id, prompt) in steers {
        match held(facts, message_id).await? {
            Some(Held::Placed(held) | Held::Unplaced(held)) if !same(&held, prompt) => {
                return Err(agent_error(Error::SteerConflict {
                    message_id: message_id.clone(),
                }));
            }
            Some(Held::Placed(_) | Held::Seen) => {}
            Some(Held::Unplaced(_)) | None => carried.push((message_id.clone(), prompt.clone())),
        }
    }
    Ok(carried)
}

pub(crate) async fn accept(
    owner: &DurableOwner,
    operation_id: &str,
    steers: &[(String, Prompt)],
) -> Result<()> {
    for (message_id, prompt) in steers {
        let journal = owner
            .steer_receipt(message_id.clone(), prompt)
            .await
            .map_err(agent_error)?;
        if !unheld(journal) {
            owner
                .carry_steers(
                    operation_id.to_owned(),
                    &[(message_id.clone(), prompt.clone(), prompt.clone())],
                )
                .await
                .map_err(agent_error)?;
            continue;
        }
        owner
            .accept_steer_at(operation_id.to_owned(), 0, prompt, Some(message_id.clone()))
            .await
            .map_err(agent_error)?;
    }
    Ok(())
}
