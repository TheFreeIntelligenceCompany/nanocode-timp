use std::collections::BTreeSet;

use crate::rng::Rng;

use super::{
    Invariant, WriteSetMutation,
    disk::{Disk, Key},
    meter,
    record::HASH_BYTES,
    resume,
    store::{Appended, Audit, Chunk, Crashed, Fault, Head, Ops, Request, Store, StoreMeter},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    DoTwoInstances,
    DoShardAcksBeforeFlush,
    DoShardRowPerGate,
    DoContentAfterGate,
}

pub const ALL: [Mutation; 4] = [
    Mutation::DoTwoInstances,
    Mutation::DoShardAcksBeforeFlush,
    Mutation::DoShardRowPerGate,
    Mutation::DoContentAfterGate,
];

pub const COVERAGE: &[&str] = &["shape_do", "do_overflow_page"];

pub const SHARD: &[&str] = &[
    "shape_do_shard",
    "shard_spilled",
    "shard_resume_packs",
    "shard_batched",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::DoTwoInstances => "do_two_instances",
            Self::DoShardAcksBeforeFlush => "do_shard_acks_before_flush",
            Self::DoShardRowPerGate => "do_shard_row_per_gate",
            Self::DoContentAfterGate => "do_content_after_gate",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::DoTwoInstances => Invariant::D4,
            Self::DoShardAcksBeforeFlush => Invariant::D1,
            Self::DoShardRowPerGate => Invariant::D8,
            Self::DoContentAfterGate => Invariant::D10,
        }
    }
}

const GATES: u8 = 0;
const META: u8 = 1;
const CONTENT: u8 = 2;
const ROOT_KEY: Key = Key {
    table: META,
    a: 0,
    b: 0,
};
const SQLITE_PAGE: u64 = 4096;
const SQLITE_WAL_FRAME_HEADER: u64 = 24;
const ROWID: u64 = 8;

pub const fn pages(row: u64) -> u64 {
    let pages = (ROWID + row).div_ceil(SQLITE_PAGE);
    if pages == 0 { 1 } else { pages }
}

pub const fn replicated(pages: u64) -> u64 {
    pages * (SQLITE_PAGE + SQLITE_WAL_FRAME_HEADER)
}

fn read_head(disk: &Disk, instance: u64) -> Head {
    let root = disk.get(&ROOT_KEY).map_or(0, |bytes| {
        u64::from_le_bytes(bytes.try_into().expect("a root is one word"))
    });
    let last = disk.table(GATES, 0).next_back().map_or(0, |(key, _)| key.a);
    Head {
        epoch: instance,
        last,
        root,
    }
}

pub struct DoStore {
    disk: Disk,
    ops: Ops,
    instance: u64,
    overflow: bool,
    mutation: WriteSetMutation,
}

fn land(
    disk: &mut Disk,
    instance: u64,
    overflow: &mut bool,
    mutation: WriteSetMutation,
    request: &Request,
    meter: &mut StoreMeter,
) -> Appended {
    let head = read_head(disk, instance);
    let single = request.epoch == instance || mutation == WriteSetMutation::Do(Mutation::DoTwoInstances);
    if !single || head.last + 1 != request.seq {
        return Appended::Fenced;
    }
    let late = mutation == WriteSetMutation::Do(Mutation::DoContentAfterGate);
    let gate = pages(request.gate.len() as u64);
    *overflow |= gate > 1;
    let mut dirty = gate;
    let row = Key {
        table: GATES,
        a: request.seq,
        b: 0,
    };
    if late {
        disk.put(row, request.gate.clone());
    }
    for (ord, chunk) in request.chunks.iter().enumerate() {
        let body = [chunk.hash.as_slice(), &chunk.body].concat();
        dirty += pages(body.len() as u64);
        disk.put(
            Key {
                table: CONTENT,
                a: request.seq,
                b: ord as u64,
            },
            body,
        );
    }
    if !late {
        disk.put(row, request.gate.clone());
    }
    meter::rewrite_tail(mutation, disk, GATES, request.seq);
    if request.root {
        dirty += pages(ROWID);
        disk.put(ROOT_KEY, request.seq.to_le_bytes().to_vec());
    }
    disk.sync();
    meter.rows += 1 + request.chunks.len() as u64 + u64::from(request.root);
    meter.wal += replicated(dirty);
    meter.written += (request.gate.len()
        + request
            .chunks
            .iter()
            .map(|chunk| HASH_BYTES + chunk.body.len())
            .sum::<usize>()) as u64;
    Appended::Durable
}

