use std::collections::BTreeMap;

use nanocode_digest::blake3;

use super::{
    Invariant, Run, WriteSetMutation, disk,
    meter::{self, TurnMeter},
    record::{self, Block, Content, Entry, Gate, HASH_BYTES, ID_BYTES, InputClass, Kind, Status},
    render,
    resume::{self, Live},
    scale,
    store::{self, Appended, Chunk, Crashed, Head, Store},
    workload::{Call, Effect, Turn, Workload},
    world::{Owed, Recovery, World},
};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    EffectBeforeGate,
    ReplyBeforeGate,
    AckInputBeforeGate,
    DedupeInMemoryOnly,
    CompactionForgetsIds,
    RedispatchOnResume,
    UnknownNotSurfaced,
    GatePerCall,
    ExtraGatePerReadBatch,
}

pub const ALL: [Mutation; 9] = [
    Mutation::EffectBeforeGate,
    Mutation::ReplyBeforeGate,
    Mutation::AckInputBeforeGate,
    Mutation::DedupeInMemoryOnly,
    Mutation::CompactionForgetsIds,
    Mutation::RedispatchOnResume,
    Mutation::UnknownNotSurfaced,
    Mutation::GatePerCall,
    Mutation::ExtraGatePerReadBatch,
];

pub const COVERAGE: &[&str] = &[
    "crash_before_effect",
    "crash_before_reply",
    "crash_before_compaction",
    "crash_after_effect",
    "crash_after_reply",
    "crash_after_compaction",
    "crash_after_dispatch",
    "crash_in_batch",
    "crash_in_claim",
    "crash_in_resume",
    "crash_in_reconcile",
    "resume_open_turn",
    "resume_rerun_read",
    "dedupe_live",
    "dedupe_seen",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::EffectBeforeGate => "effect_before_gate",
            Self::ReplyBeforeGate => "reply_before_gate",
            Self::AckInputBeforeGate => "ack_input_before_gate",
            Self::DedupeInMemoryOnly => "dedupe_in_memory_only",
            Self::CompactionForgetsIds => "compaction_forgets_ids",
            Self::RedispatchOnResume => "redispatch_on_resume",
            Self::UnknownNotSurfaced => "unknown_not_surfaced",
            Self::GatePerCall => "gate_per_call",
            Self::ExtraGatePerReadBatch => "extra_gate_per_read_batch",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::EffectBeforeGate | Self::ReplyBeforeGate | Self::AckInputBeforeGate => {
                Invariant::D1
            }
            Self::DedupeInMemoryOnly | Self::CompactionForgetsIds => Invariant::D2,
            Self::RedispatchOnResume | Self::UnknownNotSurfaced => Invariant::D3,
            Self::GatePerCall | Self::ExtraGatePerReadBatch => Invariant::D7,
        }
    }
}

const TEMPLATE: &[u8] = b"write_set template v1";
const COMPLETED: u8 = 0;
const UNKNOWN_OUTCOME: &[u8] =
    b"the outcome of this tool call is unknown: the process stopped after dispatching it and no receipt recovers it";
const CRASHES: (u64, u64) = (2, 8);
const LOSSES: (u64, u64) = (1, 2);
const LOSS_LABEL: &str = "write_set_losses";
const STORE_FAULTS: (u64, u64) = (1, 3);
const FAULT_LABEL: &str = "write_set_faults";
const DISPATCH_CRASH_PPM: u64 = 200_000;
const RESTART_CRASH_PPM: u64 = 200_000;
const RESTART_OPS: u64 = 2;
const REPLY_OPS: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Crashed,
    Fenced,
}

impl From<Crashed> for Stop {
    fn from(_: Crashed) -> Self {
        Self::Crashed
    }
}

enum TurnGate {
    Open {
        entries: Vec<Entry>,
    },
    Pending {
        call: usize,
        entries: Vec<Entry>,
    },
    Gated {
        seq: u64,
        call: usize,
    },
    Executing {
        seq: u64,
        call: usize,
        results: Vec<Entry>,
    },
    Reconciling {
        epoch: u64,
        seq: u64,
        call: usize,
        unresolved: Vec<usize>,
    },
    Replied {
        seq: u64,
    },
    Closed,
}

