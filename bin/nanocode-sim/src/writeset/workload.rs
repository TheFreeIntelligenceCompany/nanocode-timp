use std::collections::BTreeMap;

use super::{
    Invariant, Run,
    record::{self, ID_BYTES, InputClass},
    scale,
};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {}

pub const ALL: [Mutation; 0] = [];

pub const COVERAGE: &[&str] = &[
    "workload_steer",
    "workload_harness",
    "workload_thinking",
    "workload_resend",
    "workload_receiptless",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {}
    }

    pub const fn target(self) -> Invariant {
        match self {}
    }
}

const PROMPT_BYTES: (u64, u64) = (128, 1_024);
const HARNESS_BYTES: (u64, u64) = (64, 512);
const TEXT_BYTES: (u64, u64) = (16, 256);
const TOOL_INPUT_BYTES: (u64, u64) = (32, 128);
const TOOL_OUTPUT_BYTES: (u64, u64) = (64, 4_096);
const THINKING_BYTES: (u64, u64) = (256, 4_000);
const SIGNATURE_BYTES: (u64, u64) = (64, 256);
const SUMMARY_BYTES: (u64, u64) = (512, 2_048);
const CALLS: (u64, u64) = (1, 3);
const TOOLS: (u64, u64) = (1, 3);
const TOOL_TABLE: u64 = 12;
const HARNESS_PPM: u64 = 250_000;
const THINKING_PPM: u64 = 250_000;
const ADAPTIVE_THINKING_PPM: u64 = 750_000;
const COMPACT_AT: (u64, u64) = (16 << 10, 64 << 10);
const SEEN_WINDOW: (u64, u64) = (2, 8);
const STEER_PPM: u64 = 150_000;
const RECEIPT_PPM: u64 = 500_000;
const ACK_LOST_PPM: u64 = 100_000;
const LATE_ACK_PPM: u64 = 200_000;
const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyz ";
const ADAPTIVE_LABEL: &str = "write_set_thinking";
const LATE_ACK_LABEL: &str = "write_set_late_acks";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Idempotent,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recording {
    Reproducible,
    Recorded,
}

