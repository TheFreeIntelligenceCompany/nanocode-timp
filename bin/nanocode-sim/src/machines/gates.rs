use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
};

use super::{Canary, Entry, Model, Part, Report, walk};

const BATCHES: usize = 2;
const DEEP_BATCHES: usize = 3;
const CALLS: usize = 2;
const PART: &str = "turn";
const MOVES: [(&str, &str); 8] = [
    ("open", "pending"),
    ("pending", "gated"),
    ("pending", "replied"),
    ("gated", "executing"),
    ("gated", "pending"),
    ("executing", "pending"),
    ("reconciling", "pending"),
    ("replied", "closed"),
];
const RESUMES: [(&str, &str); 4] = [
    ("pending", "open"),
    ("pending", "reconciling"),
    ("gated", "reconciling"),
    ("executing", "reconciling"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Effect {
    None,
    External,
}

const EFFECTS: [Effect; 2] = [Effect::None, Effect::External];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Ok,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item {
    Input,
    Uses(usize),
    Result(usize, usize, Outcome),
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Recovered,
    NotDispatched,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Receive,
    Put,
    Sync,
    Ack,
    Publish,
    Model,
    Run(usize, usize),
    Dispatch(usize, usize),
    Recover(usize, usize, Answer),
    Crash { power: bool },
}

#[derive(Clone, Copy)]
enum Plant {
    EffectBeforeGate,
    AckBeforeGate,
    ReplyBeforeGate,
    RedispatchOnResume,
    UnknownNotSurfaced,
}

impl Plant {
    const ALL: [Self; 5] = [
        Self::EffectBeforeGate,
        Self::AckBeforeGate,
        Self::ReplyBeforeGate,
        Self::RedispatchOnResume,
        Self::UnknownNotSurfaced,
    ];
}

static PLANTED: [AtomicBool; Plant::ALL.len()] =
    [const { AtomicBool::new(false) }; Plant::ALL.len()];

fn planted(plant: Plant) -> bool {
    PLANTED[plant as usize].load(Ordering::Relaxed)
}

fn plant(plant: Plant, on: bool) {
    PLANTED[plant as usize].store(on, Ordering::Relaxed);
}

#[derive(Clone, Debug)]
pub struct Turn {
    shape: Vec<Vec<Effect>>,
    synced: Vec<Item>,
    written: Vec<Item>,
    pending: Vec<Item>,
    gated: BTreeSet<usize>,
    skipped: BTreeSet<(usize, usize)>,
    acked: bool,
    replied: bool,
    effects: BTreeMap<(usize, usize), usize>,
}

impl Turn {
    fn known(&self) -> impl Iterator<Item = &Item> {
        self.synced.iter().chain(&self.written).chain(&self.pending)
    }

    fn has(&self, item: Item) -> bool {
        self.known().any(|known| *known == item)
    }

    fn durable(&self, item: Item) -> bool {
        self.synced.contains(&item)
    }

    fn answered(&self, batch: usize, call: usize) -> bool {
        self.known()
            .any(|item| matches!(item, Item::Result(b, c, _) if *b == batch && *c == call))
    }

    fn resolved(&self, batch: usize, call: usize) -> bool {
        self.answered(batch, call) || self.skipped.contains(&(batch, call))
    }

    fn calls(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        (0..self.shape.len())
            .filter(|batch| self.has(Item::Uses(*batch)))
            .flat_map(|batch| (0..self.shape[batch].len()).map(move |call| (batch, call)))
    }

    fn unresolved(&self) -> Option<(usize, usize)> {
        self.calls()
            .find(|(batch, call)| !self.resolved(*batch, *call))
    }

    fn external(&self, batch: usize) -> bool {
        self.shape[batch].contains(&Effect::External)
    }

    fn executed(&self, batch: usize, call: usize) -> usize {
        self.effects
            .get(&(batch, call))
            .copied()
            .unwrap_or_default()
    }

    fn outputs(&self) -> usize {
        self.known()
            .filter(|item| matches!(item, Item::Uses(_) | Item::Text))
            .count()
    }

    const fn closed(&self) -> bool {
        self.acked && self.replied
    }

    fn next(&self) -> Vec<Step> {
        if self.closed() {
            return Vec::new();
        }
        if !self.has(Item::Input) {
            return if self.acked {
                Vec::new()
            } else {
                vec![Step::Receive]
            };
        }
        if !self.written.is_empty() {
            return vec![Step::Sync];
        }
        let ackable = if planted(Plant::AckBeforeGate) {
            self.has(Item::Input)
        } else {
            self.durable(Item::Input)
        };
        if ackable && !self.acked {
            return vec![Step::Ack];
        }
        let publishable = if planted(Plant::ReplyBeforeGate) {
            self.has(Item::Text)
        } else {
            self.durable(Item::Text)
        };
        if publishable && !self.replied {
            return vec![Step::Publish];
        }
        if self.has(Item::Text) {
            return if self.durable(Item::Text) {
                Vec::new()
            } else {
                vec![Step::Put]
            };
        }
        let Some((batch, call)) = self.unresolved() else {
            return vec![Step::Model];
        };
        if !self.external(batch) {
            return vec![Step::Run(batch, call)];
        }
        let gated = self.durable(Item::Uses(batch));
        if !gated && !planted(Plant::EffectBeforeGate) {
            return vec![Step::Put];
        }
        if self.shape[batch][call] == Effect::None {
            return vec![Step::Run(batch, call)];
        }
        if !gated || self.gated.contains(&batch) || planted(Plant::RedispatchOnResume) {
            return vec![Step::Dispatch(batch, call)];
        }
        let started = if self.executed(batch, call) > 0 {
            Answer::Recovered
        } else {
            Answer::NotDispatched
        };
        [started, Answer::Unknown]
            .into_iter()
            .map(|answer| Step::Recover(batch, call, answer))
            .collect()
    }

    fn dispatch(&mut self, batch: usize, call: usize) {
        *self.effects.entry((batch, call)).or_default() += 1;
        self.pending.push(Item::Result(batch, call, Outcome::Ok));
    }

    fn phase(&self) -> &'static str {
        if self.closed() {
            return "closed";
        }
        if self.durable(Item::Text) {
            return "replied";
        }
        if let Some((batch, _)) = self.unresolved()
            && self.external(batch)
            && self.durable(Item::Uses(batch))
        {
            return if !self.gated.contains(&batch) {
                "reconciling"
            } else if (0..self.shape[batch].len()).any(|call| self.answered(batch, call)) {
                "executing"
            } else {
                "gated"
            };
        }
        if self.known().all(|item| *item == Item::Input) {
            "open"
        } else {
            "pending"
        }
    }

    fn lost(&self) -> Option<String> {
        if self.acked && !self.durable(Item::Input) {
            return Some("D1 an acknowledged input is not durable".to_owned());
        }
        if self.replied && !self.durable(Item::Text) {
            return Some("D1 a reply the user saw is not durable".to_owned());
        }
        self.effects.iter().find_map(|((batch, call), runs)| {
            if *runs > 1 {
                Some(format!(
                    "D3 external effect {batch}.{call} ran {runs} times"
                ))
            } else if !self.durable(Item::Uses(*batch)) {
                Some(format!(
                    "D1 executed external effect {batch}.{call} has no durable tool use"
                ))
            } else {
                None
            }
        })
    }
}

fn shapes(batches: usize) -> Vec<Vec<Vec<Effect>>> {
    let mut batch_shapes: Vec<Vec<Effect>> = Vec::new();
    let mut width: Vec<Vec<Effect>> = vec![Vec::new()];
    for _ in 0..CALLS {
        width = width
            .into_iter()
            .flat_map(|calls| {
                EFFECTS.into_iter().map(move |effect| {
                    let mut grown = calls.clone();
                    grown.push(effect);
                    grown
                })
            })
            .collect();
        batch_shapes.extend(width.iter().cloned());
    }
    let mut all = vec![Vec::new()];
    let mut level: Vec<Vec<Vec<Effect>>> = vec![Vec::new()];
    for _ in 0..batches {
        level = level
            .into_iter()
            .flat_map(|turn| {
                batch_shapes.iter().map(move |batch| {
                    let mut grown = turn.clone();
                    grown.push(batch.clone());
                    grown
                })
            })
            .collect();
        all.extend(level.iter().cloned());
    }
    all
}

pub struct Gates {
    batches: usize,
}

impl Model for Gates {
    type State = Turn;
    type Event = Step;

    fn name(&self) -> &'static str {
        "write_gates"
    }

    fn depth(&self) -> usize {
        usize::MAX
    }

    fn initial(&self) -> Result<Vec<Turn>, String> {
        Ok(shapes(self.batches)
            .into_iter()
            .map(|shape| Turn {
                shape,
                synced: Vec::new(),
                written: Vec::new(),
                pending: Vec::new(),
                gated: BTreeSet::new(),
                skipped: BTreeSet::new(),
                acked: false,
                replied: false,
                effects: BTreeMap::new(),
            })
            .collect())
    }

    fn events(&self, turn: &Turn) -> Vec<Step> {
        let mut steps = turn.next();
        if !turn.closed() {
            steps.extend([Step::Crash { power: false }, Step::Crash { power: true }]);
        }
        steps
    }

    fn label(&self, step: &Step) -> &'static str {
        match step {
            Step::Receive => "receive",
            Step::Put => "put",
            Step::Sync => "sync",
            Step::Ack => "ack",
            Step::Publish => "publish",
            Step::Model => "model",
            Step::Run(..) => "run",
            Step::Dispatch(..) => "dispatch",
            Step::Recover(..) => "recover",
            Step::Crash { .. } => "crash",
        }
    }

    fn apply(&self, turn: &mut Turn, step: &Step) -> Result<bool, String> {
        match *step {
            Step::Receive => turn.pending.push(Item::Input),
            Step::Put => turn.written = std::mem::take(&mut turn.pending),
            Step::Sync => {
                for item in std::mem::take(&mut turn.written) {
                    if let Item::Uses(batch) = item {
                        turn.gated.insert(batch);
                    }
                    turn.synced.push(item);
                }
            }
            Step::Ack => turn.acked = true,
            Step::Publish => turn.replied = true,
            Step::Model => {
                let output = turn.outputs();
                turn.pending.push(if output < turn.shape.len() {
                    Item::Uses(output)
                } else {
                    Item::Text
                });
            }
            Step::Run(batch, call) => turn.pending.push(Item::Result(batch, call, Outcome::Ok)),
            Step::Dispatch(batch, call) | Step::Recover(batch, call, Answer::NotDispatched) => {
                turn.dispatch(batch, call);
            }
            Step::Recover(batch, call, Answer::Recovered) => {
                turn.pending.push(Item::Result(batch, call, Outcome::Ok));
            }
            Step::Recover(batch, call, Answer::Unknown) => {
                if planted(Plant::UnknownNotSurfaced) {
                    turn.skipped.insert((batch, call));
                } else {
                    turn.pending
                        .push(Item::Result(batch, call, Outcome::Unknown));
                }
            }
            Step::Crash { power } => {
                let written = std::mem::take(&mut turn.written);
                if !power {
                    turn.synced.extend(written);
                }
                turn.pending.clear();
                turn.gated.clear();
                turn.skipped.clear();
            }
        }
        Ok(true)
    }

    fn key(&self, turn: &Turn) -> String {
        format!("{turn:?}")
    }

    fn parts(&self, turn: &Turn) -> Vec<Part> {
        vec![Part {
            name: PART.to_owned(),
            phase: turn.phase(),
            detail: format!("{turn:?}"),
        }]
    }

    fn moves(&self) -> Vec<(&'static str, &'static str)> {
        MOVES.into_iter().chain(RESUMES).collect()
    }

    fn done(&self, turn: &Turn) -> bool {
        turn.closed()
    }

    fn invariant(&self, turn: &Turn) -> Result<(), String> {
        turn.lost().map_or(Ok(()), Err)
    }

    fn after(
        &self,
        before: &Turn,
        step: &Step,
        _after: &Turn,
        _accepted: bool,
    ) -> Result<(), String> {
        if *step != Step::Model {
            return Ok(());
        }
        match before
            .calls()
            .find(|(batch, call)| !before.answered(*batch, *call))
        {
            Some((batch, call)) => Err(format!(
                "D3 the model was called with tool use {batch}.{call} unanswered"
            )),
            None => Ok(()),
        }
    }
}

