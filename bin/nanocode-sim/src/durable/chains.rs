use std::{cell::RefCell, rc::Rc, sync::Arc};

use nanocode::durability::{EncodedPayload, Error as DurabilityError, MemoryStore, PayloadPart};
use nanocode_agent_types::{
    NanocodeError,
    sim::{self as types_sim, Mutation as TypesRule},
};
use nanocode_durability_core::sim::{self as durability_sim, Mutation as DurabilityRule};

use super::DurableMutation;
use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
};

const KEY_WORDS: usize = 4;

fn reaches<T: std::error::Error + 'static>(
    error: &(dyn std::error::Error + 'static),
    wanted: impl Fn(&T) -> bool,
) -> bool {
    std::iter::successors(Some(error), |cause| cause.source())
        .any(|cause| cause.downcast_ref::<T>().is_some_and(&wanted))
}

fn key(rng: &mut Rng) -> String {
    let words: String = (0..KEY_WORDS)
        .map(|_| format!("{:016x}", rng.below(u64::MAX)))
        .collect();
    format!("b3:{words}")
}

fn missing(seed: u64, rng: &mut Rng, clock: &Arc<Clock>) -> Result<(), String> {
    let key = key(rng);
    let mut store = MemoryStore::new().map_err(|error| format!("a memory store opens: {error}"))?;
    let slot = Rc::new(RefCell::new(None));
    let task: Task<'_> = {
        let (slot, key) = (Rc::clone(&slot), key.clone());
        Box::pin(async move {
            let read = EncodedPayload::from_key(&key)
                .read(&mut store, "missing")
                .await;
            *slot.borrow_mut() = Some(read);
        })
    };
    let run = Executor::new(Arc::clone(clock), Rng::derive(seed, "durable chains read"))
        .run(vec![task], None);
    if run != Ended::Finished {
        return Err(format!(
            "a payload read from a memory store did not finish: {run:?}"
        ));
    }
    let read = slot
        .borrow_mut()
        .take()
        .ok_or("a payload read from a memory store never answered")?;
    match read {
        Err(DurabilityError::MissingPayload {
            part: PayloadPart::Record,
            key: named,
            of: None,
        }) if named == key => Ok(()),
        other => Err(format!(
            "a payload whose record {key} is not stored read as {other:?}, not MissingPayload"
        )),
    }
}

fn wrapped() -> Result<(), String> {
    let checkpoint = NanocodeError::execution_policy(
        "recovery",
        NanocodeError::InvalidCheckpoint("undecodable".to_owned()),
    );
    if !reaches::<NanocodeError>(&checkpoint, |inner| {
        matches!(inner, NanocodeError::InvalidCheckpoint(_))
    }) {
        return Err(format!(
            "the source chain of {checkpoint} skips the error its execution policy wraps"
        ));
    }
    let fenced = NanocodeError::execution_policy("durability", DurabilityError::ModelOwnerFenced);
    if !reaches::<DurabilityError>(&fenced, |inner| {
        matches!(inner, DurabilityError::ModelOwnerFenced)
    }) {
        return Err(format!(
            "the source chain of {fenced} does not reach the durability error it wraps"
        ));
    }
    Ok(())
}

pub fn run(seed: u64, mutation: DurableMutation) -> Result<(), String> {
    let mut rng = Rng::derive(seed, "durable chains");
    durability_sim::mutate(match mutation {
        DurableMutation::PayloadMissingUntyped => DurabilityRule::PayloadMissingUntyped,
        _ => DurabilityRule::None,
    });
    types_sim::mutate(match mutation {
        DurableMutation::WrappedSourceSkipped => TypesRule::WrappedSourceSkipped,
        _ => TypesRule::None,
    });
    let checked = {
        let clock = Clock::new();
        crate::host::entered(seed, &clock, || missing(seed, &mut rng, &clock))
    }
    .and_then(|()| wrapped());
    durability_sim::mutate(DurabilityRule::None);
    types_sim::mutate(TypesRule::None);
    checked
}
