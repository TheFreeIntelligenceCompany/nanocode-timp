use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::Atom;

pub trait RowSource: Send + Sync {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool;

    fn read_many(
        &self,
        keys: &[&[u8]],
        lens: &[usize],
        sink: &mut (dyn FnMut(usize, Vec<u8>) + Send),
    ) -> bool {
        for (idx, (&key, &len)) in keys.iter().zip(lens.iter()).enumerate() {
            let mut buf = vec![0; len];
            if !self.read(key, &mut buf) {
                return false;
            }
            sink(idx, buf);
        }
        true
    }
}

enum Kept {
    Held(Arc<Vec<u8>>),
    External(crate::ExternalBlob),
}

pub(crate) struct RowPart {
    rows: Arc<Rows>,
    key: Vec<u8>,
    len: usize,
    check: Option<RowCheck>,
    kept: OnceLock<Kept>,
}

pub type RowCheck = (u64, u64, fn(&[u8], u64) -> u64);

pub struct Rows {
    id: u64,
    source: Arc<dyn RowSource>,
    live: Atom<BTreeMap<Vec<u8>, Vec<Weak<RowPart>>>>,
}

const CACHE_BYTES: usize = 4 << 20;

#[derive(Clone)]
struct Cached {
    rows: u64,
    key: Vec<u8>,
    body: Arc<Vec<u8>>,
    verified: Option<(u64, u64)>,
}

static NEXT_ROWS: AtomicU64 = AtomicU64::new(1);
std::thread_local! {
    static ROW_PARTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
static ROW_LOADS: AtomicU64 = AtomicU64::new(0);
static SQL_ROWS: OnceLock<Arc<Rows>> = OnceLock::new();

fn row_cache() -> &'static Atom<VecDeque<Cached>> {
    static CACHE: OnceLock<Atom<VecDeque<Cached>>> = OnceLock::new();
    CACHE.get_or_init(|| Atom::new(VecDeque::new()))
}

pub fn install_row_source(source: Arc<dyn RowSource>) {
    let _ = SQL_ROWS.set(Rows::new(source));
}

#[must_use]
pub fn row_source() -> Option<&'static Arc<Rows>> {
    SQL_ROWS.get()
}

#[must_use]
pub fn row_parts() -> u64 {
    ROW_PARTS.get()
}

#[must_use]
pub fn row_loads() -> u64 {
    ROW_LOADS.load(Ordering::Relaxed)
}

fn cached(rows: u64, key: &[u8]) -> Option<(Arc<Vec<u8>>, Option<(u64, u64)>)> {
    row_cache().update(|cache| {
        let at = cache
            .iter()
            .position(|entry| entry.rows == rows && entry.key == key)?;
        let entry = cache.remove(at)?;
        let body = Arc::clone(&entry.body);
        let verified = entry.verified;
        cache.push_back(entry);
        Some((body, verified))
    })
}

fn cache(rows: u64, key: &[u8], body: &Arc<Vec<u8>>, verified: Option<(u64, u64)>) {
    row_cache().update(|cache| {
        cache.retain(|entry| !(entry.rows == rows && entry.key == key));
        cache.push_back(Cached {
            rows,
            key: key.to_vec(),
            body: Arc::clone(body),
            verified,
        });
        let mut total: usize = cache.iter().map(|entry| entry.body.len()).sum();
        while total > CACHE_BYTES && cache.len() > 1 {
            if let Some(entry) = cache.pop_front() {
                total -= entry.body.len();
            }
        }
    });
}

fn forget(rows: u64, key: &[u8]) {
    row_cache().update(|cache| {
        cache.retain(|entry| !(entry.rows == rows && entry.key == key));
    });
}

fn forget_prefix(rows: u64, prefix: &[u8]) {
    row_cache().update(|cache| {
        cache.retain(|entry| !(entry.rows == rows && entry.key.starts_with(prefix)));
    });
}