pub struct Writer {
    pub epoch: u64,
    pub head: Head,
    pub live: Live,
    memory: Vec<[u8; ID_BYTES]>,
    unacked: Vec<[u8; ID_BYTES]>,
    last: Option<Kind>,
    dispatched: bool,
    chunks: Vec<Chunk>,
    compactions: u64,
}

fn blocks(call: &Call) -> (Vec<Block>, usize) {
    let mut blocks = Vec::new();
    if let Some((text, signature)) = &call.thinking {
        blocks.push(Block::Thinking {
            text: text.clone(),
            signature: signature.clone(),
        });
    }
    blocks.push(Block::Text(call.text.clone()));
    let first = blocks.len();
    blocks.extend(call.tools.iter().map(|tool| Block::ToolUse {
        id: tool.id.clone(),
        tool: tool.tool,
        input: tool.input.clone(),
    }));
    (blocks, first)
}

fn external(call: &Call) -> bool {
    call.tools
        .iter()
        .any(|tool| tool.effect == Effect::External)
}

fn key(run: &Run, epoch: u64, turn: u64, seq: u64, block: usize) -> [u8; ID_BYTES] {
    let mut input = Vec::new();
    for word in [run.key, epoch, turn, seq, block as u64] {
        input.extend_from_slice(&word.to_le_bytes());
    }
    let mut key = [0; ID_BYTES];
    key.copy_from_slice(&blake3(&input).as_bytes()[..ID_BYTES]);
    key
}

fn opened(live: &Live) -> usize {
    live.entries
        .iter()
        .rposition(|(_, entry)| matches!(entry, Entry::Close { .. }))
        .map_or(0, |at| at + 1)
}

impl Writer {
    pub const fn new(head: Head, live: Live) -> Self {
        Self {
            epoch: head.epoch,
            head,
            live,
            memory: Vec::new(),
            unacked: Vec::new(),
            last: None,
            dispatched: false,
            chunks: Vec::new(),
            compactions: 0,
        }
    }

    fn template() -> [u8; HASH_BYTES] {
        *blake3(TEMPLATE).as_bytes()
    }

    fn seen(&self, run: &mut Run, id: &[u8; ID_BYTES]) -> bool {
        if run.is(WriteSetMutation::Writer(Mutation::DedupeInMemoryOnly)) {
            return self.memory.contains(id);
        }
        let live = self.live.entries.iter().any(|(_, entry)| {
            matches!(entry, Entry::Input { class, id: at, .. } if *class != InputClass::Harness && at == id)
        });
        if live {
            run.cover("dedupe_live");
            return true;
        }
        let seen = self
            .live
            .entries
            .iter()
            .any(|(_, entry)| matches!(entry, Entry::Seen { ids, .. } if ids.contains(id)));
        if seen {
            run.cover("dedupe_seen");
        }
        seen
    }

    fn recent(&self, window: usize) -> Vec<[u8; ID_BYTES]> {
        let mut ids: Vec<_> = self
            .live
            .entries
            .iter()
            .flat_map(|(_, entry)| match entry {
                Entry::Input { class, id, .. } if *class != InputClass::Harness => vec![*id],
                Entry::Seen { ids, .. } => ids.clone(),
                _ => Vec::new(),
            })
            .collect();
        let skip = ids.len().saturating_sub(window);
        ids.drain(..skip);
        ids
    }

    fn templated(&self) -> bool {
        self.live
            .entries
            .iter()
            .any(|(_, entry)| matches!(entry, Entry::Template { .. }))
    }

    fn crashed(&self, run: &mut Run, kind: Kind) {
        run.cover(match kind {
            Kind::Effect => "crash_before_effect",
            Kind::Reply => "crash_before_reply",
            Kind::Compaction | Kind::AtRisk => "crash_before_compaction",
        });
        match self.last {
            Some(Kind::Effect) => run.cover("crash_after_effect"),
            Some(Kind::Reply) => run.cover("crash_after_reply"),
            Some(Kind::Compaction | Kind::AtRisk) => run.cover("crash_after_compaction"),
            None => {}
        }
        if self.dispatched {
            run.cover("crash_after_dispatch");
        }
    }

