use super::{
    Invariant, WriteSetMutation,
    disk::{self, Disk, Key},
    meter,
    record::HASH_BYTES,
    resume,
    scale,
    store::{Appended, Audit, Chunk, Crashed, Fault, Head, Ops, Request, Store, StoreMeter},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    CasIgnoresEpoch,
    CasIgnoresLast,
}

pub const ALL: [Mutation; 2] = [Mutation::CasIgnoresEpoch, Mutation::CasIgnoresLast];

pub const COVERAGE: &[&str] = &["shape_pg", "pg_toasted"];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::CasIgnoresEpoch => "cas_ignores_epoch",
            Self::CasIgnoresLast => "cas_ignores_last",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::CasIgnoresEpoch | Self::CasIgnoresLast => Invariant::D4,
        }
    }
}

const HEAD: u8 = 0;
const GATE: u8 = 1;
const CHUNK: u8 = 2;
const HEAD_KEY: Key = Key {
    table: HEAD,
    a: 0,
    b: 0,
};
const WORD: usize = 8;
const HEAD_WORDS: usize = 3;
const HEAD_ROW: usize = HEAD_WORDS * WORD;

const MAXALIGN: u64 = 8;
const XLOG_RECORD: u64 = 24;
const XLOG_BLOCK_HEADER: u64 = 4;
const RELFILE_LOCATOR: u64 = 12;
const BLOCK_NUMBER: u64 = 4;
const XLOG_DATA_HEADER_SHORT: u64 = 2;
const XL_HEAP_INSERT: u64 = 3;
const XL_HEAP_UPDATE: u64 = 14;
const XL_HEAP_HEADER: u64 = 5;
const XL_BTREE_INSERT: u64 = 2;
const XL_XACT_COMMIT: u64 = 8;
const HEAP_TUPLE_HEADER: u64 = 23;
const ITEM_ID: u64 = 4;
const INDEX_TUPLE_HEADER: u64 = 8;
const VARLENA_HEADER: u64 = 4;
const SHORT_VARLENA_HEADER: u64 = 1;
const SHORT_VARLENA_MAX: u64 = 126;
const TOAST_TUPLE_THRESHOLD: u64 = 2032;
const TOAST_MAX_CHUNK: u64 = 1996;
const TOAST_POINTER: u64 = 18;
const BIGINT: u64 = 8;
const INT: u64 = 4;
const OID: u64 = 4;
const SESSION_ID_TEXT: u64 = 36;
const GATE_KEY: u64 = 2 * BIGINT + INT;
const CHUNK_KEY: u64 = 2 * BIGINT + 2 * INT;
const HEAD_KEY_BYTES: u64 = BIGINT;
const TOAST_KEY: u64 = OID + INT;

const fn align(bytes: u64) -> u64 {
    bytes.div_ceil(MAXALIGN) * MAXALIGN
}

const fn varlena(bytes: u64) -> u64 {
    if bytes <= SHORT_VARLENA_MAX {
        SHORT_VARLENA_HEADER + bytes
    } else {
        VARLENA_HEADER + bytes
    }
}

const fn record(main: u64, block: u64) -> u64 {
    align(
        XLOG_RECORD
            + XLOG_BLOCK_HEADER
            + RELFILE_LOCATOR
            + BLOCK_NUMBER
            + block
            + XLOG_DATA_HEADER_SHORT
            + main,
    )
}

const fn commit() -> u64 {
    align(XLOG_RECORD + XLOG_DATA_HEADER_SHORT + XL_XACT_COMMIT)
}

#[derive(Clone, Copy, Debug, Default)]
struct Cost {
    wal: u64,
    pages: u64,
    rows: u64,
}

impl Cost {
    const fn heap(data: u64) -> Self {
        Self {
            wal: record(XL_HEAP_INSERT, XL_HEAP_HEADER + data),
            pages: ITEM_ID + align(align(HEAP_TUPLE_HEADER) + data),
            rows: 1,
        }
    }

    const fn index(key: u64) -> Self {
        let tuple = align(INDEX_TUPLE_HEADER + key);
        Self {
            wal: record(XL_BTREE_INSERT, tuple),
            pages: ITEM_ID + tuple,
            rows: 0,
        }
    }

    const fn hot(data: u64) -> Self {
        Self {
            wal: record(XL_HEAP_UPDATE, XL_HEAP_HEADER + data),
            pages: 0,
            rows: 0,
        }
    }

    const fn add(self, other: Self) -> Self {
        Self {
            wal: self.wal + other.wal,
            pages: self.pages + other.pages,
            rows: self.rows + other.rows,
        }
    }