impl Rows {
    #[must_use]
    pub fn new(source: Arc<dyn RowSource>) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_ROWS.fetch_add(1, Ordering::Relaxed),
            source,
            live: Atom::new(BTreeMap::new()),
        })
    }

    pub(crate) fn part(self: &Arc<Self>, key: Vec<u8>, len: usize) -> Arc<RowPart> {
        self.part_checked(key, len, None)
    }

    pub(crate) fn part_checked(
        self: &Arc<Self>,
        key: Vec<u8>,
        len: usize,
        check: Option<RowCheck>,
    ) -> Arc<RowPart> {
        let part = Arc::new(RowPart {
            rows: Arc::clone(self),
            key: key.clone(),
            len,
            check,
            kept: OnceLock::new(),
        });
        self.live.update(|live| {
            let parts = live.entry(key.clone()).or_default();
            parts.retain(|part| part.strong_count() > 0);
            parts.push(Arc::downgrade(&part));
        });
        ROW_PARTS.set(ROW_PARTS.get() + 1);
        part
    }

    pub fn retire(&self, key: &[u8]) {
        let parts = self.live.update(|live| live.remove(key));
        for part in parts.into_iter().flatten() {
            if let Some(part) = part.upgrade() {
                part.keep();
            }
        }
        forget(self.id, key);
    }

    pub fn retire_prefix(&self, prefix: &[u8]) {
        let keys: Vec<Vec<u8>> = self.live.read(|live| {
            live.range(prefix.to_vec()..)
                .take_while(|(key, _)| key.starts_with(prefix))
                .map(|(key, _)| key.clone())
                .collect()
        });
        for key in keys {
            self.retire(&key);
        }
        forget_prefix(self.id, prefix);
    }

    #[must_use]
    pub fn unretired(&self) -> Vec<Vec<u8>> {
        self.live.read(|live| {
            live.iter()
                .filter(|(_, parts)| {
                    parts
                        .iter()
                        .any(|part| part.upgrade().is_some_and(|part| part.kept.get().is_none()))
                })
                .map(|(key, _)| key.clone())
                .collect()
        })
    }

    fn load(&self, key: &[u8], len: usize, check: Option<RowCheck>) -> Option<Arc<Vec<u8>>> {
        if let Some((body, verified)) = cached(self.id, key) {
            if body.len() != len {
                return None;
            }
            if let Some((seed, expected, hash)) = check
                && verified != Some((seed, expected))
                && hash(&body, seed) != expected
            {
                return None;
            }
            return Some(body);
        }
        let mut body = vec![0; len];
        if !self.source.read(key, &mut body) {
            return None;
        }
        let verified = if let Some((seed, expected, hash)) = check {
            if hash(&body, seed) != expected {
                return None;
            }
            Some((seed, expected))
        } else {
            None
        };
        ROW_LOADS.fetch_add(1, Ordering::Relaxed);
        let body = Arc::new(body);
        cache(self.id, key, &body, verified);
        Some(body)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn load_many(
        &self,
        reqs: &[(&[u8], usize, Option<RowCheck>)],
    ) -> Vec<Option<Arc<Vec<u8>>>> {
        let mut out: Vec<Option<Arc<Vec<u8>>>> = vec![None; reqs.len()];
        let mut miss_idx = Vec::new();
        let mut miss_keys = Vec::new();
        let mut miss_lens = Vec::new();
        for (idx, &(key, len, check)) in reqs.iter().enumerate() {
            if let Some((body, verified)) = cached(self.id, key)
                && body.len() == len
            {
                let ok = match check {
                    Some((seed, expected, hash)) => {
                        verified == Some((seed, expected)) || hash(&body, seed) == expected
                    }
                    None => true,
                };
                if ok {
                    out[idx] = Some(body);
                    continue;
                }
            }
            miss_idx.push(idx);
            miss_keys.push(key);
            miss_lens.push(len);
        }
        if miss_idx.is_empty() {
            return out;
        }
        let mut fetched: Vec<Option<Vec<u8>>> = vec![None; miss_idx.len()];
        let ok = self
            .source
            .read_many(&miss_keys, &miss_lens, &mut |at, buf| {
                if at < fetched.len() {
                    fetched[at] = Some(buf);
                }
            });
        if !ok {
            return out;
        }
        for (at, maybe) in fetched.into_iter().enumerate() {
            let Some(bytes) = maybe else {
                continue;
            };
            let idx = miss_idx[at];
            let (_, len, check) = reqs[idx];
            if bytes.len() != len {
                continue;
            }
            if let Some((seed, expected, hash)) = check
                && hash(&bytes, seed) != expected
            {
                continue;
            }
            ROW_LOADS.fetch_add(1, Ordering::Relaxed);
            out[idx] = Some(Arc::new(bytes));
        }
        out
    }
}