    fn gate(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        kind: Kind,
        entries: Vec<Entry>,
    ) -> Result<u64, Stop> {
        let seq = self.head.last + 1;
        let gate = Gate {
            kind,
            epoch: self.epoch,
            seq,
            turn: self.live.next_turn(),
            entries,
        };
        let gate = meter::derive(run, gate, &self.live);
        let bytes = record::encode(&gate, run.key);
        let chunks = std::mem::take(&mut self.chunks);
        run.meter.gate(&gate, bytes.len(), chunks.len());
        run.meter.chunked(&chunks);
        run.mix(&bytes);
        let compaction = scale::rolls(run, kind);
        disk::power(
            run,
            store,
            &self.live,
            &disk::Append {
                epoch: self.epoch,
                seq,
                root: compaction,
                gate: &bytes,
                chunks: &chunks,
            },
        );
        loop {
            let appended = if world.due(store) {
                Err(Crashed)
            } else {
                store.append(self.epoch, seq, compaction, &bytes, &chunks)
            };
            let Ok(appended) = appended else {
                run.meter.attempted(store.meter());
                self.crashed(run, kind);
                return Err(Stop::Crashed);
            };
            match appended {
                Appended::Durable => break,
                Appended::Fenced => {
                    run.meter.attempted(store.meter());
                    return Err(Stop::Fenced);
                }
                Appended::Uncertain
                    if run.is(WriteSetMutation::Store(
                        store::Mutation::UncertainRetriedBlind,
                    )) => {}
                Appended::Uncertain => {
                    let head = if world.due(store) {
                        Err(Crashed)
                    } else {
                        store.head()
                    };
                    let Ok(head) = head else {
                        run.meter.attempted(store.meter());
                        self.crashed(run, kind);
                        return Err(Stop::Crashed);
                    };
                    match head {
                        Some(head) if head.epoch == self.epoch && head.last == seq => break,
                        Some(head) if head.epoch == self.epoch && head.last + 1 == seq => {}
                        Some(_) | None => {
                            run.meter.attempted(store.meter());
                            return Err(Stop::Fenced);
                        }
                    }
                }
            }
        }
        self.head.last = seq;
        if compaction {
            self.head.root = seq;
        }
        run.meter.stored(store.meter(), self.head);
        ledger(run, world, seq, &gate.entries);
        for id in self.unacked.drain(..) {
            world.ack(id);
        }
        self.last = Some(kind);
        self.dispatched = false;
        self.live.apply(seq, gate);
        self.live
            .chunks
            .extend(chunks.into_iter().map(|chunk| (chunk.hash, chunk.body)));
        render::check(run, store, &mut self.live, &bytes, &world.workspace);
        Ok(seq)
    }

    fn compact(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
        turn: &Turn,
    ) -> Result<(), Stop> {
        self.compactions += 1;
        if resume::sampled(self.compactions) {
            settle(run, store, world);
        } else {
            owed(run, world, &self.live, self.head);
        }
        let ids = if run.is(WriteSetMutation::Writer(Mutation::CompactionForgetsIds)) {
            Vec::new()
        } else {
            self.recent(workload.seen_window)
        };
        let entries = vec![
            Entry::Template {
                digest: Self::template(),
            },
            Entry::Summary {
                content: Content::Inline(turn.summary.clone()),
            },
            Entry::Seen {
                turns: vec![0; ids.len()],
                ids,
            },
        ];
        self.gate(run, store, world, Kind::Compaction, entries)?;
        run.count("compactions", 1);
        Ok(())
    }

    fn receive(&mut self, run: &mut Run, world: &mut World, id: [u8; ID_BYTES]) {
        self.unacked.push(id);
        if run.is(WriteSetMutation::Writer(Mutation::AckInputBeforeGate)) {
            world.ack(id);
        }
    }