#[derive(Clone, Debug)]
pub struct Tool {
    pub id: Vec<u8>,
    pub tool: u64,
    pub input: Vec<u8>,
    pub effect: Effect,
    pub recording: Recording,
    pub receipt: bool,
    pub output: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Call {
    pub steer: Option<([u8; ID_BYTES], Vec<u8>)>,
    pub text: Vec<u8>,
    pub thinking: Option<(Vec<u8>, Vec<u8>)>,
    pub tools: Vec<Tool>,
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub id: [u8; ID_BYTES],
    pub class: InputClass,
    pub prompt: Vec<u8>,
    pub harness: Vec<Vec<u8>>,
    pub calls: Vec<Call>,
    pub summary: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Workload {
    pub turns: Vec<Turn>,
    pub sends: Vec<usize>,
    pub compact_at: u64,
    pub seen_window: usize,
}

fn sized(rng: &mut Rng, (low, high): (u64, u64)) -> Vec<u8> {
    let count = rng.range(low, high);
    (0..count)
        .map(|_| LETTERS[rng.pick(LETTERS.len())])
        .collect()
}

fn id(rng: &mut Rng) -> [u8; ID_BYTES] {
    let mut id = [0; ID_BYTES];
    id[..8].copy_from_slice(&rng.draw().to_le_bytes());
    id[8..].copy_from_slice(&rng.draw().to_le_bytes());
    id
}

fn tool(rng: &mut Rng, turn: usize, call: usize, at: u64) -> Tool {
    let effect = [Effect::None, Effect::Idempotent, Effect::External][rng.pick(3)];
    let recording = match effect {
        Effect::External => Recording::Recorded,
        Effect::None | Effect::Idempotent => {
            [Recording::Reproducible, Recording::Recorded][rng.pick(2)]
        }
    };
    let receipt = effect == Effect::External && rng.chance(RECEIPT_PPM);
    Tool {
        id: format!("toolu_{turn}_{call}_{at}").into_bytes(),
        tool: rng.below(TOOL_TABLE),
        input: sized(rng, TOOL_INPUT_BYTES),
        effect,
        recording,
        receipt,
        output: sized(rng, TOOL_OUTPUT_BYTES),
    }
}

pub fn turns(run: &mut Run) -> Workload {
    let count = scale::turns(run);
    let thinking = run.rng.chance(THINKING_PPM);
    let mut adaptive = Rng::derive(run.seed, ADAPTIVE_LABEL);
    let rng = &mut run.rng;
    let compact_at = rng.range(COMPACT_AT.0, COMPACT_AT.1);
    let seen_window =
        usize::try_from(rng.range(SEEN_WINDOW.0, SEEN_WINDOW.1)).expect("a small window fits");
    let mut turns = (0..usize::try_from(count).expect("a turn count fits"))
        .map(|turn| {
            let calls = rng.range(CALLS.0, CALLS.1);
            Turn {
                id: id(rng),
                class: InputClass::Prompt,
                prompt: sized(rng, PROMPT_BYTES),
                harness: if rng.chance(HARNESS_PPM) {
                    vec![sized(rng, HARNESS_BYTES)]
                } else {
                    Vec::new()
                },
                calls: (0..calls)
                    .map(|call| {
                        let at = usize::try_from(call).expect("a call index fits");
                        Call {
                            steer: (call > 0 && rng.chance(STEER_PPM))
                                .then(|| (id(rng), sized(rng, PROMPT_BYTES))),
                            text: sized(rng, TEXT_BYTES),
                            thinking: if thinking {
                                Some((sized(rng, THINKING_BYTES), sized(rng, SIGNATURE_BYTES)))
                            } else {
                                adaptive.chance(ADAPTIVE_THINKING_PPM).then(|| {
                                    (
                                        sized(&mut adaptive, THINKING_BYTES),
                                        sized(&mut adaptive, SIGNATURE_BYTES),
                                    )
                                })
                            },
                            tools: if call + 1 == calls {
                                Vec::new()
                            } else {
                                (0..rng.range(TOOLS.0, TOOLS.1))
                                    .map(|tool_at| tool(rng, turn, at, tool_at))
                                    .collect()
                            },
                        }
                    })
                    .collect(),
                summary: sized(rng, SUMMARY_BYTES),
            }
        })
        .collect::<Vec<_>>();
    turns = scale::shaped(run, turns);
    let sends = sends(run, &turns, seen_window);
    cover(run, &turns, &sends);
    record::reread(&mut run.rng, &mut turns);
    Workload {
        turns,
        sends,
        compact_at,
        seen_window,
    }
}

impl Turn {
    pub fn steers(&self) -> usize {
        self.calls
            .iter()
            .filter(|call| call.steer.is_some())
            .count()
    }
}

fn sends(run: &mut Run, turns: &[Turn], window: usize) -> Vec<usize> {
    let mut late = Rng::derive(run.seed, LATE_ACK_LABEL);
    let mut due: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (at, turn) in turns.iter().enumerate() {
        let rng = if run.rng.chance(ACK_LOST_PPM) {
            &mut run.rng
        } else if late.chance(LATE_ACK_PPM) {
            &mut late
        } else {
            continue;
        };
        let mut after = turn.steers();
        let mut reach = at;
        while after < window && reach + 1 < turns.len() {
            let next = after + 1 + turns[reach + 1].steers();
            if next >= window {
                break;
            }
            after = next;
            reach += 1;
        }
        if after >= window {
            continue;
        }
        let delay = rng.range(0, (reach - at) as u64);
        due.entry(at + usize::try_from(delay).expect("a delay fits"))
            .or_default()
            .push(at);
    }
    let mut sends = Vec::new();
    for at in 0..turns.len() {
        sends.push(at);
        sends.extend(due.remove(&at).unwrap_or_default());
    }
    sends
}

fn cover(run: &mut Run, turns: &[Turn], sends: &[usize]) {
    if sends.len() > turns.len() {
        run.cover("workload_resend");
    }
    for turn in turns {
        if turn.steers() > 0 {
            run.cover("workload_steer");
        }
        if !turn.harness.is_empty() {
            run.cover("workload_harness");
        }
        for call in &turn.calls {
            if call.thinking.is_some() {
                run.cover("workload_thinking");
            }
            if call
                .tools
                .iter()
                .any(|tool| tool.effect == Effect::External && !tool.receipt)
            {
                run.cover("workload_receiptless");
            }
        }
    }
}
