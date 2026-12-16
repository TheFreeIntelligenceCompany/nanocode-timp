use std::collections::BTreeMap;

use super::{
    Invariant, Run, WriteSetMutation,
    meter::ResumeMeter,
    record::{self, Entry, GATE_ENVELOPE_MAX, Gate, HASH_BYTES, Kind},
    render::Audit,
    store::{Crashed, Head, Store},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ResumeCollectsAll,
    ResumeReadsFromStart,
}

pub const ALL: [Mutation; 2] = [Mutation::ResumeCollectsAll, Mutation::ResumeReadsFromStart];

pub const COVERAGE: &[&str] = &[
    "resume_from_root",
    "resume_inline_spilled",
    "render_prefix_checked",
    "render_edit_compaction",
    "render_edit_cleared",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::ResumeCollectsAll => "resume_collects_all",
            Self::ResumeReadsFromStart => "resume_reads_from_start",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ResumeCollectsAll => Invariant::D9,
            Self::ResumeReadsFromStart => Invariant::D8,
        }
    }
}

const SEQ_BYTES: usize = 8;
const OFFSET_BYTES: usize = 8;
const KIND_BYTES: usize = 1;
const LEN_BYTES: usize = 8;
const FORM_BYTES: usize = 1;
pub const ENTRY_REF_BYTES: u64 =
    (SEQ_BYTES + OFFSET_BYTES + KIND_BYTES + LEN_BYTES + FORM_BYTES + HASH_BYTES) as u64;
const CDC_AVERAGE_CHUNK: u64 = 16 << 10;
pub const INLINE_BUDGET: u64 = CDC_AVERAGE_CHUNK;

#[derive(Clone, Debug, Default)]
pub struct Live {
    pub root: u64,
    pub last: u64,
    pub entries: Vec<(u64, Entry)>,
    pub turns: Vec<u64>,
    pub chunks: BTreeMap<[u8; HASH_BYTES], Vec<u8>>,
    pub plain: u64,
    pub turn: u64,
    pub closed: bool,
    pub epoch: u64,
    pub audit: Option<Box<Audit>>,
}

impl Live {
    pub fn apply(&mut self, seq: u64, gate: Gate) {
        if gate.kind == Kind::Compaction {
            self.entries.clear();
            self.turns.clear();
            self.chunks.clear();
            self.plain = 0;
            self.root = seq;
        }
        self.last = seq;
        self.turn = gate.turn;
        self.epoch = gate.epoch;
        self.closed = gate
            .entries
            .iter()
            .any(|entry| matches!(entry, Entry::Close { .. }));
        for entry in gate.entries {
            self.plain += entry.payload() as u64;
            self.entries.push((seq, entry));
            self.turns.push(gate.turn);
        }
    }

    pub fn next_turn(&self) -> u64 {
        self.turn + u64::from(self.closed)
    }

    fn index_bytes(&self) -> u64 {
        self.entries.len() as u64 * ENTRY_REF_BYTES + self.plain.min(INLINE_BUDGET)
    }
}

pub struct Resumed {
    pub head: Head,
    pub live: Live,
    pub torn: u64,
}

pub const fn sampled(seq: u64) -> bool {
    seq.is_power_of_two()
}

pub fn read_from(mutation: WriteSetMutation, root: u64) -> u64 {
    if mutation == WriteSetMutation::Resume(Mutation::ResumeReadsFromStart) {
        0
    } else {
        root
    }
}

pub fn resume(store: &mut dyn Store, run: &mut Run) -> Result<Resumed, Crashed> {
    let key = run.key;
    let collect = run.is(WriteSetMutation::Resume(Mutation::ResumeCollectsAll));
    let before = store.meter().read;
    let mut live = Live::default();
    let mut torn = 0;
    let mut read = Vec::new();
    let mut collected = Vec::new();
    let mut peak = 0;
    let mut unit = 0;
    let mut widest = 0;
    let head = store.live(&mut |seq, bytes| {
        let len = bytes.len() as u64;
        read.push((seq, len));
        unit = unit.max(len);
        if collect {
            collected.push((seq, bytes.to_vec()));
            return;
        }
        widest = widest.max(live.index_bytes());
        peak = peak.max(live.index_bytes() + len);
        match record::decode(bytes, key) {
            Some(gate) if gate.seq == seq && torn == 0 => live.apply(seq, gate),
            Some(_) | None => torn += 1,
        }
    })?;
    if collect {
        let held: u64 = collected.iter().map(|(_, bytes)| bytes.len() as u64).sum();
        for (seq, bytes) in &collected {
            match record::decode(bytes, key) {
                Some(gate) if gate.seq == *seq && torn == 0 => live.apply(*seq, gate),
                Some(_) | None => torn += 1,
            }
        }
        peak = peak.max(live.index_bytes() + held);
    }
    let index = live.index_bytes();
    let meter = ResumeMeter {
        read: store.meter().read - before,
        live: read
            .iter()
            .filter(|(seq, _)| (head.root..=head.last).contains(seq))
            .map(|(_, len)| len)
            .sum(),
        envelope: GATE_ENVELOPE_MAX as u64,
        peak: peak.max(index),
        bound: widest.max(index) + unit,
    };
    if head.root > 0 {
        run.cover("resume_from_root");
    }
    if live.plain > INLINE_BUDGET {
        run.cover("resume_inline_spilled");
    }
    run.meter.resumes.push(meter);
    Ok(Resumed { head, live, torn })
}

pub fn judge(run: &mut Run) {
    let resumes = run.meter.resumes.clone();
    for (at, resume) in resumes.iter().enumerate() {
        run.checked(Invariant::D8);
        if resume.read > resume.live + resume.envelope {
            run.fail(
                Invariant::D8,
                format!(
                    "resume {at} read {} bytes for a live context of {} bytes plus a {} byte envelope",
                    resume.read, resume.live, resume.envelope
                ),
            );
        }
        run.checked(Invariant::D9);
        if resume.peak > resume.bound {
            run.fail(
                Invariant::D9,
                format!(
                    "resume {at} held {} bytes resident, over the {} byte bound of one streamed unit plus the index",
                    resume.peak, resume.bound
                ),
            );
        }
    }
    run.count("resumes", resumes.len() as u64);
    run.count(
        "resume_read",
        resumes.iter().map(|resume| resume.read).sum(),
    );
    run.count(
        "resume_peak_max",
        resumes.iter().map(|resume| resume.peak).max().unwrap_or(0),
    );
}