    fn input(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
        turn: &Turn,
    ) -> Result<(), Stop> {
        if self.seen(run, &turn.id) {
            run.count("deduped", 1);
            world.ack(turn.id);
            return Ok(());
        }
        self.memory.push(turn.id);
        let mut entries = Vec::new();
        entries.push(Entry::Input {
            class: turn.class,
            id: turn.id,
            content: Content::Inline(turn.prompt.clone()),
        });
        for (at, harness) in turn.harness.iter().enumerate() {
            let mut id = turn.id;
            id[0] ^= u8::try_from(at + 1).expect("a few harness entries per turn");
            entries.push(Entry::Input {
                class: InputClass::Harness,
                id,
                content: Content::Inline(harness.clone()),
            });
        }
        self.run_turn(
            run,
            store,
            world,
            workload,
            turn,
            TurnGate::Open { entries },
            true,
        )
    }

    fn resume_turn(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
    ) -> Result<(), Stop> {
        let start = opened(&self.live);
        let open = self.live.entries[start..]
            .iter()
            .find_map(|(_, entry)| match entry {
                Entry::Input {
                    class: InputClass::Prompt,
                    id,
                    ..
                } => Some(*id),
                _ => None,
            });
        let Some(id) = open else {
            return Ok(());
        };
        let Some(turn) = workload.turns.iter().find(|turn| turn.id == id) else {
            run.fail(
                Invariant::D1,
                "the open turn's input matches no client input".to_owned(),
            );
            return Ok(());
        };
        run.cover("resume_open_turn");
        let region = &self.live.entries[start..];
        let last = region.iter().rev().find_map(|(seq, entry)| match entry {
            Entry::Output { call, blocks } => Some((*seq, *call, blocks)),
            _ => None,
        });
        let phase = match last {
            None => TurnGate::Pending {
                call: 0,
                entries: Vec::new(),
            },
            Some((seq, call, blocks)) => {
                let unresolved: Vec<usize> = blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| matches!(block, Block::ToolUse { .. }))
                    .map(|(at, _)| at)
                    .filter(|at| {
                        !region.iter().any(|(_, entry)| {
                            matches!(entry, Entry::Result { call: done, block, .. } if *done == call && *block == *at as u64)
                        })
                    })
                    .collect();
                let call = usize::try_from(call).expect("a call index fits");
                if unresolved.is_empty() {
                    TurnGate::Pending {
                        call: call + 1,
                        entries: Vec::new(),
                    }
                } else {
                    TurnGate::Reconciling {
                        epoch: self.live.epoch,
                        seq,
                        call,
                        unresolved,
                    }
                }
            }
        };
        self.run_turn(run, store, world, workload, turn, phase, false)
    }

    fn surfaced(&self, run: &mut Run, call: usize, entries: &[Entry]) {
        let start = opened(&self.live);
        let region = || {
            self.live.entries[start..]
                .iter()
                .map(|(_, entry)| entry)
                .chain(entries.iter())
        };
        let call = call as u64;
        let Some(blocks) = region().find_map(|entry| match entry {
            Entry::Output { call: at, blocks } if *at == call => Some(blocks),
            _ => None,
        }) else {
            return;
        };
        for (at, block) in blocks.iter().enumerate() {
            if !matches!(block, Block::ToolUse { .. }) {
                continue;
            }
            run.checked(Invariant::D3);
            let found = region().any(|entry| {
                matches!(entry, Entry::Result { call: done, block, .. } if *done == call && *block == at as u64)
            });
            if !found {
                run.fail(
                    Invariant::D3,
                    format!("tool use at call {call} block {at} has no result before the next model call"),
                );
            }
        }
    }

    fn execute(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        call: &Call,
        at: usize,
        mut seq: u64,
        results: &mut Vec<Entry>,
    ) -> Result<(), Stop> {
        let (_, first) = blocks(call);
        let turn = self.live.next_turn();
        let mut gated = false;
        for (index, tool) in call.tools.iter().enumerate() {
            let block = first + index;
            let output = if tool.effect == Effect::External {
                if gated && run.is(WriteSetMutation::Writer(Mutation::GatePerCall)) {
                    seq = self.gate(run, store, world, Kind::Effect, std::mem::take(results))?;
                }
                gated = true;
                let key = key(run, self.epoch, turn, seq, block);
                let Ok(output) =
                    world.dispatch(run, key, seq, &tool.id, &tool.output, tool.receipt)
                else {
                    run.cover("crash_in_batch");
                    return Err(Stop::Crashed);
                };
                self.dispatched = true;
                world.workspace.edit(tool);
                if world.lose() {
                    run.cover("crash_in_batch");
                    return Err(Stop::Crashed);
                }
                Content::Inline(output)
            } else {
                render::content(&mut world.workspace, tool, tool.output.clone())
            };
            results.push(Entry::Result {
                call: at as u64,
                block: block as u64,
                status: Status::Ok,
                content: record::settle(run, &self.live, output, &mut self.chunks),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
        turn: &Turn,
        mut phase: TurnGate,
        fresh: bool,
    ) -> Result<(), Stop> {
        let number = self.live.next_turn();
        let batches = turn.calls.iter().filter(|call| external(call)).count() as u64;
        loop {
            phase = match phase {
                TurnGate::Open { mut entries } => {
                    if self.live.plain > workload.compact_at {
                        self.compact(run, store, world, workload, turn)?;
                    }
                    self.receive(run, world, turn.id);
                    if !self.templated() {
                        entries.insert(
                            0,
                            Entry::Template {
                                digest: Self::template(),
                            },
                        );
                    }
                    TurnGate::Pending { call: 0, entries }
                }
                TurnGate::Pending { call, mut entries } => {
                    if call > 0 {
                        self.surfaced(run, call - 1, &entries);
                    }
                    let Some(model) = turn.calls.get(call) else {
                        run.fail(
                            Invariant::D1,
                            format!("turn resumed past its last model call {call}"),
                        );
                        return Ok(());
                    };
                    if let Some((id, text)) = &model.steer {
                        self.receive(run, world, *id);
                        entries.push(Entry::Input {
                            class: InputClass::Steer,
                            id: *id,
                            content: Content::Inline(text.clone()),
                        });
                    }
                    let (blocks, _) = blocks(model);
                    entries.push(Entry::Output {
                        call: call as u64,
                        blocks,
                    });
                    if model.tools.is_empty() {
                        entries.push(Entry::Close { outcome: COMPLETED });
                        if run.is(WriteSetMutation::Writer(Mutation::ReplyBeforeGate)) {
                            world.reply(turn.id, self.head.last + 1);
                        }
                        let seq = self.gate(run, store, world, Kind::Reply, entries)?;
                        TurnGate::Replied { seq }
                    } else if external(model)
                        && run.is(WriteSetMutation::Writer(Mutation::EffectBeforeGate))
                    {
                        let seq = self.head.last + 1;
                        self.execute(run, store, world, model, call, seq, &mut entries)?;
                        self.gate(run, store, world, Kind::Effect, entries)?;
                        TurnGate::Pending {
                            call: call + 1,
                            entries: Vec::new(),
                        }
                    } else if external(model)
                        || run.is(WriteSetMutation::Writer(Mutation::ExtraGatePerReadBatch))
                    {
                        let seq = self.gate(run, store, world, Kind::Effect, entries)?;
                        TurnGate::Gated { seq, call }
                    } else {
                        let (_, first) = self::blocks(model);
                        for (at, tool) in model.tools.iter().enumerate() {
                            entries.push(Entry::Result {
                                call: call as u64,
                                block: (first + at) as u64,
                                status: Status::Ok,
                                content: record::settle(
                                    run,
                                    &self.live,
                                    render::content(
                                        &mut world.workspace,
                                        tool,
                                        tool.output.clone(),
                                    ),
                                    &mut self.chunks,
                                ),
                            });
                        }
                        TurnGate::Pending {
                            call: call + 1,
                            entries,
                        }
                    }
                }
                TurnGate::Gated { seq, call } => TurnGate::Executing {
                    seq,
                    call,
                    results: Vec::new(),
                },
                TurnGate::Executing {
                    seq,
                    call,
                    mut results,
                } => {
                    self.execute(
                        run,
                        store,
                        world,
                        &turn.calls[call],
                        call,
                        seq,
                        &mut results,
                    )?;
                    TurnGate::Pending {
                        call: call + 1,
                        entries: results,
                    }
                }
                TurnGate::Reconciling {
                    epoch,
                    seq,
                    call,
                    unresolved,
                } => {
                    let entries =
                        self.reconcile(run, world, turn, epoch, seq, call, &unresolved)?;
                    TurnGate::Pending {
                        call: call + 1,
                        entries,
                    }
                }
                TurnGate::Replied { seq } => {
                    if !run.is(WriteSetMutation::Writer(Mutation::ReplyBeforeGate)) {
                        world.reply(turn.id, seq);
                    }
                    TurnGate::Closed
                }
                TurnGate::Closed => {
                    run.meter.turns.push(TurnMeter {
                        turn: number,
                        batches,
                        crashed: !fresh || world.touched.contains(&number),
                    });
                    return Ok(());
                }
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile(
        &mut self,
        run: &mut Run,
        world: &mut World,
        turn: &Turn,
        epoch: u64,
        seq: u64,
        call: usize,
        unresolved: &[usize],
    ) -> Result<Vec<Entry>, Stop> {
        let mut entries = Vec::new();
        let Some(model) = turn.calls.get(call) else {
            return Ok(entries);
        };
        let (_, first) = blocks(model);
        let number = self.live.next_turn();
        for &block in unresolved {
            let Some(tool) = block.checked_sub(first).and_then(|at| model.tools.get(at)) else {
                continue;
            };
            let result = if tool.effect == Effect::External {
                let key = key(run, epoch, number, seq, block);
                let recovery = if run.is(WriteSetMutation::Writer(Mutation::RedispatchOnResume)) {
                    Recovery::NotDispatched
                } else {
                    world.recover(run, &key)
                };
                match recovery {
                    Recovery::Recovered(bytes) => Some((Status::Ok, bytes)),
                    Recovery::NotDispatched => {
                        let Ok(output) =
                            world.dispatch(run, key, seq, &tool.id, &tool.output, tool.receipt)
                        else {
                            run.cover("crash_in_reconcile");
                            return Err(Stop::Crashed);
                        };
                        self.dispatched = true;
                        world.workspace.edit(tool);
                        Some((Status::Ok, output))
                    }
                    Recovery::Unknown => (!run
                        .is(WriteSetMutation::Writer(Mutation::UnknownNotSurfaced)))
                    .then(|| (Status::Unknown, UNKNOWN_OUTCOME.to_vec())),
                }
            } else {
                run.cover("resume_rerun_read");
                Some((Status::Ok, tool.output.clone()))
            };
            if let Some((status, bytes)) = result {
                entries.push(Entry::Result {
                    call: call as u64,
                    block: block as u64,
                    status,
                    content: record::place(run, &self.live, bytes, &mut self.chunks),
                });
            }
        }
        Ok(entries)
    }
}

fn ledger(run: &mut Run, world: &mut World, seq: u64, entries: &[Entry]) {
    for entry in entries {
        let Entry::Input { class, id, .. } = entry else {
            continue;
        };
        if *class == InputClass::Harness {
            continue;
        }
        run.checked(Invariant::D2);
        if let Some(first) = world.durable.get(id) {
            run.fail(
                Invariant::D2,
                format!("client input written twice, at seq {first} and seq {seq}"),
            );
            continue;
        }
        world.durable.insert(*id, seq);
    }
}

fn owed(run: &mut Run, world: &mut World, live: &Live, head: Head) {
    let at = |seq: u64| {
        live.entries
            .iter()
            .filter(move |(at, _)| *at == seq)
            .map(|(_, entry)| entry)
    };
    for owed in std::mem::take(&mut world.owed) {
        run.checked(Invariant::D1);
        let (held, what) = match &owed {
            Owed::Ack(id) => (
                live.entries.iter().any(|(_, entry)| match entry {
                    Entry::Input { id: at, .. } => at == id,
                    Entry::Seen { ids, .. } => ids.contains(id),
                    _ => false,
                }),
                "an acknowledged input".to_owned(),
            ),
            Owed::Reply { seq, .. } => (
                *seq <= head.last && at(*seq).any(|entry| matches!(entry, Entry::Close { .. })),
                format!("the reply the user saw at seq {seq}"),
            ),
            Owed::Effect { seq, tool } => (
                *seq <= head.last
                    && at(*seq).any(|entry| match entry {
                        Entry::Output { blocks, .. } => blocks
                            .iter()
                            .any(|block| matches!(block, Block::ToolUse { id, .. } if id == tool)),
                        _ => false,
                    }),
                format!("an executed external effect gated at seq {seq}"),
            ),
        };
        if !held {
            run.fail(
                Invariant::D1,
                format!(
                    "{what} is not in the durable log after a crash (head {})",
                    head.last
                ),
            );
        }
    }
}

fn settle(run: &mut Run, store: &dyn Store, world: &mut World) {
    let mut fork = store.fork();
    fork.crash();
    match resume::resume(fork.as_mut(), run) {
        Ok(resumed) => owed(run, world, &resumed.live, resumed.head),
        Err(_) => run.fail(
            Invariant::D1,
            "a resume read crashed with no fault armed".to_owned(),
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opened {
    Claim,
    Live,
}

fn open(run: &mut Run, store: &mut dyn Store, world: &mut World) -> Result<Writer, Opened> {
    if world.due(store) {
        return Err(Opened::Claim);
    }
    let head = store.claim().map_err(|_| Opened::Claim)?;
    if world.due(store) {
        return Err(Opened::Live);
    }
    let mut resumed = resume::resume(store, run).map_err(|_| Opened::Live)?;
    disk::bodies(store, &mut resumed.live).map_err(|_| Opened::Live)?;
    run.count("resume_torn", resumed.torn);
    Ok(Writer::new(
        Head {
            epoch: head.epoch,
            ..resumed.head
        },
        resumed.live,
    ))
}

fn externals(turn: &Turn) -> u64 {
    turn.calls
        .iter()
        .flat_map(|call| &call.tools)
        .filter(|tool| tool.effect == Effect::External)
        .count() as u64
}

fn arm(run: &mut Run, store: &mut dyn Store, world: &mut World, turn: &Turn, compacts: bool) {
    let tools = externals(turn);
    if tools > 0 && run.rng.chance(DISPATCH_CRASH_PPM) {
        world.armed = Some(run.rng.range(1, tools));
        return;
    }
    let ops = store.meter().ops;
    world.crash = Some(ops + run.rng.range(1, gates(turn, compacts)));
}

fn gates(turn: &Turn, compacts: bool) -> u64 {
    turn.calls.iter().filter(|call| external(call)).count() as u64
        + REPLY_OPS
        + u64::from(compacts)
}

fn restart(
    run: &mut Run,
    store: &mut dyn Store,
    world: &mut World,
    workload: &Workload,
    mut stop: Stop,
) -> Option<Writer> {
    loop {
        if stop == Stop::Crashed {
            store.crash();
        }
        world.armed = None;
        world.lost = None;
        world.crash = None;
        run.count("restarts", 1);
        if run.rng.chance(RESTART_CRASH_PPM) {
            let ops = store.meter().ops;
            world.crash = Some(ops + run.rng.range(1, RESTART_OPS));
        } else if run.rng.chance(RESTART_CRASH_PPM) {
            world.armed = Some(1);
        }
        let mut writer = match open(run, store, world) {
            Ok(writer) => writer,
            Err(at) => {
                run.cover(match at {
                    Opened::Claim => "crash_in_claim",
                    Opened::Live => "crash_in_resume",
                });
                stop = Stop::Crashed;
                continue;
            }
        };
        world.crash = None;
        store::takeover(
            run,
            store,
            &mut writer.epoch,
            &mut writer.head,
            workload.turns.len() as u64,
        );
        owed(run, world, &writer.live, writer.head);
        let last = writer.head.last;
        world.durable.retain(|_, seq| *seq <= last);
        match writer.resume_turn(run, store, world, workload) {
            Ok(()) => return Some(writer),
            Err(Stop::Crashed) => {
                world.touched.insert(writer.live.next_turn());
                stop = Stop::Crashed;
            }
            Err(Stop::Fenced) => {
                run.fail(
                    Invariant::D1,
                    "a restarted writer was fenced with no other writer".to_owned(),
                );
                return None;
            }
        }
    }
}

pub fn drive(run: &mut Run, workload: &Workload) {
    let mut store = store::open(run.shape, run.args.mutation, run.seed);
    let mut world = World::default();
    let Ok(mut writer) = open(run, store.as_mut(), &mut world) else {
        run.fail(
            Invariant::D1,
            "the first claim crashed with no fault armed".to_owned(),
        );
        store::audit(run, store.as_mut());
        return;
    };
    store::takeover(
        run,
        store.as_mut(),
        &mut writer.epoch,
        &mut writer.head,
        workload.turns.len() as u64,
    );
    let crashes = run.rng.range(CRASHES.0, CRASHES.1);
    let mut plan: Vec<usize> = (0..crashes)
        .map(|_| run.rng.pick(workload.sends.len()))
        .collect();
    let effects: Vec<usize> = (0..workload.sends.len())
        .filter(|&send| externals(&workload.turns[workload.sends[send]]) > 0)
        .collect();
    let mut losing = Rng::derive(run.seed, LOSS_LABEL);
    let mut losses: Vec<usize> = if effects.is_empty() {
        Vec::new()
    } else {
        (0..losing.range(LOSSES.0, LOSSES.1))
            .map(|_| effects[losing.pick(effects.len())])
            .collect()
    };
    let mut faulting = Rng::derive(run.seed, FAULT_LABEL);
    let mut faults: Vec<usize> = (0..faulting.range(STORE_FAULTS.0, STORE_FAULTS.1))
        .map(|_| faulting.pick(workload.sends.len()))
        .collect();
    let mut at = 0;
    let mut fenced = false;
    while let Some(&index) = workload.sends.get(at) {
        let turn = &workload.turns[index];
        let compacts = writer.live.plain > workload.compact_at;
        if let Some(planned) = plan.iter().position(|&send| send == at) {
            plan.swap_remove(planned);
            arm(run, store.as_mut(), &mut world, turn, compacts);
        }
        if let Some(planned) = faults.iter().position(|&send| send == at) {
            faults.swap_remove(planned);
            let ops = store.meter().ops + faulting.range(1, gates(turn, compacts));
            store.fault(ops, store::Fault::uncertain(&mut faulting));
        }
        if let Some(planned) = losses.iter().position(|&send| send == at) {
            losses.swap_remove(planned);
            world.lost = Some(losing.range(1, externals(turn)));
        }
        let ops = store.meter().ops;
        let stop = match writer.input(run, store.as_mut(), &mut world, workload, turn) {
            Ok(()) => {
                if store.meter().ops > ops {
                    world.crash = None;
                    world.armed = None;
                    world.lost = None;
                }
                fenced = false;
                at += 1;
                continue;
            }
            Err(stop) => stop,
        };
        world.touched.insert(writer.live.next_turn());
        if stop == Stop::Fenced {
            if fenced {
                run.fail(
                    Invariant::D1,
                    "the writer was fenced twice with no progress".to_owned(),
                );
                store::audit(run, store.as_mut());
                return;
            }
            fenced = true;
        }
        let Some(next) = restart(run, store.as_mut(), &mut world, workload, stop) else {
            store::audit(run, store.as_mut());
            return;
        };
        writer = next;
        if world.acked.contains(&turn.id) {
            at += 1;
        }
    }
    settle(run, store.as_ref(), &mut world);
    run.count("replies", world.replied.len() as u64);
    run.count("acks", world.acked.len() as u64);
    run.count("effects", world.effects.values().sum());
    run.meter.store = store.meter();
    store::audit(run, store.as_mut());
}

pub fn judge(run: &mut Run) {
    let mut gates: BTreeMap<u64, u64> = BTreeMap::new();
    for gate in run.meter.gates.iter().filter(|gate| !gate.compaction) {
        *gates.entry(gate.turn).or_default() += 1;
    }
    let turns = std::mem::take(&mut run.meter.turns);
    for turn in turns.iter().filter(|turn| !turn.crashed) {
        let gates = gates.get(&turn.turn).copied().unwrap_or_default();
        run.checked(Invariant::D7);
        if gates != turn.batches + 1 {
            run.fail(
                Invariant::D7,
                format!(
                    "crash-free turn {} wrote {gates} gates for {} side-effecting batches",
                    turn.turn, turn.batches
                ),
            );
        }
    }
    run.meter.turns = turns;
}