impl DoStore {
    pub const fn new(disk: Disk, mutation: WriteSetMutation) -> Self {
        Self {
            disk,
            ops: Ops::new(),
            instance: 0,
            overflow: false,
            mutation,
        }
    }
}

impl Store for DoStore {
    fn claim(&mut self) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.instance += 1;
        let head = read_head(&self.disk, self.instance);
        meter::rewrite_on_claim(self.mutation, &mut self.disk, GATES, head.last);
        self.ops.claimed(head);
        Ok(head)
    }

    fn append(
        &mut self,
        epoch: u64,
        seq: u64,
        root: bool,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed> {
        let request = Request {
            epoch,
            seq,
            root,
            base: None,
            gate: gate.to_vec(),
            chunks: chunks.to_vec(),
        };
        let (disk, instance, overflow, mutation) =
            (&mut self.disk, self.instance, &mut self.overflow, self.mutation);
        let appended = self.ops.append(request, &mut |request, meter| {
            land(disk, instance, overflow, mutation, request, meter)
        });
        if self.overflow {
            self.ops.cover("do_overflow_page");
        }
        appended
    }

    fn head(&mut self) -> Result<Option<Head>, Crashed> {
        self.ops.step()?;
        self.ops.resolve();
        Ok(Some(read_head(&self.disk, self.instance)))
    }

    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed> {
        self.ops.step()?;
        let head = read_head(&self.disk, self.instance);
        let from = resume::read_from(self.mutation, head.root);
        for (key, body) in self.disk.table(GATES, from) {
            self.ops.meter.read += body.len() as u64;
            sink(key.a, body);
        }
        Ok(head)
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed> {
        self.ops.step()?;
        let found = self
            .disk
            .table(CONTENT, 0)
            .find(|(_, body)| body.starts_with(hash))
            .map(|(_, body)| body[HASH_BYTES..].to_vec());
        Ok(found)
    }

    fn crash(&mut self) {
        self.disk.lose();
        self.ops.arm(None);
    }

    fn arm(&mut self, at: Option<u64>) {
        self.ops.arm(at);
    }

    fn fault(&mut self, at: u64, fault: Fault) {
        self.ops.fault(at, fault);
    }

    fn audit(&mut self) -> Audit {
        self.ops.take()
    }

    fn meter(&self) -> StoreMeter {
        StoreMeter {
            disk: self.disk.bytes(),
            put: self.disk.written,
            ..self.ops.meter
        }
    }

    fn disk(&mut self) -> &mut Disk {
        &mut self.disk
    }

    fn fork(&self) -> Box<dyn Store> {
        Box::new(Self {
            disk: self.disk.clone(),
            ops: self.ops.fork(),
            instance: self.instance,
            overflow: self.overflow,
            mutation: self.mutation,
        })
    }
}

const ROWS: u8 = 3;
const PACKS: u8 = 4;
const NO_ROW: u64 = u64::MAX;
const ROOT_FLAG: u8 = 1;
const AGENT: u64 = 1;
const MS_PER_S: u64 = 1_000;
const S_PER_DAY: u64 = 86_400;
const MIB: u64 = 1 << 20;
pub const FLUSH_WINDOW_MS: u64 = 50;
pub const GATE_INTERVAL_MS: u64 = 20 * MS_PER_S;
pub const SPILL_AGE_MS: u64 = S_PER_DAY * MS_PER_S;
pub const PACK_MIN: u64 = 4 * MIB;
pub const PACK_MAX: u64 = 8 * MIB;
const WORD: usize = 8;
const LEN: usize = 4;
const FRAME_HEADER: usize = 3 * WORD + 1 + LEN;
const WINDOWS: u64 = GATE_INTERVAL_MS / FLUSH_WINDOW_MS;
const AGENTS_PER_WINDOW_MAX: u64 = 2;
const SHARD_AGENTS: (u64, u64) = (1, AGENTS_PER_WINDOW_MAX * WINDOWS);
const SHARD_LABEL: &str = "write_set shard agents";

#[derive(Clone, Copy, Debug, Default)]
struct Shard {
    agents: u64,
    windows: u64,
    beside: u64,
}

impl Shard {
    fn new(seed: u64) -> Self {
        let mut rng = Rng::derive(seed, SHARD_LABEL);
        let agents = rng.range(SHARD_AGENTS.0, SHARD_AGENTS.1);
        let mut windows = BTreeSet::from([0]);
        let mut beside = 0;
        for _ in 1..agents {
            let window = rng.below(GATE_INTERVAL_MS) / FLUSH_WINDOW_MS;
            beside += u64::from(window == 0);
            windows.insert(window);
        }
        Self {
            agents,
            windows: windows.len() as u64,
            beside,
        }
    }

    const fn rows(self, mutation: WriteSetMutation) -> u64 {
        if matches!(mutation, WriteSetMutation::Do(Mutation::DoShardRowPerGate)) {
            self.agents
        } else {
            self.windows
        }
    }

    const fn bound(self) -> u64 {
        if self.agents < WINDOWS { self.agents } else { WINDOWS }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tip {
    row: u64,
    seq: u64,
}

struct Frame {
    agent: u64,
    prev: u64,
    root: bool,
    seq: u64,
    gate: Vec<u8>,
}

fn word(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + WORD].try_into().expect("a word is eight bytes"))
}

fn frames(row: &[u8]) -> Vec<Frame> {
    let mut frames = Vec::new();
    let mut at = WORD;
    while at + FRAME_HEADER <= row.len() {
        let len = u32::from_le_bytes(
            row[at + 3 * WORD + 1..at + FRAME_HEADER]
                .try_into()
                .expect("a length is four bytes"),
        ) as usize;
        if at + FRAME_HEADER + len > row.len() {
            break;
        }
        frames.push(Frame {
            agent: word(row, at),
            prev: word(row, at + WORD),
            root: row[at + 3 * WORD] & ROOT_FLAG != 0,
            seq: word(row, at + 2 * WORD),
            gate: row[at + FRAME_HEADER..at + FRAME_HEADER + len].to_vec(),
        });
        at += FRAME_HEADER + len;
    }
    frames
}

fn encode_row(time: u64, frame: &Frame) -> Vec<u8> {
    let mut row = time.to_le_bytes().to_vec();
    row.extend_from_slice(&frame.agent.to_le_bytes());
    row.extend_from_slice(&frame.prev.to_le_bytes());
    row.extend_from_slice(&frame.seq.to_le_bytes());
    row.push(if frame.root { ROOT_FLAG } else { 0 });
    row.extend_from_slice(&u32::try_from(frame.gate.len()).expect("a gate fits a frame").to_le_bytes());
    row.extend_from_slice(&frame.gate);
    row
}

fn row_of(disk: &Disk, row: u64) -> Option<(Vec<u8>, bool)> {
    if let Some(body) = disk.get(&Key { table: ROWS, a: row, b: 0 }).filter(|body| !body.is_empty()) {
        return Some((body.to_vec(), false));
    }
    let (_, pack) = disk.table(PACKS, 0).take_while(|(key, _)| key.a <= row).last()?;
    let mut at = 0;
    while at + WORD + LEN <= pack.len() {
        let id = word(pack, at);
        let len = u32::from_le_bytes(pack[at + WORD..at + WORD + LEN].try_into().expect("a length is four bytes")) as usize;
        let Some(body) = pack.get(at + WORD + LEN..at + WORD + LEN + len) else {
            break;
        };
        if id == row {
            return Some((body.to_vec(), true));
        }
        at += WORD + LEN + len;
    }
    None
}

fn tip_of(disk: &Disk) -> Option<Tip> {
    let own = |body: &[u8]| frames(body).into_iter().rfind(|frame| frame.agent == AGENT);
    for (key, body) in disk.table(ROWS, 0).rev() {
        if let Some(frame) = (!body.is_empty()).then(|| own(body)).flatten() {
            return Some(Tip { row: key.a, seq: frame.seq });
        }
    }
    let (_, pack) = disk.table(PACKS, 0).next_back()?;
    let mut found = None;
    let mut at = 0;
    while at + WORD + LEN <= pack.len() {
        let id = word(pack, at);
        let len = u32::from_le_bytes(pack[at + WORD..at + WORD + LEN].try_into().expect("a length is four bytes")) as usize;
        let Some(body) = pack.get(at + WORD + LEN..at + WORD + LEN + len) else {
            break;
        };
        if let Some(frame) = own(body) {
            found = Some(Tip { row: id, seq: frame.seq });
        }
        at += WORD + LEN + len;
    }
    found
}

pub struct DoShardStore {
    disk: Disk,
    ops: Ops,
    instance: u64,
    clock: u64,
    tip: Option<Tip>,
    shard: Shard,
    mutation: WriteSetMutation,
}

struct ShardState<'a> {
    disk: &'a mut Disk,
    instance: u64,
    clock: &'a mut u64,
    tip: &'a mut Option<Tip>,
    shard: Shard,
    mutation: WriteSetMutation,
}

