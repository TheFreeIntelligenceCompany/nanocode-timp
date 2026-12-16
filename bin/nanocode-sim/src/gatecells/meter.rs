use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{
    ChunkKey, ChunkSink, Encoded, GateError, GateStore, Hash, Head, LiveSink, MemoryGates, Opened,
    OpenedLive, PlainGate, Session, SnapshotRows, SnapshotSink, Tip,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Reads {
    pub(super) calls: u64,
    pub(super) bytes: u64,
}

impl Reads {
    pub(super) fn since(self, before: Self) -> Self {
        Self {
            calls: self.calls - before.calls,
            bytes: self.bytes - before.bytes,
        }
    }
}

pub(super) struct GateMeter {
    inner: Arc<MemoryGates>,
    calls: AtomicU64,
    bytes: AtomicU64,
}

impl GateMeter {
    pub(super) fn new(inner: Arc<MemoryGates>) -> Self {
        Self {
            inner,
            calls: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    pub(super) fn reads(&self) -> Reads {
        Reads {
            calls: self.calls.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
        }
    }

    fn call(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }

    fn read(&self, bytes: usize) {
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

struct Live<'s> {
    sink: &'s mut dyn LiveSink,
    bytes: &'s AtomicU64,
}

impl Live<'_> {
    fn read(&self, bytes: usize) {
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

impl LiveSink for Live<'_> {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.sink.head(head)
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.read(record.len());
        self.sink.gate(seq, record)
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.read(body.len());
        self.sink.template(digest, body)
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.read(body.len());
        self.sink.chunk(key, body)
    }

    fn gate_plain(&mut self, seq: u64, gate: &PlainGate) -> Result<(), StoreError> {
        self.read(gate.record()?.len());
        self.sink.gate_plain(seq, gate)
    }
}

struct Chunks<'s> {
    sink: &'s mut dyn ChunkSink,
    bytes: &'s AtomicU64,
}

impl ChunkSink for Chunks<'_> {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
        self.sink.chunk(key, body)
    }
}

struct Rows<'s> {
    sink: &'s mut dyn SnapshotSink,
    bytes: &'s AtomicU64,
}

impl SnapshotSink for Rows<'_> {
    fn row(&mut self, key: &[u8], body: &[u8]) -> Result<(), StoreError> {
        self.bytes
            .fetch_add((key.len() + body.len()) as u64, Ordering::Relaxed);
        self.sink.row(key, body)
    }

    fn rows(&mut self, rows: &Arc<nanocode_sync::Rows>, prefix: &[u8]) {
        self.sink.rows(rows, prefix);
    }

    fn lazy_rows(
        &mut self,
        rows: &Arc<nanocode_sync::Rows>,
        prefix: &[u8],
    ) -> Option<Vec<Vec<u8>>> {
        self.sink.lazy_rows(rows, prefix)
    }
}

impl GateStore for GateMeter {
    fn keeps_records(&self) -> bool {
        self.inner.keeps_records()
    }

    fn put_record<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_record(session, body)
    }

    fn put_record_fenced<'a>(
        &'a self,
        session: &'a Session,
        epoch: u64,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_record_fenced(session, epoch, body)
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(async move {
            self.call();
            let records = self.inner.records().await?;
            self.read(records.iter().map(|(key, body)| key.len() + body.len()).sum());
            Ok(records)
        })
    }

    fn keeps_snapshots(&self) -> bool {
        self.inner.keeps_snapshots()
    }

    fn last_stored_bytes(&self, session: &Session) -> Option<u64> {
        self.inner.last_stored_bytes(session)
    }

    fn reads_snapshots(&self) -> bool {
        self.inner.reads_snapshots()
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        self.inner.next_epoch(current)
    }

    fn claim_and_append<'a>(
        &'a self,
        session: &'a Session,
        expected: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner
            .claim_and_append(session, expected, gate, templates, uploads)
    }

    fn open_live<'a>(
        &'a self,
        session: &'a Session,
        snapshot: &'a mut dyn SnapshotSink,
        live: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<OpenedLive, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut rows = Rows {
                sink: snapshot,
                bytes: &self.bytes,
            };
            let mut live = Live {
                sink: live,
                bytes: &self.bytes,
            };
            self.inner.open_live(session, &mut rows, &mut live).await
        })
    }

    fn put_snapshot<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_snapshot(session, body)
    }

    fn snapshot<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            self.call();
            let body = self.inner.snapshot(session).await?;
            self.read(body.as_ref().map_or(0, Vec::len));
            Ok(body)
        })
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        write: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.inner.put_snapshot_rows(session, write)
    }

    fn snapshot_rows<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.call();
            let mut rows = Rows {
                sink,
                bytes: &self.bytes,
            };
            self.inner.snapshot_rows(session, &mut rows).await
        })
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut rows = Rows {
                sink,
                bytes: &self.bytes,
            };
            self.inner.snapshot_rows_and_tip(session, &mut rows).await
        })
    }

    fn keeps_cells(&self) -> bool {
        self.inner.keeps_cells()
    }

    fn put_cells<'a>(
        &'a self,
        session: &'a Session,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_cells(session, body)
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_cells_many(entries)
    }

    fn cells<'a>(
        &'a self,
        session: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            self.call();
            let body = self.inner.cells(session).await?;
            self.read(body.as_ref().map_or(0, Vec::len));
            Ok(body)
        })
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(async move {
            self.call();
            let bodies = self.inner.cells_many(sessions).await?;
            self.read(bodies.iter().flatten().map(Vec::len).sum());
            Ok(bodies)
        })
    }

    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            self.call();
            self.inner.tip(session).await
        })
    }

    fn open<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut live = Live {
                sink,
                bytes: &self.bytes,
            };
            self.inner.open(session, &mut live).await
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner.append(session, head, gate)
    }

    fn append_templated<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner
            .append_templated(session, head, gate, templates, uploads)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut live = Live {
                sink,
                bytes: &self.bytes,
            };
            self.inner.live(session, &mut live).await
        })
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut live = Live {
                sink,
                bytes: &self.bytes,
            };
            self.inner.live_after(session, after, &mut live).await
        })
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut live = Live {
                sink,
                bytes: &self.bytes,
            };
            self.inner
                .live_range(session, after, until, &mut live)
                .await
        })
    }

    fn gates_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        limit: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            self.call();
            let mut live = Live {
                sink,
                bytes: &self.bytes,
            };
            self.inner
                .gates_after(session, after, limit, &mut live)
                .await
        })
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(async move {
            self.call();
            self.inner.session_tips().await
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.call();
            let mut chunks = Chunks {
                sink,
                bytes: &self.bytes,
            };
            self.inner.chunks(session, keys, &mut chunks).await
        })
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            self.call();
            let body = self.inner.template(digest).await?;
            self.read(body.as_ref().map_or(0, Vec::len));
            Ok(body)
        })
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}
