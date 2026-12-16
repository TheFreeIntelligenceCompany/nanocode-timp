use crate::sim::{Mutation, mutated};
use crate::{FNV_OFFSET, Refused, Row, finish, fnv};

const SLOT_BITS: u32 = i32::BITS - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Slot(pub u32);

#[must_use]
pub fn slot_of(key: &[u8]) -> Slot {
    let hash = finish(fnv(FNV_OFFSET, key)) >> (u64::BITS - SLOT_BITS);
    Slot(u32::try_from(hash).expect("a hash shifted down to SLOT_BITS bits fits a u32"))
}

pub fn claim<N: Clone + Eq>(
    row: &Row<N>,
    holder: &N,
    now: u64,
    ttl: u64,
    grace: u64,
) -> Result<(Row<N>, u64), Refused<N>> {
    if let Row::Held {
        holder: current,
        epoch,
        expires_at,
        ..
    } = row
    {
        let lapsed = mutated(Mutation::KeyedSkipsExpiry) || expires_at.saturating_add(grace) < now;
        let reentered = mutated(Mutation::KeyedReentrant) && current == holder;
        if !lapsed && !reentered {
            return Err(Refused::Held {
                holder: current.clone(),
                epoch: *epoch,
                expires_at: *expires_at,
            });
        }
    }
    let epoch = row.epoch() + 1;
    Ok((
        Row::Held {
            holder: holder.clone(),
            epoch,
            expires_at: now.saturating_add(ttl),
            cursor: row.cursor(),
        },
        epoch,
    ))
}

#[must_use]
pub fn holds<N: Eq>(row: &Row<N>, holder: &N, epoch: u64, now: u64) -> bool {
    matches!(
        row,
        Row::Held { holder: current, epoch: held, expires_at, .. }
            if current == holder && *held == epoch && *expires_at > now
    )
}

#[must_use]
pub fn renew<N: Clone + Eq>(
    row: &Row<N>,
    holder: &N,
    epoch: u64,
    now: u64,
    ttl: u64,
) -> Option<Row<N>> {
    match row {
        Row::Held {
            holder: current,
            epoch: held,
            cursor,
            ..
        } if current == holder && *held == epoch => Some(Row::Held {
            holder: holder.clone(),
            epoch,
            expires_at: now.saturating_add(ttl),
            cursor: *cursor,
        }),
        Row::Held { .. } | Row::Released { .. } => None,
    }
}

#[must_use]
pub fn release<N: Eq>(row: &Row<N>, holder: &N, epoch: u64) -> Option<Row<N>> {
    match row {
        Row::Held {
            holder: current,
            epoch: held,
            cursor,
            ..
        } if current == holder && *held == epoch => Some(Row::Released {
            epoch,
            cursor: *cursor,
        }),
        Row::Held { .. } | Row::Released { .. } => None,
    }
}