fn spill(disk: &mut Disk, clock: u64, meter: &mut StoreMeter) -> bool {
    let due: Vec<(u64, Vec<u8>)> = disk
        .table(ROWS, 0)
        .filter(|(_, body)| !body.is_empty())
        .take_while(|(_, body)| word(body, 0) + SPILL_AGE_MS <= clock)
        .map(|(key, body)| (key.a, body.clone()))
        .collect();
    if due.is_empty() {
        return false;
    }
    let mut packs: Vec<(u64, Vec<u8>)> = Vec::new();
    for (row, body) in &due {
        let entry = WORD + LEN + body.len();
        match packs.last_mut() {
            Some((_, pack))
                if (pack.len() as u64) < PACK_MIN && (pack.len() + entry) as u64 <= PACK_MAX => {}
            _ => packs.push((*row, Vec::new())),
        }
        let (_, pack) = packs.last_mut().expect("a pack was just opened");
        pack.extend_from_slice(&row.to_le_bytes());
        pack.extend_from_slice(&u32::try_from(body.len()).expect("a row fits a pack").to_le_bytes());
        pack.extend_from_slice(body);
    }
    for (first, pack) in packs {
        meter.written += pack.len() as u64;
        disk.put(Key { table: PACKS, a: first, b: 0 }, pack);
    }
    disk.sync();
    for (row, _) in due {
        disk.put(Key { table: ROWS, a: row, b: 0 }, Vec::new());
    }
    disk.sync();
    true
}

