use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

pub trait ExternalStore: Send + Sync {
    fn put(&self, id: u64, bytes: &[u8]) -> bool;

    fn put_uncompressed(&self, id: u64, bytes: &[u8]) -> bool {
        self.put(id, bytes)
    }

    fn get(&self, id: u64) -> Option<Vec<u8>>;

    fn read_at(&self, id: u64, at: usize, out: &mut [u8]) -> bool {
        self.get(id)
            .and_then(|bytes| {
                let end = at.checked_add(out.len())?;
                out.copy_from_slice(bytes.get(at..end)?);
                Some(())
            })
            .is_some()
    }

    fn drop_blob(&self, id: u64);
}

static EXTERNAL_STORE: OnceLock<Arc<dyn ExternalStore>> = OnceLock::new();
static NEXT_BLOB_ID: AtomicU64 = AtomicU64::new(1 << 40);

pub fn install_external_store(store: Arc<dyn ExternalStore>) {
    let _ = EXTERNAL_STORE.set(store);
}

#[must_use]
pub fn external_store() -> Option<&'static Arc<dyn ExternalStore>> {
    EXTERNAL_STORE.get()
}

pub struct ExternalBlob {
    id: u64,
    len: usize,
    store: Arc<dyn ExternalStore>,
}

impl ExternalBlob {
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn read(&self) -> Option<Vec<u8>> {
        self.store.get(self.id)
    }

    #[must_use]
    pub fn read_at(&self, at: usize, out: &mut [u8]) -> bool {
        at.checked_add(out.len()).is_some_and(|end| end <= self.len)
            && self.store.read_at(self.id, at, out)
    }
}

impl std::fmt::Debug for ExternalBlob {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExternalBlob")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for ExternalBlob {
    fn drop(&mut self) {
        self.store.drop_blob(self.id);
    }
}

#[must_use]
pub fn external_put_raw(bytes: &[u8]) -> Option<ExternalBlob> {
    let store = EXTERNAL_STORE.get()?;
    let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    if !store.put(id, bytes) {
        return None;
    }
    Some(ExternalBlob {
        id,
        len: bytes.len(),
        store: Arc::clone(store),
    })
}

#[must_use]
pub fn external_put(bytes: &[u8]) -> Option<Arc<ExternalBlob>> {
    external_put_raw(bytes).map(Arc::new)
}

#[must_use]
pub fn external_put_uncompressed_raw(bytes: &[u8]) -> Option<ExternalBlob> {
    let store = EXTERNAL_STORE.get()?;
    let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    if !store.put_uncompressed(id, bytes) {
        return None;
    }
    Some(ExternalBlob {
        id,
        len: bytes.len(),
        store: Arc::clone(store),
    })
}

#[must_use]
pub fn external_put_uncompressed(bytes: &[u8]) -> Option<Arc<ExternalBlob>> {
    external_put_uncompressed_raw(bytes).map(Arc::new)
}

enum Part {
    Held(Arc<[u8]>),
    External(ExternalBlob),
    Row(Arc<crate::rows::RowPart>),
}

pub struct Pages {
    len: usize,
    parts: Vec<(usize, usize, Part)>,
}

impl Pages {
    #[must_use]
    pub const fn new(len: usize) -> Self {
        Self {
            len,
            parts: Vec::new(),
        }
    }

