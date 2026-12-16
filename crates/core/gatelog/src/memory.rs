use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_sync::{Atom, OrdMap};

use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Session, SnapshotRows, SnapshotSink,
    Tip, check,
};
use crate::wire::{Encoded, FRAME_HASH, GateChunks, Hash};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Fault {
    None,
    Before,
    After,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meter {
    pub appends: u64,
    pub gate_bytes: u64,
    pub chunk_rows: u64,
    pub chunk_bytes: u64,
    pub templates: u64,
    pub template_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reads {
    pub gates: u64,
    pub gate_bytes: u64,
    pub chunks: u64,
    pub chunk_bytes: u64,
    pub tips: u64,
}

#[derive(Clone)]
struct Stored {
    hash: Hash,
    body: Arc<[u8]>,
}

#[derive(Clone, Default)]
struct Memory {
    heads: OrdMap<u64, Tip>,
    names: OrdMap<u64, String>,
    gates: OrdMap<(u64, u64), Arc<[u8]>>,
    chunks: OrdMap<(u64, u64, u32), Stored>,
    templates: OrdMap<Hash, Arc<[u8]>>,
    records: OrdMap<String, Arc<[u8]>>,
    snapshots: OrdMap<String, Arc<[u8]>>,
    snapshot_rows: OrdMap<(String, Vec<u8>), Arc<[u8]>>,
    cells: OrdMap<String, Arc<[u8]>>,
    meter: Meter,
}

#[derive(Default)]
pub struct MemoryGates {
    memory: Arc<Atom<Memory>>,
    rows: std::sync::OnceLock<Arc<nanocode_sync::Rows>>,
    fault: AtomicU8,
    read_gates: AtomicU64,
    read_gate_bytes: AtomicU64,
    read_chunks: AtomicU64,
    read_chunk_bytes: AtomicU64,
    unkept: bool,
    read_tips: AtomicU64,
}

impl MemoryGates {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn without_snapshots() -> Self {
        Self {
            unkept: true,
            ..Self::default()
        }
    }

    pub fn fault_next(&self, fault: Fault) {
        self.fault.store(fault as u8, Ordering::SeqCst);
    }

    #[must_use]
    pub fn meter(&self) -> Meter {
        self.memory.read(|memory| memory.meter)
    }

    #[must_use]
    pub fn reads(&self) -> Reads {
        Reads {
            gates: self.read_gates.load(Ordering::Relaxed),
            gate_bytes: self.read_gate_bytes.load(Ordering::Relaxed),
            chunks: self.read_chunks.load(Ordering::Relaxed),
            chunk_bytes: self.read_chunk_bytes.load(Ordering::Relaxed),
            tips: self.read_tips.load(Ordering::Relaxed),
        }
    }

    #[must_use]
    pub fn copied(&self) -> Self {
        Self {
            memory: Arc::new(Atom::new(self.memory.read(Clone::clone))),
            unkept: self.unkept,
            ..Self::default()
        }
    }

    fn rows(&self) -> &Arc<nanocode_sync::Rows> {
        self.rows.get_or_init(|| {
            nanocode_sync::Rows::new(Arc::new(MemoryRows(Arc::clone(&self.memory))))
        })
    }

    fn rows_lost(&self, id: &str) {
        let prefix = row_prefix(id);
        let lost = self.memory.read(|memory| {
            self.rows().unretired().iter().any(|key| {
                key.starts_with(&prefix)
                    && !memory
                        .snapshot_rows
                        .contains_key(&(id.to_owned(), key[prefix.len()..].to_vec()))
            })
        });
        if lost {
            crate::sim::row_lost();
        }
    }

    fn take_fault(&self) -> Fault {
        match self.fault.swap(Fault::None as u8, Ordering::SeqCst) {
            byte if byte == Fault::Before as u8 => Fault::Before,
            byte if byte == Fault::After as u8 => Fault::After,
            _ => Fault::None,
        }
    }

    fn claim_now(&self, session: &Session) -> Head {
        self.memory.update(|memory| {
            let tip = memory.heads.get(&session.key()).copied().unwrap_or(Tip {
                head: Head::default(),
                check: None,
            });
            let head = Head {
                epoch: tip.head.epoch + 1,
                ..tip.head
            };
            memory.names.insert(session.key(), session.id().to_owned());
            memory.heads.insert(
                session.key(),
                Tip {
                    head,
                    check: tip.check,
                },
            );
            head
        })
    }

    /// Appends `gate` at `head`.  With `claimed`, the session's tip must
    /// still be exactly the head the writer read, and the claim that bumps
    /// its epoch lands with the gate, so a writer that read an older head
    /// is refused without fencing the writer that moved it.
    fn append_now(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
        claimed: Option<Head>,
    ) -> Result<Head, GateError> {
        let fault = self.take_fault();
        if fault == Fault::Before {
            return Err(GateError::Uncertain);
        }
        let seq = gate.header.seq;
        let key = session.key();
        let next = head.after(gate.header.kind, seq);
        let committed = self.memory.modify(|memory| {
            let tip = match (memory.heads.get(&key).copied(), claimed) {
                (Some(tip), _) => tip,
                (None, Some(_)) => Tip {
                    head: Head::default(),
                    check: None,
                },
                (None, None) => {
                    return Err(GateError::Backend(StoreError::NotCommitted(
                        "the session was never claimed".to_owned(),
                    )));
                }
            };
            let epoch = claimed.map_or(head.epoch, |read| read.epoch);
            if claimed.is_some_and(|read| tip.head.root != read.root)
                || tip.head.epoch != epoch
                || tip.head.last != head.last
                || seq != head.next()
            {
                return Err(GateError::Fenced { head: tip.head });
            }
            if claimed.is_some() {
                memory.names.insert(key, session.id().to_owned());
            }
            if gate.header.epoch != head.epoch {
                return Err(GateError::Fenced { head: tip.head });
            }
            memory
                .gates
                .insert((key, seq), Arc::from(gate.bytes.as_slice()));
            for (ord, row) in gate.chunks.iter().enumerate() {
                let ord = u32::try_from(ord).map_err(|_| {
                    GateError::Backend(StoreError::Backend("too many chunk rows".to_owned()))
                })?;
                memory.chunks.insert(
                    (key, seq, ord),
                    Stored {
                        hash: row.hash,
                        body: Arc::from(row.body.as_slice()),
                    },
                );
                memory.meter.chunk_rows += 1;
                memory.meter.chunk_bytes += row.body.len() as u64;
            }
            memory.heads.insert(
                key,
                Tip {
                    head: next,
                    check: check(&gate.bytes),
                },
            );
            memory.meter.appends += 1;
            memory.meter.gate_bytes += gate.bytes.len() as u64;
            Ok(next)
        })?;
        if fault == Fault::After {
            return Err(GateError::Uncertain);
        }
        Ok(committed)
    }

    fn live_now(
        &self,
        session: &Session,
        after: u64,
        until: u64,
        include_history: bool,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let key = session.key();
        let memory = self.memory.get();
        let tip =
            memory.heads.get(&key).copied().ok_or_else(|| {
                StoreError::NotCommitted("the session was never claimed".to_owned())
            })?;
        sink.head(tip.head)?;
        let first = if include_history {
            after.saturating_add(1)
        } else {
            tip.head.first().max(after.saturating_add(1))
        };
        let last = tip.head.last.min(until);
        if first > last {
            return Ok(tip.head);
        }
        for ((_, seq), record) in memory.gates.range((key, first)..=(key, last)) {
            self.read_gates.fetch_add(1, Ordering::Relaxed);
            self.read_gate_bytes
                .fetch_add(record.len() as u64, Ordering::Relaxed);
            sink.gate(*seq, record)?;
        }
        Ok(tip.head)
    }

    fn chunks_now(
        &self,
        session: &Session,
        keys: &[ChunkKey],
        sink: &mut dyn ChunkSink,
    ) -> Result<(), StoreError> {
        let memory = self.memory.get();
        let missing = || StoreError::NotCommitted("a chunk row is missing".to_owned());
        let mut framed: BTreeMap<u64, GateChunks<'_>> = BTreeMap::new();
        for chunk in keys {
            let first = memory
                .chunks
                .get(&(session.key(), chunk.seq, 0))
                .ok_or_else(missing)?;
            let (hash, body) = if first.hash == FRAME_HASH {
                if !framed.contains_key(&chunk.seq) {
                    self.read_chunks.fetch_add(1, Ordering::Relaxed);
                    self.read_chunk_bytes
                        .fetch_add(first.body.len() as u64, Ordering::Relaxed);
                    let gate = GateChunks::framed(&first.body)
                        .map_err(|error| StoreError::Backend(error.to_string()))?;
                    framed.insert(chunk.seq, gate);
                }
                framed
                    .get(&chunk.seq)
                    .and_then(|gate| gate.get(usize::try_from(chunk.ord).ok()?))
                    .ok_or_else(missing)?
            } else {
                let stored = memory
                    .chunks
                    .get(&(session.key(), chunk.seq, chunk.ord))
                    .ok_or_else(missing)?;
                self.read_chunks.fetch_add(1, Ordering::Relaxed);
                self.read_chunk_bytes
                    .fetch_add(stored.body.len() as u64, Ordering::Relaxed);
                (stored.hash, &stored.body[..])
            };
            if hash != chunk.hash {
                return Err(StoreError::Backend(
                    "a chunk row holds another hash".to_owned(),
                ));
            }
            sink.chunk(*chunk, body)?;
        }
        Ok(())
    }
}

impl GateStore for MemoryGates {
    fn keeps_records(&self) -> bool {
        true
    }

    fn put_record<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.memory.update(|memory| {
                memory
                    .records
                    .insert(session.id().to_owned(), Arc::from(body));
            });
            Ok(())
        })
    }

    fn put_record_fenced<'a>(
        &'a self,
        session: &'a Session,
        epoch: u64,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let current_epoch = self.memory.read(|memory| {
                memory
                    .heads
                    .get(&session.key())
                    .map(|h| h.head.epoch)
                    .unwrap_or(0)
            });
            if current_epoch != 0 && current_epoch != epoch {
                return Err(StoreError::NotCommitted(format!(
                    "record write fenced: epoch {epoch} != current {current_epoch}"
                )));
            }
            self.memory.update(|memory| {
                memory
                    .records
                    .insert(session.id().to_owned(), Arc::from(body));
            });
            Ok(())
        })
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(async move {
            Ok(self.memory.read(|memory| {
                memory
                    .records
                    .iter()
                    .map(|(id, body)| (id.clone(), body.to_vec()))
                    .collect()
            }))
        })
    }

    fn keeps_snapshots(&self) -> bool {
        !self.unkept
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.memory.update(|memory| {
                memory
                    .snapshots
                    .insert(session.id().to_owned(), Arc::from(body));
            });
            Ok(())
        })
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .memory
                .read(|memory| memory.snapshots.get(session.id()).map(|body| body.to_vec())))
        })
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if self.unkept {
                return Ok(false);
            }
            let id = session.id().to_owned();
            if crate::sim::retires_rows() {
                let rows = self.rows();
                let prefix = row_prefix(&id);
                if write.cleared {
                    rows.retire_prefix(&prefix);
                }
                for suffix in write
                    .dropped
                    .iter()
                    .chain(write.rows.iter().map(|(suffix, _)| suffix))
                {
                    rows.retire(&[prefix.as_slice(), suffix].concat());
                }
            }
            self.memory.update(|memory| {
                if write.cleared {
                    let held: Vec<_> = memory
                        .snapshot_rows
                        .range((id.clone(), Vec::new())..)
                        .take_while(|((owner, _), _)| *owner == id)
                        .map(|(key, _)| key.clone())
                        .collect();
                    for key in held {
                        memory.snapshot_rows.remove(&key);
                    }
                }
                for suffix in write.dropped {
                    memory.snapshot_rows.remove(&(id.clone(), suffix.clone()));
                }
                memory.snapshots.insert(id.clone(), Arc::from(write.head));
                for (suffix, body) in write.rows {
                    memory.snapshot_rows.insert(
                        (id.clone(), suffix.clone()),
                        Arc::from(body.read().as_ref()),
                    );
                }
            });
            self.rows_lost(&id);
            Ok(true)
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let id = session.id().to_owned();
            let (head, rows) = self.memory.read(|memory| {
                let head = memory.snapshots.get(&id).cloned();
                let rows: Vec<_> = memory
                    .snapshot_rows
                    .range((id.clone(), Vec::new())..)
                    .take_while(|((owner, _), _)| *owner == id)
                    .map(|((_, suffix), body)| (suffix.clone(), Arc::clone(body)))
                    .collect();
                (head, rows)
            });
            if let Some(head) = head {
                sink.row(&[], &head)?;
            }
            sink.rows(self.rows(), &row_prefix(&id));
            for (suffix, body) in rows {
                sink.row(&suffix, &body)?;
            }
            Ok(())
        })
    }

    fn keeps_cells(&self) -> bool {
        true
    }

    fn put_cells<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.memory.update(|memory| {
                memory
                    .cells
                    .insert(session.id().to_owned(), Arc::from(body));
            });
            Ok(())
        })
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if !entries.is_empty() {
                self.memory.update(|memory| {
                    for (session, body) in entries {
                        memory
                            .cells
                            .insert(session.id().to_owned(), Arc::from(*body));
                    }
                });
            }
            Ok(())
        })
    }

    fn cells<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .memory
                .read(|memory| memory.cells.get(session.id()).map(|body| body.to_vec())))
        })
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(async move {
            Ok(self.memory.read(|memory| {
                sessions
                    .iter()
                    .map(|session| memory.cells.get(session.id()).map(|body| body.to_vec()))
                    .collect()
            }))
        })
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move { Ok(self.claim_now(session)) })
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            self.read_tips.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .memory
                .read(|memory| memory.heads.get(&session.key()).copied()))
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move { self.append_now(session, head, gate, None) })
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        current.checked_add(1)
    }

    fn claim_and_append<'a>(
        &'a self,
        session: &'a Session,
        expected: Head,
        gate: &'a Encoded,
        _templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let epoch = expected.epoch.checked_add(1).ok_or_else(|| {
                GateError::Backend(StoreError::Backend("session epoch overflowed".to_owned()))
            })?;
            for (digest, body) in uploads {
                self.put_template(digest, body)
                    .await
                    .map_err(GateError::Backend)?;
            }
            let head = Head { epoch, ..expected };
            self.append_now(session, head, gate, Some(expected))
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move { self.live_now(session, 0, u64::MAX, false, sink) })
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move { self.live_now(session, after, until, false, sink) })
    }

    fn gates_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        limit: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        let until = after.saturating_add(limit);
        Box::pin(async move { self.live_now(session, after, until, true, sink) })
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(async move {
            let tips = self.memory.read(|memory| {
                memory
                    .heads
                    .iter()
                    .filter_map(|(key, tip)| {
                        memory.names.get(key).map(|id| (id.clone(), tip.head.last))
                    })
                    .collect()
            });
            Ok(Some(tips))
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move { self.chunks_now(session, keys, sink) })
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .memory
                .read(|memory| memory.templates.get(digest).map(|body| body.to_vec())))
        })
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.memory.update(|memory| {
                if !memory.templates.contains_key(digest) {
                    memory.templates.insert(*digest, Arc::from(body));
                    memory.meter.templates += 1;
                    memory.meter.template_bytes += body.len() as u64;
                }
            });
            Ok(())
        })
    }
}

fn row_prefix(id: &str) -> Vec<u8> {
    [id.as_bytes(), &[0xff]].concat()
}

struct MemoryRows(Arc<Atom<Memory>>);

impl nanocode_sync::RowSource for MemoryRows {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool {
        let Some(split) = key.iter().position(|byte| *byte == 0xff) else {
            return false;
        };
        let Ok(id) = std::str::from_utf8(&key[..split]) else {
            return false;
        };
        let suffix = key[split + 1..].to_vec();
        self.0.read(
            |memory| match memory.snapshot_rows.get(&(id.to_owned(), suffix)) {
                Some(body) if body.len() == out.len() => {
                    out.copy_from_slice(body);
                    true
                }
                _ => false,
            },
        )
    }
}
