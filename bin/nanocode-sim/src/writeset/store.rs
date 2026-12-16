use super::{
    Invariant, Run, WriteSetMutation,
    disk::Disk,
    record::{self, Gate, HASH_BYTES, Kind},
    store_do::{self, DoShardStore, DoStore},
    store_pg::{self, PgStore},
};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    UncertainRetriedBlind,
}

pub const ALL: [Mutation; 1] = [Mutation::UncertainRetriedBlind];

pub const COVERAGE: &[&str] = &["twin_matched", "idle_matched"];

pub const FAULTS: &[&str] = &[
    "fault_before",
    "fault_after",
    "fault_duplicate",
    "uncertain_resolved",
    "duplicate_fenced",
];

pub const TAKEOVER: &[&str] = &["takeover", "stale_fenced"];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::UncertainRetriedBlind => "uncertain_retried_blind",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::UncertainRetriedBlind => Invariant::D3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Head {
    pub epoch: u64,
    pub last: u64,
    pub root: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appended {
    Durable,
    Fenced,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crashed;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub hash: [u8; HASH_BYTES],
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Before,
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Crash(Side),
    Uncertain(Side),
    Duplicate,
}

impl Fault {
    const UNCERTAIN: [Self; 3] = [
        Self::Uncertain(Side::Before),
        Self::Uncertain(Side::After),
        Self::Duplicate,
    ];

    pub fn uncertain(rng: &mut Rng) -> Self {
        Self::UNCERTAIN[rng.pick(Self::UNCERTAIN.len())]
    }

    const fn point(self) -> &'static str {
        match self {
            Self::Crash(Side::Before) => "crash_before",
            Self::Crash(Side::After) => "crash_after",
            Self::Uncertain(Side::Before) => "fault_before",
            Self::Uncertain(Side::After) => "fault_after",
            Self::Duplicate => "fault_duplicate",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub epoch: u64,
    pub seq: u64,
    pub root: bool,
    pub base: Option<u64>,
    pub gate: Vec<u8>,
    pub chunks: Vec<Chunk>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StoreMeter {
    pub ops: u64,
    pub round_trips: u64,
    pub statements: u64,
    pub rows: u64,
    pub written: u64,
    pub read: u64,
    pub wal: u64,
    pub disk: u64,
    pub put: u64,
    pub claimed: u64,
    pub shard_rows: u64,
    pub agent_gates: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Audit {
    pub checked: Vec<Invariant>,
    pub wrong: Vec<(Invariant, String)>,
    pub covered: Vec<&'static str>,
    pub claims: Vec<Head>,
    pub landed: Vec<Request>,
    pub acked: u64,
}

pub trait Store {
    fn claim(&mut self) -> Result<Head, Crashed>;
    fn append(
        &mut self,
        epoch: u64,
        seq: u64,
        root: bool,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed>;
    fn head(&mut self) -> Result<Option<Head>, Crashed>;
    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed>;
    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed>;
    fn crash(&mut self);
    fn arm(&mut self, at: Option<u64>);
    fn fault(&mut self, at: u64, fault: Fault);
    fn audit(&mut self) -> Audit;
    fn meter(&self) -> StoreMeter;
    fn fork(&self) -> Box<dyn Store>;
    fn disk(&mut self) -> &mut Disk;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Pg,
    Do,
    DoShard,
}

impl Shape {
    const PICKED: [Self; 2] = [Self::Pg, Self::Do];
    const OBJECTS: [Self; 2] = [Self::Do, Self::DoShard];

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Pg, Self::Do, Self::DoShard]
            .into_iter()
            .find(|shape| shape.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Pg => "pg",
            Self::Do => "do",
            Self::DoShard => "do_shard",
        }
    }

    const fn point(self) -> &'static str {
        match self {
            Self::Pg => "shape_pg",
            Self::Do => "shape_do",
            Self::DoShard => "shape_do_shard",
        }
    }

    const fn points(self) -> &'static [&'static str] {
        match self {
            Self::Pg => store_pg::COVERAGE,
            Self::Do => store_do::COVERAGE,
            Self::DoShard => store_do::SHARD,
        }
    }

    const fn twin(self) -> Self {
        match self {
            Self::Pg => Self::Do,
            Self::Do | Self::DoShard => Self::Pg,
        }
    }

    pub fn pick(rng: &mut Rng) -> Self {
        match Self::PICKED[rng.pick(Self::PICKED.len())] {
            Self::Pg => Self::Pg,
            Self::Do | Self::DoShard => Self::OBJECTS[rng.pick(Self::OBJECTS.len())],
        }
    }
}

pub struct Ops {
    pub meter: StoreMeter,
    armed: Option<(u64, Fault)>,
    unresolved: Option<u64>,
    stale: Option<Request>,
    audit: Audit,
}

impl Ops {
    pub const fn new() -> Self {
        Self {
            meter: StoreMeter {
                ops: 0,
                round_trips: 0,
                statements: 0,
                rows: 0,
                written: 0,
                read: 0,
                wal: 0,
                disk: 0,
                put: 0,
                claimed: 0,
                shard_rows: 0,
                agent_gates: 0,
            },
            armed: None,
            unresolved: None,
            stale: None,
            audit: Audit {
                checked: Vec::new(),
                wrong: Vec::new(),
                covered: Vec::new(),
                claims: Vec::new(),
                landed: Vec::new(),
                acked: 0,
            },
        }
    }

    pub fn fork(&self) -> Self {
        Self {
            meter: self.meter,
            armed: None,
            unresolved: None,
            stale: None,
            audit: Audit {
                claims: self.audit.claims.clone(),
                acked: self.audit.acked,
                ..Audit::default()
            },
        }
    }

    pub const fn arm(&mut self, at: Option<u64>) {
        self.armed = match at {
            Some(at) => Some((at, Fault::Crash(Side::Before))),
            None => None,
        };
    }

    pub const fn fault(&mut self, at: u64, fault: Fault) {
        self.armed = Some((at, fault));
    }

    pub fn take(&mut self) -> Audit {
        Audit {
            checked: std::mem::take(&mut self.audit.checked),
            wrong: std::mem::take(&mut self.audit.wrong),
            covered: std::mem::take(&mut self.audit.covered),
            claims: self.audit.claims.clone(),
            landed: self.audit.landed.clone(),
            acked: self.audit.acked,
        }
    }

    fn fire(&mut self) -> Option<Fault> {
        match self.armed {
            Some((at, fault @ Fault::Crash(_))) if at == self.meter.ops => {
                self.armed = None;
                Some(fault)
            }
            _ => None,
        }
    }

    pub fn step(&mut self) -> Result<(), Crashed> {
        self.meter.ops += 1;
        self.meter.round_trips += 1;
        match self.fire() {
            Some(_) => Err(Crashed),
            None => Ok(()),
        }
    }

    pub fn cover(&mut self, point: &'static str) {
        if !self.audit.covered.contains(&point) {
            self.audit.covered.push(point);
        }
    }

    pub fn resolve(&mut self) {
        if self.unresolved.take().is_some() {
            self.audit.checked.push(Invariant::D3);
            self.audit.covered.push("uncertain_resolved");
        }
    }

    pub fn judge(&mut self, invariant: Invariant, wrong: Option<String>) {
        self.audit.checked.push(invariant);
        if let Some(message) = wrong {
            self.audit.wrong.push((invariant, message));
        }
    }

    pub fn claimed(&mut self, head: Head) {
        self.unresolved = None;
        self.audit.claims.push(head);
    }

    pub fn append(
        &mut self,
        request: Request,
        land: &mut dyn FnMut(&Request, &mut StoreMeter) -> Appended,
    ) -> Result<Appended, Crashed> {
        self.meter.ops += 1;
        self.meter.round_trips += 1;
        if let Some(stale) = self.stale.take() {
            self.audit.checked.push(Invariant::D4);
            match land(&stale, &mut self.meter) {
                Appended::Fenced => self.audit.covered.push("duplicate_fenced"),
                landed => self.audit.wrong.push((
                    Invariant::D4,
                    format!(
                        "a delayed duplicate of gate {} from epoch {} came back {landed:?} after the writer moved on",
                        stale.seq, stale.epoch
                    ),
                )),
            }
        }
        if let Some(seq) = self.unresolved.take() {
            self.audit.checked.push(Invariant::D3);
            if seq == request.seq {
                self.audit.wrong.push((
                    Invariant::D3,
                    format!("gate {seq} was sent again after an uncertain append without reading the head"),
                ));
            }
        }
        let fault = match self.armed {
            Some((at, fault)) if at <= self.meter.ops => {
                self.armed = None;
                self.audit.covered.push(fault.point());
                Some(fault)
            }
            _ => None,
        };
        match fault {
            Some(Fault::Crash(Side::Before)) => return Err(Crashed),
            Some(Fault::Uncertain(Side::Before)) => {
                self.unresolved = Some(request.seq);
                return Ok(Appended::Uncertain);
            }
            _ => {}
        }
        let landed = land(&request, &mut self.meter);
        if landed == Appended::Durable {
            self.audit.acked = request.seq;
            self.audit.landed.push(request.clone());
        }
        match (fault, landed) {
            (Some(Fault::Crash(Side::After)), _) => Err(Crashed),
            (Some(Fault::Uncertain(Side::After)), Appended::Durable) => {
                self.unresolved = Some(request.seq);
                Ok(Appended::Uncertain)
            }
            (Some(Fault::Duplicate), Appended::Durable) => {
                self.unresolved = Some(request.seq);
                self.stale = Some(request);
                Ok(Appended::Uncertain)
            }
            _ => Ok(landed),
        }
    }
}

pub fn open(shape: Shape, mutation: WriteSetMutation, seed: u64) -> Box<dyn Store> {
    match shape {
        Shape::Pg => Box::new(PgStore::new(Disk::new(seed, mutation), mutation)),
        Shape::Do => Box::new(DoStore::new(Disk::new(seed, mutation), mutation)),
        Shape::DoShard => Box::new(DoShardStore::new(Disk::new(seed, mutation), mutation, seed)),
    }
}

fn gates(store: &dyn Store) -> Option<(Head, Vec<(u64, Vec<u8>)>)> {
    let mut fork = store.fork();
    let mut gates = Vec::new();
    let head = fork
        .live(&mut |seq, bytes| gates.push((seq, bytes.to_vec())))
        .ok()?;
    Some((head, gates))
}

pub fn takeover(run: &mut Run, store: &mut dyn Store, epoch: &mut u64, head: &mut Head, appends: u64) {
    let stale = *epoch;
    store.arm(None);
    let Some(before) = gates(store) else {
        return;
    };
    let Ok(claimed) = store.claim() else {
        return;
    };
    run.cover("takeover");
    for seq in [claimed.last + 1, claimed.last.max(1)] {
        let gate = Gate {
            kind: Kind::Reply,
            epoch: stale,
            seq,
            turn: 0,
            entries: Vec::new(),
        };
        let bytes = record::encode(&gate, run.key);
        run.checked(Invariant::D4);
        match store.append(stale, seq, false, &bytes, &[]) {
            Ok(Appended::Fenced) => run.cover("stale_fenced"),
            Ok(landed @ (Appended::Durable | Appended::Uncertain)) => run.fail(
                Invariant::D4,
                format!(
                    "epoch {stale} appended gate {seq} after epoch {} took over and got {landed:?}",
                    claimed.epoch
                ),
            ),
            Err(Crashed) => return,
        }
    }
    let audit = store.audit();
    absorb(run, audit);
    run.checked(Invariant::D4);
    match gates(store) {
        Some(after) if after.0.last == before.0.last && after.1 == before.1 => {}
        _ => run.fail(
            Invariant::D4,
            format!("the reachable gates changed while only the stale epoch {stale} wrote"),
        ),
    }
    *epoch = claimed.epoch;
    head.epoch = claimed.epoch;
    let at = store.meter().ops + run.rng.range(1, appends.max(1));
    store.fault(at, Fault::uncertain(&mut run.rng));
}

fn absorb(run: &mut Run, audit: Audit) {
    for invariant in audit.checked {
        run.checked(invariant);
    }
    for (invariant, message) in audit.wrong {
        run.fail(invariant, message);
    }
    for point in audit.covered {
        run.cover(point);
    }
}

fn reachable(run: &mut Run, store: &dyn Store, claims: &[Head]) {
    let Some((head, gates)) = gates(store) else {
        return;
    };
    let mut prev: Option<(u64, u64)> = None;
    for (seq, bytes) in gates {
        let Some(gate) = record::decode(&bytes, run.key) else {
            continue;
        };
        run.checked(Invariant::D4);
        let fenced = claims
            .iter()
            .find(|claim| seq > claim.last && gate.epoch < claim.epoch);
        let wrong = if let Some(claim) = fenced {
            Some(format!(
                "gate {seq} from epoch {} is reachable past epoch {}'s claim at {}",
                gate.epoch, claim.epoch, claim.last
            ))
        } else if gate.epoch > head.epoch {
            Some(format!("gate {seq} carries epoch {} above the head's {}", gate.epoch, head.epoch))
        } else if let Some((at, epoch)) = prev.filter(|(at, epoch)| at + 1 != seq || gate.epoch < *epoch) {
            Some(format!("gate {seq} epoch {} follows gate {at} epoch {epoch}", gate.epoch))
        } else {
            None
        };
        if let Some(message) = wrong {
            run.fail(Invariant::D4, message);
            return;
        }
        prev = Some((seq, gate.epoch));
    }
}

fn survives(run: &mut Run, store: &dyn Store, acked: u64) {
    let mut fork = store.fork();
    fork.crash();
    run.checked(Invariant::D1);
    match fork.head() {
        Ok(head) if head.map_or(0, |head| head.last) >= acked => {}
        Ok(head) => run.fail(
            Invariant::D1,
            format!(
                "gate {acked} was acknowledged durable but a crash leaves the head at {}",
                head.map_or(0, |head| head.last)
            ),
        ),
        Err(Crashed) => {}
    }
}

fn twin(run: &mut Run, store: &dyn Store, landed: &[Request]) {
    let shape = run.shape.twin();
    let mut twin = open(shape, WriteSetMutation::None, run.seed);
    let Ok(head) = twin.claim() else {
        return;
    };
    for request in landed {
        match twin.append(head.epoch, request.seq, request.root, &request.gate, &request.chunks) {
            Ok(Appended::Durable) => {}
            other => {
                run.fail(
                    Invariant::D11,
                    format!(
                        "{} refused gate {} that {} accepted: {other:?}",
                        shape.name(),
                        request.seq,
                        run.shape.name()
                    ),
                );
                return;
            }
        }
    }
    run.checked(Invariant::D11);
    let rebuilt = |read: Option<(Head, Vec<(u64, Vec<u8>)>)>| {
        read.map(|(head, gates)| {
            let bodies: Vec<(u64, &[u8])> =
                gates.iter().map(|(seq, body)| (*seq, &body[..])).collect();
            let records = nanocode_gatelog::rebuild_gate_rows(run.key, &bodies);
            let gates = gates
                .iter()
                .zip(records)
                .map(|((seq, body), record)| (*seq, record.unwrap_or_else(|_| body.clone())))
                .collect::<Vec<_>>();
            (head, gates)
        })
    };
    match (rebuilt(gates(store)), rebuilt(gates(twin.as_ref()))) {
        (Some((mine, ours)), Some((theirs, twins)))
            if (mine.last, mine.root) == (theirs.last, theirs.root) && ours == twins =>
        {
            run.cover("twin_matched");
        }
        (Some((mine, ours)), Some((theirs, twins))) => run.fail(
            Invariant::D11,
            format!(
                "{} resumes {} gates to last {} root {} but {} resumes {} gates to last {} root {}",
                run.shape.name(),
                ours.len(),
                mine.last,
                mine.root,
                shape.name(),
                twins.len(),
                theirs.last,
                theirs.root
            ),
        ),
        _ => {}
    }
}

fn idle(run: &mut Run, store: &dyn Store) {
    let Some((head, before)) = gates(store) else {
        return;
    };
    let mut woken = store.fork();
    if woken.claim().is_err() {
        return;
    }
    run.checked(Invariant::D11);
    match gates(woken.as_ref()) {
        Some((after, gates)) if (after.last, after.root) == (head.last, head.root) && gates == before => {
            run.cover("idle_matched");
        }
        Some((after, gates)) => run.fail(
            Invariant::D11,
            format!(
                "{} resumes {} gates to last {} root {} after a wake but {} gates to last {} root {} before",
                run.shape.name(),
                gates.len(),
                after.last,
                after.root,
                before.len(),
                head.last,
                head.root
            ),
        ),
        None => {}
    }
    absorb(run, woken.audit());
}

pub fn audit(run: &mut Run, store: &mut dyn Store) {
    run.cover(run.shape.point());
    if run.args.store.is_some() {
        for shape in [Shape::Pg, Shape::Do, Shape::DoShard] {
            if shape != run.shape {
                for point in shape.points() {
                    run.cover(point);
                }
            }
        }
    }
    let audit = store.audit();
    let claims = audit.claims.clone();
    let landed = audit.landed.clone();
    let acked = audit.acked;
    absorb(run, audit);
    reachable(run, store, &claims);
    survives(run, store, acked);
    twin(run, store, &landed);
    idle(run, store);
}