fn walked(deep: bool, stop: Option<&'static str>) -> Report {
    walk(
        &Gates {
            batches: if deep { DEEP_BATCHES } else { BATCHES },
        },
        stop,
    )
}

pub fn models() -> Vec<Entry> {
    vec![Entry {
        name: "write_gates",
        run: walked,
    }]
}

pub fn canaries() -> Vec<Canary> {
    vec![
        Canary {
            name: "gates_effect_before_gate",
            model: "write_gates",
            property: "invariant",
            plant: |on| plant(Plant::EffectBeforeGate, on),
        },
        Canary {
            name: "gates_ack_input_before_gate",
            model: "write_gates",
            property: "invariant",
            plant: |on| plant(Plant::AckBeforeGate, on),
        },
        Canary {
            name: "gates_reply_before_gate",
            model: "write_gates",
            property: "invariant",
            plant: |on| plant(Plant::ReplyBeforeGate, on),
        },
        Canary {
            name: "gates_redispatch_on_resume",
            model: "write_gates",
            property: "invariant",
            plant: |on| plant(Plant::RedispatchOnResume, on),
        },
        Canary {
            name: "gates_unknown_not_surfaced",
            model: "write_gates",
            property: "postcondition",
            plant: |on| plant(Plant::UnknownNotSurfaced, on),
        },
    ]
}