    pub fn hold(&mut self, at: usize, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.parts
                .push((at, bytes.len(), Part::Held(Arc::from(bytes))));
        }
    }

    pub fn page(&mut self, at: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let part = match external_put_uncompressed_raw(bytes) {
            Some(blob) => Part::External(blob),
            None => Part::Held(Arc::from(bytes)),
        };
        self.parts.push((at, bytes.len(), part));
    }

    pub fn row(&mut self, at: usize, len: usize, rows: &Arc<crate::Rows>, key: Vec<u8>) {
        if len > 0 {
            self.parts.push((at, len, Part::Row(rows.part(key, len))));
        }
    }

    pub fn row_checked(
        &mut self,
        at: usize,
        len: usize,
        rows: &Arc<crate::Rows>,
        key: Vec<u8>,
        check: Option<crate::rows::RowCheck>,
    ) {
        if len > 0 {
            self.parts
                .push((at, len, Part::Row(rows.part_checked(key, len, check))));
        }
    }

    #[must_use]
    pub fn finished(mut self) -> Option<Self> {
        crate::sort::sort_unstable_by(&mut self.parts, |a, b| a.0.cmp(&b.0));
        let mut next = 0;
        for (at, len, _) in &self.parts {
            if *at != next {
                return None;
            }
            next = at.checked_add(*len)?;
        }
        (next == self.len).then_some(self)
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn each<E>(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), E>,
        missing: impl Fn() -> E,
    ) -> Result<(), E> {
        for (_, _, part) in &self.parts {
            match part {
                Part::Held(bytes) => write(bytes)?,
                Part::External(blob) => write(&blob.read().ok_or_else(&missing)?)?,
                Part::Row(row) => {
                    let mut bytes = vec![0; row.len()];
                    if !row.read_at(0, &mut bytes) {
                        return Err(missing());
                    }
                    write(&bytes)?;
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn read(&self, range: std::ops::Range<usize>) -> Option<Vec<u8>> {
        if range.start > range.end || range.end > self.len {
            return None;
        }
        let mut out = vec![0; range.len()];
        let first = self
            .parts
            .partition_point(|(at, len, _)| at + len <= range.start);
        let mut filled = 0;
        for (at, len, part) in &self.parts[first..] {
            if *at >= range.end {
                break;
            }
            let from = range.start.max(*at) - at;
            let to = range.end.min(at + len) - at;
            let into = out.get_mut(filled..filled + (to - from))?;
            match part {
                Part::Held(bytes) => into.copy_from_slice(bytes.get(from..to)?),
                Part::External(blob) => {
                    if !blob.read_at(from, into) {
                        return None;
                    }
                }
                Part::Row(row) => {
                    if !row.read_at(from, into) {
                        return None;
                    }
                }
            }
            filled += to - from;
        }
        (filled == range.len()).then_some(out)
    }

    #[must_use]
    pub fn read_ranges(
        &self,
        ranges: &[std::ops::Range<usize>],
    ) -> Option<Vec<crate::FrameSlice>> {
        let mut carry = None;
        self.read_ranges_cached(ranges, &mut carry)
    }

    #[must_use]
    pub fn read_ranges_cached(
        &self,
        ranges: &[std::ops::Range<usize>],
        carry: &mut Option<(usize, Arc<Vec<u8>>)>,
    ) -> Option<Vec<crate::FrameSlice>> {
        if ranges.is_empty() {
            return Some(Vec::new());
        }
        let carry_entry = carry.take();
        let carry_idx = carry_entry.as_ref().map(|(idx, _)| *idx);
        let mut row_part_indices: Vec<usize> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut last_row_part: Option<usize> = None;
        for range in ranges {
            if range.start > range.end || range.end > self.len {
                return None;
            }
            if range.is_empty() {
                continue;
            }
            let first = self
                .parts
                .partition_point(|(at, len, _)| at + len <= range.start);
            for (offset, (at, _, part)) in self.parts[first..].iter().enumerate() {
                if *at >= range.end {
                    break;
                }
                let part_idx = first + offset;
                if let Part::Row(row) = part && !row.has_kept() {
                    last_row_part = Some(part_idx);
                    if carry_idx != Some(part_idx) && seen.insert(part_idx) {
                        row_part_indices.push(part_idx);
                    }
                }
            }
        }
        let mut loaded: std::collections::HashMap<usize, Arc<Vec<u8>>> =
            std::collections::HashMap::with_capacity(row_part_indices.len() + 1);
        if let Some((idx, body)) = carry_entry {
            loaded.insert(idx, body);
        }
        if !row_part_indices.is_empty() {
            let mut by_source: Vec<(Arc<crate::Rows>, Vec<usize>)> = Vec::new();
            for part_idx in row_part_indices {
                let Part::Row(row) = &self.parts[part_idx].2 else {
                    continue;
                };
                let sid = row.rows_ref().id();
                if let Some(group) = by_source.iter_mut().find(|(r, _)| r.id() == sid) {
                    group.1.push(part_idx);
                } else {
                    by_source.push((Arc::clone(row.rows_ref()), vec![part_idx]));
                }
            }
            for (rows, group) in by_source {
                let reqs: Vec<(&[u8], usize, Option<crate::rows::RowCheck>)> = group
                    .iter()
                    .map(|&pi| match &self.parts[pi].2 {
                        Part::Row(row) => row.meta(),
                        _ => unreachable!(),
                    })
                    .collect();
                let bodies = rows.load_many(&reqs);
                for (pi, body) in group.into_iter().zip(bodies) {
                    loaded.insert(pi, body?);
                }
            }
        }
        if let Some(last_idx) = last_row_part
            && let Some(body) = loaded.get(&last_idx)
        {
            *carry = Some((last_idx, Arc::clone(body)));
        }
        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            if range.is_empty() {
                out.push(crate::FrameSlice::Owned(Vec::new()));
                continue;
            }
            let first = self
                .parts
                .partition_point(|(at, len, _)| at + len <= range.start);
            if let Some((at, len, part)) = self.parts.get(first)
                && range.start >= *at
                && range.end <= at + len
            {
                let from = range.start - at;
                let to = range.end - at;
                match part {
                    Part::Held(bytes) => {
                        out.push(crate::FrameSlice::Slice(Arc::clone(bytes), from..to));
                        continue;
                    }
                    Part::Row(_) if loaded.contains_key(&first) => {
                        let body = loaded.get(&first)?;
                        out.push(crate::FrameSlice::Vec(Arc::clone(body), from..to));
                        continue;
                    }
                    _ => {}
                }
            }
            let mut buf = vec![0; range.len()];
            let mut filled = 0;
            for (offset, (at, len, part)) in self.parts[first..].iter().enumerate() {
                if *at >= range.end {
                    break;
                }
                let from = range.start.max(*at) - at;
                let to = range.end.min(at + len) - at;
                let into = buf.get_mut(filled..filled + (to - from))?;
                match part {
                    Part::Held(bytes) => into.copy_from_slice(bytes.get(from..to)?),
                    Part::External(blob) => {
                        if !blob.read_at(from, into) {
                            return None;
                        }
                    }
                    Part::Row(row) => {
                        if let Some(body) = loaded.get(&(first + offset)) {
                            into.copy_from_slice(body.get(from..to)?);
                        } else if !row.read_at(from, into) {
                            return None;
                        }
                    }
                }
                filled += to - from;
            }
            if filled != range.len() {
                return None;
            }
            out.push(crate::FrameSlice::Owned(buf));
        }
        Some(out)
    }
}

impl std::fmt::Debug for Pages {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pages")
            .field("len", &self.len)
            .field("parts", &self.parts.len())
            .finish()
    }
}

#[derive(Clone)]
pub enum SectionBytes {
    Whole(Arc<[u8]>),
    Paged(Arc<Pages>),
}

impl SectionBytes {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Whole(bytes) => bytes.len(),
            Self::Paged(pages) => pages.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn read(&self, range: std::ops::Range<usize>) -> Option<std::borrow::Cow<'_, [u8]>> {
        match self {
            Self::Whole(bytes) => bytes.get(range).map(std::borrow::Cow::Borrowed),
            Self::Paged(pages) => pages.read(range).map(std::borrow::Cow::Owned),
        }
    }

    #[must_use]
    pub fn read_ranges(
        &self,
        ranges: &[std::ops::Range<usize>],
    ) -> Option<Vec<crate::FrameSlice>> {
        let mut carry = None;
        self.read_ranges_cached(ranges, &mut carry)
    }

    #[must_use]
    pub fn read_ranges_cached(
        &self,
        ranges: &[std::ops::Range<usize>],
        carry: &mut Option<(usize, Arc<Vec<u8>>)>,
    ) -> Option<Vec<crate::FrameSlice>> {
        match self {
            Self::Whole(bytes) => ranges
                .iter()
                .map(|r| {
                    bytes
                        .get(r.clone())
                        .map(|_| crate::FrameSlice::Slice(Arc::clone(bytes), r.clone()))
                })
                .collect(),
            Self::Paged(pages) => pages.read_ranges_cached(ranges, carry),
        }
    }

    #[must_use]
    pub const fn whole(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Whole(bytes) => Some(bytes),
            Self::Paged(_) => None,
        }
    }
}

impl std::fmt::Debug for SectionBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Whole(bytes) => formatter.debug_tuple("Whole").field(&bytes.len()).finish(),
            Self::Paged(pages) => formatter.debug_tuple("Paged").field(&pages.len()).finish(),
        }
    }
}

impl From<Arc<[u8]>> for SectionBytes {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::Whole(bytes)
    }
}