    fn row(fixed: u64, key: u64, body: u64) -> (Self, bool) {
        let toasted = varlena(body) > TOAST_TUPLE_THRESHOLD;
        let mut cost = if toasted {
            Self::heap(fixed + TOAST_POINTER)
        } else {
            Self::heap(fixed + varlena(body))
        }
        .add(Self::index(key));
        if toasted {
            let mut left = body;
            while left > 0 {
                let piece = left.min(TOAST_MAX_CHUNK);
                cost = cost
                    .add(Self::heap(TOAST_KEY + varlena(piece)))
                    .add(Self::index(TOAST_KEY));
                left -= piece;
            }
        }
        (cost, toasted)
    }
}

const HEAD_DATA: u64 = 4 * BIGINT + INT + SHORT_VARLENA_HEADER + SESSION_ID_TEXT;

fn head_bytes(head: Head) -> Vec<u8> {
    [head.epoch, head.last, head.root]
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect()
}

fn head_of(bytes: &[u8]) -> Option<Head> {
    let mut words = bytes
        .chunks_exact(WORD)
        .map(|word| u64::from_le_bytes(word.try_into().expect("a word is eight bytes")));
    Some(Head {
        epoch: words.next()?,
        last: words.next()?,
        root: words.next()?,
    })
}

const fn moved(request: &Request, root: u64) -> u64 {
    match request.base {
        None if request.root => request.seq,
        Some(base) if base > 0 => base,
        None | Some(_) => root,
    }
}

fn read_head(disk: &Disk) -> Option<Head> {
    head_of(disk.get(&HEAD_KEY)?)
}

pub struct PgStore {
    disk: Disk,
    ops: Ops,
    pages: u64,
    toasted: bool,
    compacted: u64,
    mutation: WriteSetMutation,
    key: Option<u64>,
}

fn land(
    disk: &mut Disk,
    pages: &mut u64,
    toasted: &mut bool,
    mutation: WriteSetMutation,
    request: &Request,
    meter: &mut StoreMeter,
) -> Appended {
    meter.statements += 1;
    let Some(mut head) = read_head(disk) else {
        return Appended::Fenced;
    };
    let epoch_ok =
        head.epoch == request.epoch || mutation == WriteSetMutation::Pg(Mutation::CasIgnoresEpoch);
    let last_ok =
        head.last + 1 == request.seq || mutation == WriteSetMutation::Pg(Mutation::CasIgnoresLast);
    if !epoch_ok || !last_ok {
        return Appended::Fenced;
    }
    if mutation == WriteSetMutation::Disk(disk::Mutation::HeadBeforeRecords) {
        let early = Head {
            last: request.seq,
            root: moved(request, head.root),
            ..head
        };
        disk.put(HEAD_KEY, head_bytes(early));
        disk.sync();
    }
    disk.put(
        Key {
            table: GATE,
            a: request.seq,
            b: 0,
        },
        request.gate.clone(),
    );
    meter::rewrite_tail(mutation, disk, GATE, request.seq);
    let (mut cost, mut toast) = Cost::row(GATE_KEY, GATE_KEY, request.gate.len() as u64);
    for (ord, chunk) in request.chunks.iter().enumerate() {
        disk.put(
            Key {
                table: CHUNK,
                a: request.seq,
                b: ord as u64,
            },
            [chunk.hash.as_slice(), &chunk.body].concat(),
        );
        let (row, big) = Cost::row(
            CHUNK_KEY + varlena(HASH_BYTES as u64),
            CHUNK_KEY,
            chunk.body.len() as u64,
        );
        cost = cost.add(row);
        toast |= big;
    }
    head.last = request.seq;
    head.root = moved(request, head.root);
    disk.put(HEAD_KEY, scale::head_row(mutation, head_bytes(head), head));
    disk.sync();
    cost = cost.add(Cost::hot(HEAD_DATA));
    *toasted |= toast;
    *pages += cost.pages;
    meter.wal += cost.wal + commit();
    meter.rows += cost.rows;
    meter.written += (request.gate.len()
        + request
            .chunks
            .iter()
            .map(|chunk| HASH_BYTES + chunk.body.len())
            .sum::<usize>()) as u64;
    Appended::Durable
}

impl PgStore {
    pub const fn new(disk: Disk, mutation: WriteSetMutation) -> Self {
        Self {
            disk,
            ops: Ops::new(),
            pages: 0,
            toasted: false,
            compacted: 0,
            mutation,
            key: None,
        }
    }

    #[must_use]
    pub const fn keyed(mut self, key: u64) -> Self {
        self.key = Some(key);
        self
    }

    pub fn append_log(
        &mut self,
        epoch: u64,
        seq: u64,
        compaction: bool,
        base: u64,
        gate: &[u8],
        chunks: &[Chunk],
    ) -> Result<Appended, Crashed> {
        self.put(Request {
            epoch,
            seq,
            root: compaction,
            base: Some(base),
            gate: gate.to_vec(),
            chunks: chunks.to_vec(),
        })
    }

