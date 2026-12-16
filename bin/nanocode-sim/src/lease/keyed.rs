use std::collections::BTreeMap;

use nanocode_partitions::{
    Row,
    keyed::{self, Slot},
};

use super::LeaseStats;
use crate::rng::{FNV_OFFSET, Rng, fnv};

const NODES_MIN: u64 = 2;
const NODES_MAX: u64 = 4;
const TASKS_MIN: u64 = 2;
const TASKS_MAX: u64 = 3;
const KEYS_MIN: u64 = 1;
const KEYS_MAX: u64 = 4;
const STEPS_MIN: u64 = 200;
const STEPS_MAX: u64 = 600;
const TTL_MS: u64 = 1_000;
const GRACE_MS: u64 = 300;
const MARGIN_MS: u64 = 200;
const TICK_MS_MAX: u64 = 150;
const START_MS: u64 = 1_000_000;
const CLAIM_PPM: u64 = 400_000;
const RENEW_PPM: u64 = 500_000;
const RELEASE_PPM: u64 = 100_000;
const PAUSE_PPM: u64 = 20_000;
const PAUSE_MS_MIN: u64 = TTL_MS / 2;
const PAUSE_MS_MAX: u64 = TTL_MS * 3;

#[derive(Clone, Copy, Debug)]
struct Inside {
    slot: Slot,
    epoch: u64,
    renewed_at: u64,
}

#[derive(Clone, Copy, Debug)]
struct Task {
    node: u32,
    inside: Option<Inside>,
    paused_until: u64,
}

impl Task {
    const fn believes(&self, now: u64) -> Option<Inside> {
        match self.inside {
            Some(inside) if inside.renewed_at + TTL_MS - MARGIN_MS > now => Some(inside),
            _ => None,
        }
    }
}

pub(super) fn run(seed: u64, stats: &mut LeaseStats) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "lease-keyed");
    let nodes = rng.range(NODES_MIN, NODES_MAX + 1);
    let keys: Vec<Slot> = (0..rng.range(KEYS_MIN, KEYS_MAX + 1))
        .map(|key| keyed::slot_of(format!("hand-secrets:{seed}:{key}").as_bytes()))
        .collect();
    let mut tasks: Vec<Task> = (0..nodes)
        .flat_map(|node| {
            let node = u32::try_from(node).expect("a small node count fits a u32");
            let count = rng.range(TASKS_MIN, TASKS_MAX + 1);
            (0..count).map(move |_| Task {
                node,
                inside: None,
                paused_until: 0,
            })
        })
        .collect();
    let mut rows: BTreeMap<Slot, Row<u32>> = BTreeMap::new();
    let mut now = START_MS;
    let mut digest = FNV_OFFSET;
    for _ in 0..rng.range(STEPS_MIN, STEPS_MAX + 1) {
        now += rng.range(1, TICK_MS_MAX + 1);
        for at in 0..tasks.len() {
            let task = tasks[at];
            if task.paused_until > now {
                continue;
            }
            match (task.inside, task.believes(now)) {
                (Some(_), None) => {
                    stats.keyed_lapsed += 1;
                    tasks[at].inside = None;
                }
                (_, Some(inside)) => {
                    let row = rows
                        .get(&inside.slot)
                        .cloned()
                        .unwrap_or_else(Row::unclaimed);
                    if !keyed::holds(&row, &task.node, inside.epoch, now) {
                        return Err(format!(
                            "task {at} on node {} believes it holds slot {} at epoch {} but the row is {row:?}",
                            task.node, inside.slot.0, inside.epoch
                        ));
                    }
                    if rng.chance(PAUSE_PPM) {
                        tasks[at].paused_until = now + rng.range(PAUSE_MS_MIN, PAUSE_MS_MAX + 1);
                    } else if rng.chance(RELEASE_PPM) {
                        if let Some(released) = keyed::release(&row, &task.node, inside.epoch) {
                            rows.insert(inside.slot, released);
                            stats.keyed_released += 1;
                        }
                        tasks[at].inside = None;
                    } else if rng.chance(RENEW_PPM)
                        && let Some(renewed) =
                            keyed::renew(&row, &task.node, inside.epoch, now, TTL_MS)
                    {
                        rows.insert(inside.slot, renewed);
                        tasks[at].inside = Some(Inside {
                            renewed_at: now,
                            ..inside
                        });
                        stats.keyed_renewed += 1;
                    }
                }
                (None, None) if rng.chance(CLAIM_PPM) => {
                    let slot = keys[rng.pick(keys.len())];
                    let row = rows.get(&slot).cloned().unwrap_or_else(Row::unclaimed);
                    match keyed::claim(&row, &task.node, now, TTL_MS, GRACE_MS) {
                        Ok((claimed, epoch)) => {
                            if row.holder().is_some() {
                                stats.keyed_takeovers += 1;
                            }
                            rows.insert(slot, claimed);
                            tasks[at].inside = Some(Inside {
                                slot,
                                epoch,
                                renewed_at: now,
                            });
                            stats.keyed_claimed += 1;
                            digest = fnv(digest, &epoch.to_le_bytes());
                        }
                        Err(_) => stats.keyed_refused += 1,
                    }
                }
                (None, None) => {}
            }
            for slot in &keys {
                let holders: Vec<usize> = tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, other)| {
                        other
                            .believes(now)
                            .is_some_and(|inside| inside.slot == *slot)
                    })
                    .map(|(index, _)| index)
                    .collect();
                if holders.len() > 1 {
                    return Err(format!(
                        "tasks {holders:?} all believe they hold slot {} at {now}",
                        slot.0
                    ));
                }
            }
        }
    }
    Ok(digest)
}