pub enum FrameSlice {
    Vec(Arc<Vec<u8>>, std::ops::Range<usize>),
    Slice(Arc<[u8]>, std::ops::Range<usize>),
    Owned(Vec<u8>),
}

impl FrameSlice {
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Vec(buf, range) => &buf[range.clone()],
            Self::Slice(buf, range) => &buf[range.clone()],
            Self::Owned(buf) => buf.as_slice(),
        }
    }
}

impl AsRef<[u8]> for FrameSlice {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl RowPart {
    fn keep(&self) {
        if self.kept.get().is_some() {
            return;
        }
        let Some(body) = self.rows.load(&self.key, self.len, self.check) else {
            return;
        };
        let kept = match crate::external_put_uncompressed_raw(&body) {
            Some(blob) => Kept::External(blob),
            None => Kept::Held(body),
        };
        let _ = self.kept.set(kept);
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn has_kept(&self) -> bool {
        self.kept.get().is_some()
    }

    pub(crate) fn rows_ref(&self) -> &Arc<Rows> {
        &self.rows
    }

    pub(crate) fn meta(&self) -> (&[u8], usize, Option<RowCheck>) {
        (&self.key, self.len, self.check)
    }

    pub(crate) fn read_at(&self, at: usize, out: &mut [u8]) -> bool {
        let Some(end) = at.checked_add(out.len()).filter(|end| *end <= self.len) else {
            return false;
        };
        match self.kept.get() {
            Some(Kept::Held(bytes)) => {
                out.copy_from_slice(&bytes[at..end]);
                true
            }
            Some(Kept::External(blob)) => blob.read_at(at, out),
            None => match self.rows.load(&self.key, self.len, self.check) {
                Some(body) => {
                    out.copy_from_slice(&body[at..end]);
                    true
                }
                None => false,
            },
        }
    }
}

impl Drop for RowPart {
    fn drop(&mut self) {
        let removed = self.rows.live.update(|live| {
            if let Some(parts) = live.get_mut(&self.key) {
                parts.retain(|part| part.strong_count() > 0);
                if parts.is_empty() {
                    live.remove(&self.key);
                    return true;
                }
            }
            false
        });
        if removed {
            forget(self.rows.id, &self.key);
        }
    }
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Rows")
            .field("id", &self.id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn xor_hash(bytes: &[u8], seed: u64) -> u64 {
        let mut h = seed;
        for &b in bytes {
            h = h.rotate_left(7) ^ u64::from(b);
        }
        h
    }

    #[test]
    fn row_part_checked_lazy_reads_and_rejects_corrupt_chunk() {
        let reads = Arc::new(AtomicUsize::new(0));
        let payload = b"0123456789abcdef_lazy_chunk_payload".to_vec();
        let expected = xor_hash(&payload, 42);
        let stored = Arc::new(Mutex::new(payload.clone()));

        struct TestSource {
            reads: Arc<AtomicUsize>,
            stored: Arc<Mutex<Vec<u8>>>,
        }

        impl RowSource for TestSource {
            fn read(&self, _key: &[u8], out: &mut [u8]) -> bool {
                self.reads.fetch_add(1, Ordering::Relaxed);
                let bytes = self.stored.lock().unwrap();
                if bytes.len() != out.len() {
                    return false;
                }
                out.copy_from_slice(&bytes);
                true
            }
        }

        let rows = Rows::new(Arc::new(TestSource {
            reads: Arc::clone(&reads),
            stored: Arc::clone(&stored),
        }));

        let mut pages = crate::Pages::new(payload.len());
        pages.row_checked(
            0,
            payload.len(),
            &rows,
            b"chunk-0".to_vec(),
            Some((42, expected, xor_hash)),
        );
        assert_eq!(
            reads.load(Ordering::Relaxed),
            0,
            "binding a checked row must be lazy"
        );

        let slice = pages.read(10..22).expect("valid checked chunk reads");
        assert_eq!(&slice, &payload[10..22]);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        // Corrupt the backing row and retire cached copy: checksum verification must reject it.
        rows.retire(b"chunk-0");
        stored.lock().unwrap()[0] ^= 0xff;
        let mut bad_pages = crate::Pages::new(payload.len());
        bad_pages.row_checked(
            0,
            payload.len(),
            &rows,
            b"chunk-0".to_vec(),
            Some((42, expected, xor_hash)),
        );
        assert!(
            bad_pages.read(0..8).is_none(),
            "corrupted chunk must fail checksum"
        );
    }
}
