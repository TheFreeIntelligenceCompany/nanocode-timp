use std::collections::BTreeSet;

use super::{
    Invariant, Run, WriteSetMutation,
    disk::{Disk, Key},
    record,
    record::{
        Block, CHUNK_ENVELOPE, Content, Entry, GATE_ENVELOPE_MAX, Gate,
        HASH_BYTES, Kind,
    },
    resume::Live,
    store::{Chunk, Head, StoreMeter},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    WritesIntent,
    WritesEvent,
    WritesRequest,
    WritesSnapshot,
    RewritesTail,
    RecoveryRewritesTail,
}

pub const ALL: [Mutation; 6] = [
    Mutation::WritesIntent,
    Mutation::WritesEvent,
    Mutation::WritesRequest,
    Mutation::WritesSnapshot,
    Mutation::RewritesTail,
    Mutation::RecoveryRewritesTail,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::WritesIntent => "writes_intent",
            Self::WritesEvent => "writes_event",
            Self::WritesRequest => "writes_request",
            Self::WritesSnapshot => "writes_snapshot",
            Self::RewritesTail => "rewrites_tail",
            Self::RecoveryRewritesTail => "recovery_rewrites_tail",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::WritesIntent
            | Self::WritesEvent
            | Self::WritesRequest
            | Self::WritesSnapshot
            | Self::RewritesTail
            | Self::RecoveryRewritesTail => Invariant::D6,
        }
    }
}

pub const COVERAGE: &[&str] = &["recovery_bounded"];

const INTENT: u8 = 1;
const EVENT: u8 = 2;
const REQUEST: u8 = 3;
const SNAPSHOT: u8 = 4;

#[derive(Clone, Debug, Default)]
pub struct GateMeter {
    pub turn: u64,
    pub reply: bool,
    pub compaction: bool,
    pub plain: u64,
    pub put: u64,
    pub rows: u64,
    pub seq: u64,
    pub root: u64,
    pub durable: bool,
    pub epoch: u64,
    pub refs: u64,
    pub must: u64,
    pub entries: u64,
    pub derivable: u64,
    pub allowance: u64,
    pub shape: u64,
}