fn land_shard(state: &mut ShardState<'_>, request: &Request, meter: &mut StoreMeter) -> Appended {
    let last = state.tip.map_or(0, |tip| tip.seq);
    let single = request.epoch == state.instance
        || state.mutation == WriteSetMutation::Do(Mutation::DoTwoInstances);
    if !single || last + 1 != request.seq {
        return Appended::Fenced;
    }
    state.disk.sync();
    let mut dirty = 0;
    for (ord, chunk) in request.chunks.iter().enumerate() {
        let body = [chunk.hash.as_slice(), &chunk.body].concat();
        dirty += pages(body.len() as u64);
        state.disk.put(Key { table: CONTENT, a: request.seq, b: ord as u64 }, body);
    }
    *state.clock += GATE_INTERVAL_MS;
    let row = state.disk.table(ROWS, 0).next_back().map_or(0, |(key, _)| key.a + 1);
    let frame = Frame {
        agent: AGENT,
        prev: state.tip.map_or(NO_ROW, |tip| tip.row),
        root: request.root,
        seq: request.seq,
        gate: request.gate.clone(),
    };
    let time = state.clock.div_ceil(FLUSH_WINDOW_MS) * FLUSH_WINDOW_MS;
    let mut body = encode_row(time, &frame);
    let beside = if matches!(state.mutation, WriteSetMutation::Do(Mutation::DoShardRowPerGate)) {
        0
    } else {
        state.shard.beside
    };
    for agent in 0..beside {
        let peer = Frame {
            agent: AGENT + 1 + agent,
            prev: NO_ROW,
            root: false,
            seq: request.seq,
            gate: request.gate.clone(),
        };
        body.extend_from_slice(&encode_row(time, &peer)[WORD..]);
    }
    dirty += pages(body.len() as u64);
    state.disk.put(Key { table: ROWS, a: row, b: 0 }, body);
    if state.mutation != WriteSetMutation::Do(Mutation::DoShardAcksBeforeFlush) {
        state.disk.sync();
    }
    *state.tip = Some(Tip { row, seq: request.seq });
    meter.shard_rows += state.shard.rows(state.mutation);
    meter.agent_gates += state.shard.agents;
    meter.rows += 1 + request.chunks.len() as u64;
    meter.wal += replicated(dirty);
    meter.written += (request.gate.len() + FRAME_HEADER) as u64;
    Appended::Durable
}

