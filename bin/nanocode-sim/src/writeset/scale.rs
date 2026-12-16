use std::collections::BTreeMap;

use crate::rng::{FNV_OFFSET, fnv};

use super::{
    Invariant, Run, WriteSetMutation,
    meter::{self, GateMeter},
    record::{Content, Entry, Gate, ID_BYTES, Kind},
    store::{Head, Shape},
    workload::Turn,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    HeadHoldsRefList,
    CompactionNeverRolls,
}

pub const ALL: [Mutation; 2] = [Mutation::HeadHoldsRefList, Mutation::CompactionNeverRolls];

pub const COVERAGE: &[&str] = &[
    "scale_200",
    "scale_800",
    "scale_1600",
    "scale_6400",
    "span_judged",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::HeadHoldsRefList => "head_holds_ref_list",
            Self::CompactionNeverRolls => "compaction_never_rolls",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::HeadHoldsRefList | Self::CompactionNeverRolls => Invariant::D8,
        }
    }
}

const TURNS: (u64, u64) = (8, 48);
const SCALE_EVERY: u64 = 8;
const SCALES: [(u64, &str); 4] = [
    (200, "scale_200"),
    (800, "scale_800"),
    (1_600, "scale_1600"),
    (6_400, "scale_6400"),
];
const HISTORY_VARINTS: u64 = 2;
const VARINT_BITS: u32 = 7;
const WORD: usize = 8;
const STEER_BYTE: usize = ID_BYTES - 1;
const STEER_MARK: u8 = 0x80;

fn picked(run: &Run) -> Option<(u64, &'static str)> {
    if run.args.scale.is_some() || run.seed % SCALE_EVERY != 0 {
        return None;
    }
    let at = usize::try_from(run.seed / SCALE_EVERY).expect("a seed index fits") % SCALES.len();
    Some(SCALES[at])
}

fn shaped_run(run: &Run) -> bool {
    run.args.scale.is_some() || picked(run).is_some()
}

pub fn turns(run: &mut Run) -> u64 {
    if let Some((turns, point)) = picked(run) {
        run.cover(point);
        return turns;
    }
    match run.args.scale {
        Some(turns) => turns,
        None => run.rng.range(TURNS.0, TURNS.1),
    }
}

pub fn shaped(run: &Run, mut turns: Vec<Turn>) -> Vec<Turn> {
    if !shaped_run(run) {
        return turns;
    }
    let Some(shape) = turns.first().cloned() else {
        return turns;
    };
    for turn in &mut turns {
        let id = turn.id;
        *turn = Turn {
            id,
            ..shape.clone()
        };
        for (at, call) in turn.calls.iter_mut().enumerate() {
            if let Some((steer, _)) = &mut call.steer {
                *steer = id;
                steer[STEER_BYTE] ^= STEER_MARK | u8::try_from(at).expect("a few calls per turn");
            }
        }
    }
    turns
}

pub fn rolls(run: &Run, kind: Kind) -> bool {
    kind == Kind::Compaction && !run.is(WriteSetMutation::Scale(Mutation::CompactionNeverRolls))
}

pub fn head_row(mutation: WriteSetMutation, mut row: Vec<u8>, head: Head) -> Vec<u8> {
    if mutation == WriteSetMutation::Scale(Mutation::HeadHoldsRefList) {
        row.extend((head.root..=head.last).flat_map(u64::to_le_bytes));
    }
    debug_assert!(row.len() % WORD == 0);
    row
}

fn content_shape(content: &Content, words: &mut Vec<u64>) {
    match content {
        Content::Inline(bytes) => words.extend([0, bytes.len() as u64]),
        Content::Chunks { refs, .. } => {
            words.push(1);
            words.extend(refs.iter().map(|(_, len)| *len));
        }
        Content::Same { .. } => words.push(2),
        Content::Workspace { path, len, .. } => words.extend([3, path.len() as u64, *len]),
    }
}

pub fn shape(gate: &Gate, chunks: usize) -> u64 {
    let mut words = vec![
        u64::from(gate.kind == Kind::Compaction),
        u64::from(gate.kind == Kind::Reply),
        chunks as u64,
    ];
    for entry in &gate.entries {
        words.push(entry.payload() as u64);
        match entry {
            Entry::Input { content, .. } | Entry::Summary { content } => {
                words.push(0);
                content_shape(content, &mut words);
            }
            Entry::Result { content, .. } => {
                words.push(1);
                content_shape(content, &mut words);
            }
            Entry::Output { blocks, .. } => words.extend([2, blocks.len() as u64]),
            Entry::Template { .. } => words.push(3),
            Entry::Value { .. } => words.push(4),
            Entry::Seen { ids, .. } => words.extend([5, ids.len() as u64]),
            Entry::Close { .. } => words.push(6),
            Entry::Derivable { .. } => words.push(7),
        }
    }
    fnv(
        FNV_OFFSET,
        &words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>(),
    )
}