    pub fn retire_below(&mut self, root: u64) {
        if root <= 1 {
            return;
        }
        let keys: Vec<Key> = self
            .disk
            .table(GATE, 0)
            .take_while(|(k, _)| k.a < root)
            .map(|(k, _)| *k)
            .chain(
                self.disk
                    .table(CHUNK, 0)
                    .take_while(|(k, _)| k.a < root)
                    .map(|(k, _)| *k),
            )
            .collect();
        for key in keys {
            self.disk.remove(key);
        }
        self.disk.sync();
    }

    pub fn retained_below(&self, root: u64) -> usize {
        if root <= 1 {
            return 0;
        }
        self.disk
            .table(GATE, 0)
            .take_while(|(k, _)| k.a < root)
            .count()
            + self
                .disk
                .table(CHUNK, 0)
                .take_while(|(k, _)| k.a < root)
                .count()
    }

    fn put(&mut self, request: Request) -> Result<Appended, Crashed> {
        let seq = request.seq;
        let log = request.base.is_some();
        let (disk, pages, toasted, compacted, mutation) = (
            &mut self.disk,
            &mut self.pages,
            &mut self.toasted,
            &mut self.compacted,
            self.mutation,
        );
        let mut behind = None;
        let appended = self.ops.append(request, &mut |request, meter| {
            let landed = land(disk, pages, toasted, mutation, request, meter);
            if landed == Appended::Durable && request.base.is_some() {
                if request.root {
                    *compacted = request.seq;
                } else if let Some(head) = read_head(disk)
                    && head.root < *compacted
                {
                    behind = Some(format!(
                        "gate {} landed with the log rooted at {} behind compaction {}",
                        request.seq, head.root, compacted
                    ));
                }
            }
            landed
        });
        if log {
            self.ops.judge(Invariant::D8, behind);
        }
        if self.toasted {
            self.ops.cover("pg_toasted");
        }
        let row = self.disk.get(&HEAD_KEY).map_or(0, <[u8]>::len);
        self.ops.judge(
            Invariant::D8,
            (row > HEAD_ROW).then(|| {
                format!("the head row holds {row} bytes after gate {seq}, over the {HEAD_ROW} bytes of its epoch, last and root")
            }),
        );
        appended
    }
}

impl Store for PgStore {
    fn claim(&mut self) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.ops.meter.statements += 1;
        let found = read_head(&self.disk);
        let cost = if found.is_some() {
            Cost::hot(HEAD_DATA)
        } else {
            Cost::heap(HEAD_DATA).add(Cost::index(HEAD_KEY_BYTES))
        };
        let mut head = found.unwrap_or_default();
        head.epoch += 1;
        let row = head_bytes(head);
        self.ops.meter.claimed += row.len() as u64;
        self.disk.put(HEAD_KEY, row);
        meter::rewrite_on_claim(self.mutation, &mut self.disk, GATE, head.last);
        self.disk.sync();
        self.pages += cost.pages;
        self.ops.meter.wal += cost.wal + commit();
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
        self.put(Request {
            epoch,
            seq,
            root,
            base: None,
            gate: gate.to_vec(),
            chunks: chunks.to_vec(),
        })
    }

    fn head(&mut self) -> Result<Option<Head>, Crashed> {
        self.ops.step()?;
        self.ops.meter.statements += 1;
        self.ops.resolve();
        Ok(read_head(&self.disk))
    }

    fn live(&mut self, sink: &mut dyn FnMut(u64, &[u8])) -> Result<Head, Crashed> {
        self.ops.step()?;
        self.ops.meter.statements += 1;
        let head = read_head(&self.disk).unwrap_or_default();
        let from = resume::read_from(self.mutation, head.root);
        let mut rows = Vec::new();
        for (key, body) in self.disk.table(GATE, from) {
            if key.a > head.last {
                break;
            }
            self.ops.meter.read += body.len() as u64;
            rows.push((key.a, body.to_vec()));
        }
        let Some(session) = self.key else {
            for (seq, body) in &rows {
                sink(*seq, body);
            }
            return Ok(head);
        };
        let bodies: Vec<(u64, &[u8])> = rows.iter().map(|(seq, body)| (*seq, &body[..])).collect();
        let rebuilt = nanocode_gatelog::rebuild_gate_rows(session, &bodies);
        for ((seq, body), rebuilt) in rows.iter().zip(rebuilt) {
            match rebuilt {
                Ok(record) => sink(*seq, &record),
                Err(_) => sink(*seq, body),
            }
        }
        Ok(head)
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Result<Option<Vec<u8>>, Crashed> {
        self.ops.step()?;
        self.ops.meter.statements += 1;
        let found = self
            .disk
            .table(CHUNK, 0)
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
            disk: self.pages,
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
            pages: self.pages,
            toasted: self.toasted,
            compacted: self.compacted,
            mutation: self.mutation,
            key: self.key,
        })
    }
}
