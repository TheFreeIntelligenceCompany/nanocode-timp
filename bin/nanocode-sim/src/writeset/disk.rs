use std::{collections::BTreeMap, sync::Arc};

use super::{
    Invariant, Run, WriteSetMutation,
    record::{self, Content, Entry},
    render,
    resume::{self, Live},
    store::{Appended, Chunk, Crashed, Store},
};
use crate::rng::{PPM, Rng};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    AckBeforeSync,
    ResumeTrustsTornTail,
    HeadBeforeRecords,
}

pub const ALL: [Mutation; 3] = [
    Mutation::AckBeforeSync,
    Mutation::ResumeTrustsTornTail,
    Mutation::HeadBeforeRecords,
];

pub const COVERAGE: &[&str] = &[
    "power_loss",
    "power_after_ack",
    "power_dropped",
    "power_torn",
    "power_reordered",
    "content_inline",
    "content_whole_new",
    "content_same",
    "content_chunks",
    "chunk_known",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::AckBeforeSync => "ack_before_sync",
            Self::ResumeTrustsTornTail => "resume_trusts_torn_tail",
            Self::HeadBeforeRecords => "head_before_records",
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::AckBeforeSync | Self::ResumeTrustsTornTail | Self::HeadBeforeRecords => {
                Invariant::D10
            }
        }
    }
}

const LABEL: &str = "write_set_disk";
const REORDER_PPM: u64 = PPM / 2;
const SWAP_PPM: u64 = PPM / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub table: u8,
    pub a: u64,
    pub b: u64,
}

#[derive(Clone)]
struct Write {
    key: Key,
    before: Option<Arc<Vec<u8>>>,
}

#[derive(Clone)]
struct Event {
    put: Option<Write>,
    unsynced: Vec<Write>,
    acked: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loss {
    pub at: usize,
    pub events: usize,
    pub unsynced: usize,
    pub dropped: usize,
    pub torn: bool,
    pub reordered: bool,
}

#[derive(Clone)]
pub struct Disk {
    state: BTreeMap<Key, Arc<Vec<u8>>>,
    unsynced: Vec<Write>,
    acked: usize,
    seed: u64,
    rng: Rng,
    lazy: bool,
    trust: bool,
    journal: Option<Vec<Event>>,
    held: u64,
    pub written: u64,
    pub syncs: u64,
}

impl Disk {
    pub fn new(seed: u64, mutation: WriteSetMutation) -> Self {
        Self {
            state: BTreeMap::new(),
            unsynced: Vec::new(),
            acked: 0,
            seed,
            rng: Rng::derive(seed, LABEL),
            lazy: mutation == WriteSetMutation::Disk(Mutation::AckBeforeSync),
            trust: mutation == WriteSetMutation::Disk(Mutation::ResumeTrustsTornTail),
            journal: None,
            held: 0,
            written: 0,
            syncs: 0,
        }
    }

    fn event(&mut self, put: Option<Write>) {
        if let Some(journal) = &mut self.journal {
            journal.push(Event {
                put,
                unsynced: self.unsynced.clone(),
                acked: self.acked,
            });
        }
    }

    pub fn put(&mut self, key: Key, value: Vec<u8>) {
        self.written += value.len() as u64;
        let before = self.state.get(&key).cloned();
        self.event(Some(Write {
            key,
            before: before.clone(),
        }));
        self.held += value.len() as u64;
        if let Some(old) = self.state.insert(key, Arc::new(value)) {
            self.held -= old.len() as u64;
        }
        self.unsynced.push(Write { key, before });
    }

    pub fn remove(&mut self, key: Key) {
        let Some(before) = self.state.remove(&key) else {
            return;
        };
        self.held -= before.len() as u64;
        self.event(Some(Write {
            key,
            before: Some(Arc::clone(&before)),
        }));
        self.unsynced.push(Write {
            key,
            before: Some(before),
        });
    }

    pub fn sync(&mut self) {
        self.event(None);
        if self.lazy {
            self.unsynced.drain(..self.acked);
            self.acked = self.unsynced.len();
        } else {
            self.unsynced.clear();
        }
        self.syncs += 1;
    }

    fn restore(&mut self, write: Write) {
        let undone = match write.before {
            Some(value) => {
                self.held += value.len() as u64;
                self.state.insert(write.key, value)
            }
            None => self.state.remove(&write.key),
        };
        if let Some(old) = undone {
            self.held -= old.len() as u64;
        }
    }

    pub fn lose(&mut self) -> Loss {
        let mut writes = std::mem::take(&mut self.unsynced);
        self.acked = 0;
        let mut loss = Loss {
            unsynced: writes.len(),
            ..Loss::default()
        };
        if writes.is_empty() {
            return loss;
        }
        if self.rng.chance(REORDER_PPM) {
            for at in 1..writes.len() {
                let (left, right) = (writes[at - 1].key, writes[at].key);
                if left.table == right.table && left != right && self.rng.chance(SWAP_PPM) {
                    writes.swap(at - 1, at);
                    loss.reordered = true;
                }
            }
        }
        let keep = usize::try_from(self.rng.below(writes.len() as u64 + 1))
            .expect("a write count fits in usize");
        let dropped = writes.split_off(keep);
        loss.dropped = dropped.len();
        for write in dropped.into_iter().rev() {
            self.restore(write);
        }
        let Some(last) = writes.pop() else {
            return loss;
        };
        let value = Arc::make_mut(
            self.state
                .get_mut(&last.key)
                .expect("a kept write is in the state"),
        );
        let tear = usize::try_from(self.rng.below(value.len() as u64 + 1))
            .expect("a value length fits in usize");
        if tear < value.len() {
            loss.torn = true;
            for byte in &mut value[tear..] {
                *byte ^= u8::try_from(self.rng.range(1, u64::from(u8::MAX)))
                    .expect("a byte range fits in a byte");
            }
            if !self.trust {
                self.restore(last);
            }
        }
        loss
    }