const fn varint_len(value: u64) -> u64 {
    let bits = u64::BITS - value.leading_zeros();
    if bits == 0 {
        1
    } else {
        bits.div_ceil(VARINT_BITS) as u64
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TurnWrites {
    turn: u64,
    gates: u64,
    compactions: u64,
    entries: u64,
    must: u64,
    written: u64,
    rows: u64,
    refs: u64,
    first_seq: u64,
    last_seq: u64,
    shape: u64,
}

impl TurnWrites {
    const fn envelope(&self) -> u64 {
        self.written.saturating_sub(self.must + self.refs)
    }
}

fn per_turn(gates: &[GateMeter]) -> Vec<TurnWrites> {
    let mut turns: Vec<TurnWrites> = Vec::new();
    for gate in gates {
        let at = match turns.last() {
            Some(last) if last.turn == gate.turn => turns.len() - 1,
            _ => {
                turns.push(TurnWrites {
                    turn: gate.turn,
                    first_seq: gate.seq,
                    shape: FNV_OFFSET,
                    ..TurnWrites::default()
                });
                turns.len() - 1
            }
        };
        let turn = &mut turns[at];
        turn.gates += 1;
        turn.compactions += u64::from(gate.compaction);
        turn.entries += gate.entries;
        turn.must += gate.must;
        turn.written += gate.written();
        turn.rows += gate.rows;
        turn.refs += gate.refs;
        turn.last_seq = turn.last_seq.max(gate.seq);
        turn.shape = fnv(turn.shape, &gate.shape.to_le_bytes());
    }
    turns
}

fn writes(run: &mut Run) {
    if !shaped_run(run)
        || run.shape == Shape::DoShard
        || nanocode_gatelog::formats::gate_deltas_written()
    {
        return;
    }
    let crashed = meter::restarted(&run.meter);
    let turns = per_turn(&run.meter.gates);
    let mut references: BTreeMap<(u64, u64), TurnWrites> = BTreeMap::new();
    let mut wrong = None;
    let mut compared = 0;
    for turn in turns.iter().skip(1) {
        if crashed.contains(&turn.turn) {
            continue;
        }
        let Some(reference) = references.get(&(turn.shape, turn.must)) else {
            references.insert((turn.shape, turn.must), *turn);
            continue;
        };
        compared += 1;
        let growth = varint_len(turn.last_seq) - varint_len(reference.first_seq)
            + varint_len(turn.turn)
            - varint_len(reference.turn);
        let tolerance = (turn.gates * HISTORY_VARINTS + turn.entries) * growth.max(1);
        let rows_growth = turn.rows.saturating_sub(reference.rows);
        let same = turn.gates == reference.gates
            && turn.entries == reference.entries
            && rows_growth <= turn.gates
            && turn.envelope() <= reference.envelope() + tolerance;
        if !same && wrong.is_none() {
            wrong = Some(format!(
                "turn {} of one repeated shape wrote {} B in {} gates, {} rows, {} B envelope; turn {} wrote {} B in {} gates, {} rows, {} B envelope (tolerance {tolerance} B)",
                turn.turn,
                turn.written,
                turn.gates,
                turn.rows,
                turn.envelope(),
                reference.turn,
                reference.written,
                reference.gates,
                reference.rows,
                reference.envelope(),
            ));
        }
    }
    if compared > 0 {
        run.cover("scale_compared");
    }
    for _ in 0..compared {
        run.checked(Invariant::D8);
    }
    if let Some(message) = wrong {
        run.fail(Invariant::D8, message);
    }
    let count = turns.len().max(1) as u64;
    let written: u64 = turns.iter().map(|turn| turn.written).sum();
    let gates: u64 = turns.iter().map(|turn| turn.gates).sum();
    let rows: u64 = turns.iter().map(|turn| turn.rows).sum();
    run.count("scale_turns", turns.len() as u64);
    run.count("scale_bytes_per_turn", written / count);
    run.count("scale_gates_per_turn_x100", gates * 100 / count);
    run.count("scale_rows_per_turn_x100", rows * 100 / count);
    run.count("scale_wal_bytes_per_turn", run.meter.store.wal / count);
}

fn span(run: &mut Run) {
    let mut ends: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    let mut total = 0;
    let mut interval = 0;
    let mut widest = 0;
    let mut compactions = 0;
    let mut widest_span = 0;
    let mut wrong = None;
    let mut judged = 0;
    for gate in run.meter.gates.iter().filter(|gate| gate.durable) {
        let before = total;
        total += gate.written();
        ends.insert(gate.seq, (before, total));
        if gate.compaction {
            compactions += 1;
            interval = 0;
        }
        interval += gate.written();
        widest = widest.max(interval);
        let from = ends
            .range(gate.root.max(1)..)
            .next()
            .map_or(before, |(_, (start, _))| *start);
        let live = total - from;
        widest_span = widest_span.max(live);
        if compactions < 2 {
            continue;
        }
        judged += 1;
        if live > widest && wrong.is_none() {
            wrong = Some(format!(
                "after gate {} the live span from root {} is {live} B, wider than the widest compaction interval {widest} B",
                gate.seq, gate.root
            ));
        }
    }
    if judged > 0 {
        run.cover("span_judged");
        run.checked(Invariant::D8);
    }
    if let Some(message) = wrong {
        run.fail(Invariant::D8, message);
    }
    run.count("live_span_max", widest_span);
}

pub fn judge(run: &mut Run) {
    let turns = run.meter.gates.last().map_or(0, |gate| gate.turn + 1);
    run.count("turns", turns);
    writes(run);
    span(run);
}