impl GateMeter {
    pub fn written(&self) -> u64 {
        self.put.max(self.plain)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TurnMeter {
    pub turn: u64,
    pub batches: u64,
    pub crashed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ResumeMeter {
    pub read: u64,
    pub live: u64,
    pub envelope: u64,
    pub peak: u64,
    pub bound: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Meter {
    pub gates: Vec<GateMeter>,
    pub turns: Vec<TurnMeter>,
    pub resumes: Vec<ResumeMeter>,
    pub store: StoreMeter,
    seen: StoreMeter,
}

impl Meter {
    pub fn gate(&mut self, gate: &Gate, plain: usize, chunks: usize) {
        self.gates.push(GateMeter {
            turn: gate.turn,
            reply: gate.kind == Kind::Reply,
            compaction: gate.kind == Kind::Compaction,
            plain: plain as u64,
            seq: gate.seq,
            must: gate
                .entries
                .iter()
                .filter(|entry| !entry.derivable())
                .map(|entry| entry.payload() as u64)
                .sum(),
            entries: gate.entries.len() as u64,
            refs: gate.entries.iter().map(references).sum::<usize>() as u64,
            derivable: gate
                .entries
                .iter()
                .filter(|entry| entry.derivable())
                .count() as u64,
            allowance: (GATE_ENVELOPE_MAX
                + gate.entries.iter().map(Entry::envelope).sum::<usize>()
                + CHUNK_ENVELOPE * chunks
                + gate.entries.iter().map(references).sum::<usize>()) as u64,
            shape: super::scale::shape(gate, chunks),
            ..GateMeter::default()
        });
    }

    pub fn chunked(&mut self, chunks: &[Chunk]) {
        if let Some(gate) = self.gates.last_mut() {
            gate.must += chunks
                .iter()
                .map(|chunk| chunk.body.len() as u64)
                .sum::<u64>();
        }
    }

    pub fn attempted(&mut self, store: StoreMeter) {
        if let Some(gate) = self.gates.last_mut() {
            gate.put += store.put - self.seen.put - (store.claimed - self.seen.claimed);
            gate.rows += store.rows - self.seen.rows;
        }
        self.seen = store;
    }

    pub fn stored(&mut self, store: StoreMeter, head: Head) {
        if let Some(gate) = self.gates.last_mut() {
            gate.put += store.put - self.seen.put - (store.claimed - self.seen.claimed);
            gate.rows += store.rows - self.seen.rows;
            gate.seq = head.last;
            gate.root = head.root;
            gate.durable = true;
            gate.epoch = head.epoch;
        }
        self.seen = store;
    }
}

const VARINT: usize = CHUNK_ENVELOPE - HASH_BYTES;

fn references(entry: &Entry) -> usize {
    let content = match entry {
        Entry::Input { content, .. }
        | Entry::Result { content, .. }
        | Entry::Summary { content } => content,
        _ => return 0,
    };
    match content {
        Content::Inline(_) => 0,
        Content::Chunks { refs, .. } => VARINT + refs.len() * CHUNK_ENVELOPE,
        Content::Same { .. } => 2 * VARINT,
        Content::Workspace { path, .. } => 2 * HASH_BYTES + path.len() + 2 * VARINT,
    }
}

fn intents(gate: &Gate) -> Vec<u8> {
    gate.entries
        .iter()
        .flat_map(|entry| match entry {
            Entry::Output { blocks, .. } => blocks.iter().collect(),
            _ => Vec::new(),
        })
        .flat_map(|block| match block {
            Block::ToolUse { id, input, .. } => [id.as_slice(), input].concat(),
            _ => Vec::new(),
        })
        .collect()
}

fn event(gate: &Gate) -> Vec<u8> {
    [
        gate.turn,
        gate.seq,
        u64::from(gate.kind == Kind::Reply),
        gate.entries.len() as u64,
    ]
    .iter()
    .flat_map(|word| word.to_le_bytes())
    .collect()
}

fn image(live: &Live) -> Vec<u8> {
    let gate = Gate {
        kind: Kind::Reply,
        epoch: 0,
        seq: live.last,
        turn: live.turn,
        entries: live
            .entries
            .iter()
            .map(|(_, entry)| entry.clone())
            .collect(),
    };
    record::encode(&gate, 0)
}

pub fn derive(run: &Run, mut gate: Gate, live: &Live) -> Gate {
    let WriteSetMutation::Meter(mutation) = run.args.mutation else {
        return gate;
    };
    let outputs = gate
        .entries
        .iter()
        .any(|entry| matches!(entry, Entry::Output { .. }));
    let derived = match mutation {
        Mutation::WritesIntent => {
            Some((INTENT, intents(&gate))).filter(|(_, bytes)| !bytes.is_empty())
        }
        Mutation::WritesEvent => Some((EVENT, event(&gate))),
        Mutation::WritesRequest => outputs.then(|| (REQUEST, image(live))),
        Mutation::WritesSnapshot => (gate.kind == Kind::Reply).then(|| (SNAPSHOT, image(live))),
        Mutation::RewritesTail | Mutation::RecoveryRewritesTail => None,
    };
    if let Some((class, bytes)) = derived {
        gate.entries.push(Entry::Derivable { class, bytes });
    }
    gate
}

pub fn rewrite_tail(mutation: WriteSetMutation, disk: &mut Disk, table: u8, seq: u64) {
    if mutation != WriteSetMutation::Meter(Mutation::RewritesTail) {
        return;
    }
    let tail = Key {
        table,
        a: seq.saturating_sub(1),
        b: 0,
    };
    if let Some(row) = disk.get(&tail).map(<[u8]>::to_vec) {
        disk.put(tail, row);
    }
}

pub fn rewrite_on_claim(mutation: WriteSetMutation, disk: &mut Disk, table: u8, last: u64) {
    if mutation != WriteSetMutation::Meter(Mutation::RecoveryRewritesTail) || last == 0 {
        return;
    }
    let tail = Key {
        table,
        a: last,
        b: 0,
    };
    if let Some(row) = disk.get(&tail).map(<[u8]>::to_vec) {
        disk.put(tail, row);
        disk.sync();
    }
}

pub fn restarted(meter: &Meter) -> BTreeSet<u64> {
    let mut turns: BTreeSet<u64> = meter
        .turns
        .iter()
        .filter(|turn| turn.crashed)
        .map(|turn| turn.turn)
        .collect();
    let mut epoch = None;
    for gate in meter.gates.iter().filter(|gate| gate.durable) {
        if epoch.is_some_and(|epoch| epoch != gate.epoch) {
            turns.insert(gate.turn);
        }
        epoch = Some(gate.epoch);
    }
    turns
}

fn d6(run: &mut Run) {
    let crashed = restarted(&run.meter);
    let mut turns: Vec<(u64, u64, u64, u64)> = Vec::new();
    for gate in &run.meter.gates {
        match turns.last_mut() {
            Some((turn, written, budget, derivable)) if *turn == gate.turn => {
                *written += gate.written();
                *budget += gate.must + gate.allowance;
                *derivable += gate.derivable;
            }
            _ => turns.push((
                gate.turn,
                gate.written(),
                gate.must + gate.allowance,
                gate.derivable,
            )),
        }
    }
    for (turn, written, budget, derivable) in turns {
        if crashed.contains(&turn) {
            run.cover("recovery_bounded");
        }
        run.checked(Invariant::D6);
        if derivable > 0 {
            run.fail(
                Invariant::D6,
                format!("turn {turn} wrote {derivable} derivable entries"),
            );
        } else if written > budget {
            run.fail(
                Invariant::D6,
                format!(
                    "turn {turn}{} wrote {written} plain bytes over its must plus envelope budget {budget}",
                    if crashed.contains(&turn) { " (recovered)" } else { "" }
                ),
            );
        }
    }
}

pub fn judge(run: &mut Run) {
    super::writer::judge(run);
    super::resume::judge(run);
    d6(run);
    let gates = run.meter.gates.len() as u64;
    let plain = run.meter.gates.iter().map(|gate| gate.plain).sum();
    let put: u64 = run.meter.gates.iter().map(GateMeter::written).sum();
    let must: u64 = run.meter.gates.iter().map(|gate| gate.must).sum();
    let entries = run.meter.gates.iter().map(|gate| gate.entries).sum();
    let derivable = run.meter.gates.iter().map(|gate| gate.derivable).sum();
    let replies = run.meter.gates.iter().filter(|gate| gate.reply).count() as u64;
    let store = run.meter.store;
    run.count("gates", gates);
    run.count("reply_gates", replies);
    run.count("plain_bytes", plain);
    run.count("written_bytes", put);
    run.count("must_bytes", must);
    run.count("envelope_bytes", put.saturating_sub(must));
    run.count("entries", entries);
    run.count("derivable_entries", derivable);
    run.count("store_ops", store.ops);
    run.count("store_rows", store.rows);
    run.count("store_written", store.written);
    run.count("store_read", store.read);
    run.count("disk_bytes", store.disk);
    run.count("wal_bytes", store.wal);
    run.count("shard_rows", store.shard_rows);
    run.count("shard_agent_gates", store.agent_gates);
    let allowance = run.meter.gates.iter().map(|gate| gate.allowance).sum();
    run.count("envelope_allowance", allowance);
    let batches = run.meter.turns.iter().map(|turn| turn.batches).sum();
    let crashed = run.meter.turns.iter().filter(|turn| turn.crashed).count() as u64;
    let metered = run.meter.turns.last().map_or(0, |turn| turn.turn + 1);
    run.count("turn_batches", batches);
    run.count("turns_crashed", crashed);
    run.count("turns_metered", metered);
    for resume in run.meter.resumes.clone() {
        let over = resume.read.saturating_sub(resume.live + resume.envelope);
        let peak = resume.peak.saturating_sub(resume.bound);
        run.count("resume_read", resume.read);
        run.count("resume_read_over_live", over);
        run.count("resume_peak_over_bound", peak);
    }
}