    pub fn mark(&mut self) {
        self.journal = Some(Vec::new());
    }

    pub fn power(&mut self, salt: u64) -> Loss {
        self.rng = Rng::derive(self.seed ^ salt, LABEL);
        let mut journal = self.journal.take().unwrap_or_default();
        let events = journal.len();
        let at = usize::try_from(self.rng.below(events as u64 + 1))
            .expect("an event count fits in usize");
        let mut back = journal.split_off(at);
        if let Some(first) = back.first() {
            self.unsynced = first.unsynced.clone();
            self.acked = first.acked;
        }
        while let Some(event) = back.pop() {
            if let Some(write) = event.put {
                self.restore(write);
            }
        }
        Loss {
            at,
            events,
            ..self.lose()
        }
    }

    pub fn get(&self, key: &Key) -> Option<&[u8]> {
        self.state.get(key).map(|value| value.as_slice())
    }

    pub fn table(&self, table: u8, from: u64) -> impl DoubleEndedIterator<Item = (&Key, &Vec<u8>)> {
        self.state
            .range(
                Key {
                    table,
                    a: from,
                    b: 0,
                }..Key {
                    table,
                    a: u64::MAX,
                    b: u64::MAX,
                },
            )
            .map(|(key, value)| (key, &**value))
    }

    pub const fn bytes(&self) -> u64 {
        self.held
    }
}

pub struct Append<'a> {
    pub epoch: u64,
    pub seq: u64,
    pub root: bool,
    pub gate: &'a [u8],
    pub chunks: &'a [Chunk],
}

pub fn bodies(store: &mut dyn Store, live: &mut Live) -> Result<(), Crashed> {
    let hashes: Vec<_> = live
        .entries
        .iter()
        .flat_map(|(_, entry)| match entry {
            Entry::Input { content, .. }
            | Entry::Result { content, .. }
            | Entry::Summary { content } => match content {
                Content::Chunks { refs, .. } => refs.iter().map(|(hash, _)| *hash).collect(),
                Content::Inline(_) | Content::Same { .. } | Content::Workspace { .. } => Vec::new(),
            },
            _ => Vec::new(),
        })
        .collect();
    for hash in hashes {
        if live.chunks.contains_key(&hash) {
            continue;
        }
        if let Some(body) = store.chunk(&hash)? {
            live.chunks.insert(hash, body);
        }
    }
    Ok(())
}

pub fn power(run: &mut Run, store: &dyn Store, live: &Live, append: &Append<'_>) {
    if !resume::sampled(append.seq) && append.chunks.is_empty() {
        return;
    }
    let Some(gate) = record::decode(append.gate, run.key) else {
        return;
    };
    let mut fork = store.fork();
    fork.disk().mark();
    let answer = fork.append(
        append.epoch,
        append.seq,
        append.root,
        append.gate,
        append.chunks,
    );
    if answer != Ok(Appended::Durable) {
        return;
    }
    let loss = fork.disk().power(append.seq);
    fork.crash();
    run.checked(Invariant::D10);
    run.cover("power_loss");
    let acked = loss.at == loss.events;
    if acked {
        run.cover("power_after_ack");
    }
    if loss.dropped > 0 {
        run.cover("power_dropped");
    }
    if loss.torn {
        run.cover("power_torn");
    }
    if loss.reordered {
        run.cover("power_reordered");
    }
    run.count("power_losses", 1);
    let Ok(mut resumed) = resume::resume(fork.as_mut(), run) else {
        run.fail(
            Invariant::D10,
            "a resume after power loss crashed with no fault armed".to_owned(),
        );
        return;
    };
    let _ = bodies(fork.as_mut(), &mut resumed.live);
    let got = render::bare(run, &resumed.live);
    let mut before = live.clone();
    let _ = bodies(fork.as_mut(), &mut before);
    let mut next = before.clone();
    next.apply(append.seq, gate);
    next.chunks.extend(
        append
            .chunks
            .iter()
            .map(|chunk| (chunk.hash, chunk.body.clone())),
    );
    let kept = resumed.head.last == append.seq && got == render::bare(run, &next);
    let lost = resumed.head.last + 1 == append.seq && got == render::bare(run, &before);
    if resumed.torn > 0 {
        run.fail(
            Invariant::D10,
            format!(
                "resume after power loss at disk event {} of {} met {} torn gates at or below head {}",
                loss.at, loss.events, resumed.torn, resumed.head.last
            ),
        );
    } else if acked && !kept {
        run.fail(
            Invariant::D10,
            format!(
                "gate {} was answered durable but power loss after the answer left head {}",
                append.seq, resumed.head.last
            ),
        );
    } else if !kept && !lost {
        run.fail(
            Invariant::D10,
            format!(
                "power loss at disk event {} of {} during gate {} (reordered {}) left head {} over a live context that is neither before nor after it",
                loss.at, loss.events, append.seq, loss.reordered, resumed.head.last
            ),
        );
    }
}