impl DoShardStore {
    pub fn new(disk: Disk, mutation: WriteSetMutation, seed: u64) -> Self {
        Self {
            disk,
            ops: Ops::new(),
            instance: 0,
            clock: 0,
            tip: None,
            shard: Shard::new(seed),
            mutation,
        }
    }

    fn walk(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Head {
        let mut gates = Vec::new();
        let mut root = 0;
        let mut row = self.tip.map_or(NO_ROW, |tip| tip.row);
        let mut packed = false;
        while row != NO_ROW {
            let Some((body, from_pack)) = row_of(&self.disk, row) else {
                break;
            };
            packed |= from_pack;
            let Some(frame) = frames(&body).into_iter().rfind(|frame| frame.agent == AGENT) else {
                break;
            };
            row = frame.prev;
            let stop = frame.root;
            if stop {
                root = frame.seq;
            }
            gates.push((frame.seq, frame.gate));
            if stop {
                break;
            }
        }
        if packed {
            self.ops.cover("shard_resume_packs");
        }
        for (seq, gate) in gates.iter().rev() {
            sink(*seq, gate);
        }
        Head {
            epoch: self.instance,
            last: self.tip.map_or(0, |tip| tip.seq),
            root,
        }
    }
}

impl Store for DoShardStore {
    fn claim(&mut self) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.instance += 1;
        self.clock += SPILL_AGE_MS;
        if spill(&mut self.disk, self.clock, &mut self.ops.meter) {
            self.ops.cover("shard_spilled");
        }
        let head = self.walk(&mut |_, _| {});
        self.ops.claimed(head);
        Ok(head)
    }

    fn append(
        &mut self,
        epoch: u64,
        seq: u64,
        root: bool,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed> {
        let request = Request {
            epoch,
            seq,
            root,
            base: None,
            gate: gate.to_vec(),
            chunks: chunks.to_vec(),
        };
        let mut state = ShardState {
            disk: &mut self.disk,
            instance: self.instance,
            clock: &mut self.clock,
            tip: &mut self.tip,
            shard: self.shard,
            mutation: self.mutation,
        };
        let before = self.ops.meter.shard_rows;
        let appended = self
            .ops
            .append(request, &mut |request, meter| land_shard(&mut state, request, meter));
        let rows = self.ops.meter.shard_rows - before;
        let bound = self.shard.bound();
        if rows > 0 && self.shard.beside > 0 && rows < self.shard.agents {
            self.ops.cover("shard_batched");
        }
        self.ops.judge(
            Invariant::D8,
            (rows > bound).then(|| {
                format!(
                    "a shard of {} agents wrote {rows} rows for one gate interval, over the {bound} rows its {WINDOWS} flush windows allow",
                    self.shard.agents
                )
            }),
        );
        appended
    }

    fn head(&mut self) -> Result<Option<Head>, Crashed> {
        self.ops.step()?;
        self.ops.resolve();
        Ok(Some(self.walk(&mut |_, _| {})))
    }

    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed> {
        self.ops.step()?;
        let mut read = 0;
        let head = self.walk(&mut |seq, gate| {
            read += gate.len() as u64;
            sink(seq, gate);
        });
        self.ops.meter.read += read;
        Ok(head)
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed> {
        self.ops.step()?;
        let found = self
            .disk
            .table(CONTENT, 0)
            .find(|(_, body)| body.starts_with(hash))
            .map(|(_, body)| body[HASH_BYTES..].to_vec());
        Ok(found)
    }

    fn crash(&mut self) {
        self.disk.lose();
        self.tip = tip_of(&self.disk);
        self.ops.arm(None);
    }

    fn arm(&mut self, at: Option<u64>) {
        self.ops.arm(at);
    }

    fn fault(&mut self, at: u64, fault: Fault) {
        self.ops.fault(at, fault);
    }

    fn audit(&mut self) -> Audit {
        self.ops.take()
    }

    fn meter(&self) -> StoreMeter {
        StoreMeter {
            disk: self.disk.bytes(),
            ..self.ops.meter
        }
    }

    fn disk(&mut self) -> &mut Disk {
        &mut self.disk
    }

    fn fork(&self) -> Box<dyn Store> {
        Box::new(Self {
            disk: self.disk.clone(),
            ops: self.ops.fork(),
            instance: self.instance,
            clock: self.clock,
            tip: self.tip,
            shard: self.shard,
            mutation: self.mutation,
        })
    }
}

