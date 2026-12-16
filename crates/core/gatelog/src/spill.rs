#[cfg(not(target_family = "wasm"))]
mod native {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock, Weak};

    use nanocode_sync::{Atom, AtomMap, ExternalStore};

    const SHARDS: usize = 64;
const RAM_CAP: usize = 512 * 1024;
    const COMPRESS_MIN: usize = 1024;
    const COMPRESS_LEVEL: i32 = 1;
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
    const FREELIST_CLASSES: usize = 20;
    const MIN_CLASS_SHIFT: u32 = 12;
    const MAX_CLASS_BYTES: usize = 1 << (MIN_CLASS_SHIFT as usize + FREELIST_CLASSES - 1);

    #[cfg(unix)]
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    static NATIVE_STORE: OnceLock<Arc<NativeExternalStore>> = OnceLock::new();
    static SNAP_STORE: OnceLock<Arc<SnapshotSpillStore>> = OnceLock::new();

    #[cfg(unix)]
    struct SpillFile {
        file: std::fs::File,
        end: AtomicU64,
        freelists: [Atom<Vec<u64>>; FREELIST_CLASSES],
    }

    #[cfg(unix)]
    impl SpillFile {
        fn open() -> Option<Arc<Self>> {
            let dir = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..16 {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = dir.join(format!("nanocode-spill-{pid}-{seq}.tmp"));
                if let Ok(file) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    let _ = std::fs::remove_file(&path);
                    return Some(Arc::new(Self {
                        file,
                        end: AtomicU64::new(0),
                        freelists: std::array::from_fn(|_| Atom::new(Vec::new())),
                    }));
                }
            }
            None
        }

        fn alloc_extent(&self, len: usize) -> (u64, u8) {
            if len <= MAX_CLASS_BYTES {
                let cap = len.max(1 << MIN_CLASS_SHIFT).next_power_of_two();
                let class = (cap.trailing_zeros() - MIN_CLASS_SHIFT) as usize;
                if let Some(offset) = self.freelists[class].try_update(Vec::pop) {
                    return (offset, class as u8);
                }
                let offset = self.end.fetch_add(cap as u64, Ordering::Relaxed);
                return (offset, class as u8);
            }
            let aligned = (len + 4095) & !4095;
            let offset = self.end.fetch_add(aligned as u64, Ordering::Relaxed);
            (offset, u8::MAX)
        }

        fn free_extent(&self, offset: u64, class: u8) {
            if (class as usize) < FREELIST_CLASSES {
                self.freelists[class as usize].update(|list| {
                    if list.len() < 4096 {
                        list.push(offset);
                    }
                });
            }
        }
    }

    #[derive(Clone)]
    enum Slot {
        Ram {
            data: Arc<[u8]>,
            compressed: bool,
        },
        #[cfg(unix)]
        File {
            file: Arc<SpillFile>,
            offset: u64,
            len: u32,
            class: u8,
            compressed: bool,
        },
    }

    pub(super) struct NativeExternalStore {
        shards: [AtomMap<u64, Slot>; SHARDS],
        ram_bytes: AtomicUsize,
        #[cfg(unix)]
        active: Atom<Weak<SpillFile>>,
    }

    impl NativeExternalStore {
        pub(super) fn new() -> Self {
            Self {
                shards: std::array::from_fn(|_| AtomMap::new()),
                ram_bytes: AtomicUsize::new(0),
                #[cfg(unix)]
                active: Atom::new(Weak::new()),
            }
        }

        #[cfg(test)]
        pub(super) fn ram_bytes(&self) -> usize {
            self.ram_bytes.load(Ordering::Relaxed)
        }

        fn shard(&self, id: u64) -> &AtomMap<u64, Slot> {
            &self.shards[(id as usize) & (SHARDS - 1)]
        }

        fn reserve_ram(&self, bytes: usize) -> bool {
            let mut current = self.ram_bytes.load(Ordering::Relaxed);
            loop {
                let next = match current.checked_add(bytes) {
                    Some(next) if next <= RAM_CAP => next,
                    _ => return false,
                };
                match self.ram_bytes.compare_exchange_weak(
                    current,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return true,
                    Err(observed) => current = observed,
                }
            }
        }

        #[cfg(unix)]
        fn spill_file(&self) -> Option<Arc<SpillFile>> {
            if let Some(existing) = self.active.read(|w| w.upgrade()) {
                return Some(existing);
            }
            let created = SpillFile::open()?;
            let mut chosen = Arc::clone(&created);
            self.active.update(|weak| {
                if let Some(existing) = weak.upgrade() {
                    chosen = existing;
                } else {
                    *weak = Arc::downgrade(&created);
                    chosen = Arc::clone(&created);
                }
            });
            Some(chosen)
        }

        fn put_inner(&self, id: u64, payload: &[u8], compressed: bool, prefer_file: bool) -> bool {
            if !prefer_file && self.reserve_ram(payload.len()) {
                let data: Arc<[u8]> = Arc::from(payload);
                let prev = self.shard(id).insert(id, Slot::Ram { data, compressed });
                if let Some(Slot::Ram { data: old, .. }) = prev {
                    self.ram_bytes.fetch_sub(old.len(), Ordering::Relaxed);
                }
                return true;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileExt;
                let Ok(len) = u32::try_from(payload.len()) else {
                    return false;
                };
                let Some(file) = self.spill_file() else {
                    return false;
                };
                let (offset, class) = file.alloc_extent(payload.len());
                if file.file.write_all_at(payload, offset).is_err() {
                    file.free_extent(offset, class);
                    return false;
                }
                let prev = self.shard(id).insert(
                    id,
                    Slot::File {
                        file,
                        offset,
                        len,
                        class,
                        compressed,
                    },
                );
                match prev {
                    Some(Slot::Ram { data: old, .. }) => {
                        self.ram_bytes.fetch_sub(old.len(), Ordering::Relaxed);
                    }
                    Some(Slot::File {
                        file: old_file,
                        offset: old_off,
                        class: old_cls,
                        ..
                    }) => old_file.free_extent(old_off, old_cls),
                    None => {}
                }
                true
            }
            #[cfg(not(unix))]
            {
                let _ = (payload, compressed, prefer_file);
                false
            }
        }
    }

    fn prepare(bytes: &[u8]) -> (std::borrow::Cow<'_, [u8]>, bool) {
        if bytes.len() >= COMPRESS_MIN
            && bytes.get(..4) != Some(&ZSTD_MAGIC)
            && let Ok(compressed) = nanocode_zstd::compress(bytes, COMPRESS_LEVEL)
            && compressed.len() + 32 < bytes.len()
        {
            return (std::borrow::Cow::Owned(compressed), true);
        }
        (std::borrow::Cow::Borrowed(bytes), false)
    }

    fn restore(raw: Vec<u8>, compressed: bool) -> Option<Vec<u8>> {
        if !compressed {
            return Some(raw);
        }
        let mut decoder = nanocode_zstd::StreamingDecoder::default();
        decoder.push(&raw).ok()?;
        decoder.finish().ok()?;
        Some(decoder.take_output())
    }

    impl ExternalStore for NativeExternalStore {
        fn put(&self, id: u64, bytes: &[u8]) -> bool {
            let (payload, compressed) = prepare(bytes);
            self.put_inner(id, payload.as_ref(), compressed, false)
        }

        fn put_uncompressed(&self, id: u64, bytes: &[u8]) -> bool {
            self.put_inner(id, bytes, false, true)
        }

        fn get(&self, id: u64) -> Option<Vec<u8>> {
            let slot = self.shard(id).get(&id)?;
            match slot {
                Slot::Ram { data, compressed } => restore(data.to_vec(), compressed),
                #[cfg(unix)]
                Slot::File {
                    file,
                    offset,
                    len,
                    compressed,
                    ..
                } => {
                    use std::os::unix::fs::FileExt;
                    let mut buf = vec![0_u8; len as usize];
                    file.file.read_exact_at(&mut buf, offset).ok()?;
                    restore(buf, compressed)
                }
            }
        }

        fn read_at(&self, id: u64, at: usize, out: &mut [u8]) -> bool {
            let Some(slot) = self.shard(id).get(&id) else {
                return false;
            };
            match slot {
                Slot::Ram { data, compressed } => {
                    if !compressed {
                        let Some(end) = at.checked_add(out.len()) else {
                            return false;
                        };
                        let Some(slice) = data.get(at..end) else {
                            return false;
                        };
                        out.copy_from_slice(slice);
                        return true;
                    }
                    let Some(plain) = restore(data.to_vec(), true) else {
                        return false;
                    };
                    let Some(end) = at.checked_add(out.len()) else {
                        return false;
                    };
                    let Some(slice) = plain.get(at..end) else {
                        return false;
                    };
                    out.copy_from_slice(slice);
                    true
                }
                #[cfg(unix)]
                Slot::File {
                    file,
                    offset,
                    len,
                    compressed,
                    ..
                } => {
                    use std::os::unix::fs::FileExt;
                    let size = len as usize;
                    if !compressed {
                        let Some(end) = at.checked_add(out.len()) else {
                            return false;
                        };
                        if end > size {
                            return false;
                        }
                        return file.file.read_exact_at(out, offset + at as u64).is_ok();
                    }
                    let mut raw = vec![0_u8; size];
                    if file.file.read_exact_at(&mut raw, offset).is_err() {
                        return false;
                    }
                    let Some(plain) = restore(raw, true) else {
                        return false;
                    };
                    let Some(end) = at.checked_add(out.len()) else {
                        return false;
                    };
                    let Some(slice) = plain.get(at..end) else {
                        return false;
                    };
                    out.copy_from_slice(slice);
                    true
                }
            }
        }

        fn drop_blob(&self, id: u64) {
            if let Some(slot) = self.shard(id).remove_if(&id, |_| true) {
                match slot {
                    Slot::Ram { data, .. } => {
                        self.ram_bytes.fetch_sub(data.len(), Ordering::Relaxed);
                    }
                    #[cfg(unix)]
                    Slot::File {
                        file,
                        offset,
                        class,
                        ..
                    } => {
                        file.free_extent(offset, class);
                    }
                }
            }
        }
    }

    struct SnapshotSpillStore {
        #[cfg(unix)]
        active: Atom<Weak<SpillFile>>,
        next_id: AtomicU64,
        shards: [AtomMap<u64, Slot>; SHARDS],
    }

    impl SnapshotSpillStore {
        fn new() -> Self {
            Self {
                #[cfg(unix)]
                active: Atom::new(Weak::new()),
                next_id: AtomicU64::new(1),
                shards: std::array::from_fn(|_| AtomMap::new()),
            }
        }

        #[cfg(unix)]
        fn spill_file(&self) -> Option<Arc<SpillFile>> {
            if let Some(existing) = self.active.read(|w| w.upgrade()) {
                return Some(existing);
            }
            let created = SpillFile::open()?;
            let mut chosen = Arc::clone(&created);
            self.active.update(|weak| {
                if let Some(existing) = weak.upgrade() {
                    chosen = existing;
                } else {
                    *weak = Arc::downgrade(&created);
                    chosen = Arc::clone(&created);
                }
            });
            Some(chosen)
        }
    }

    pub struct SpilledChunk {
        id: u64,
        len: usize,
        store: Arc<SnapshotSpillStore>,
    }

    impl std::fmt::Debug for SpilledChunk {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SpilledChunk")
                .field("id", &self.id)
                .field("len", &self.len)
                .finish()
        }
    }

    impl SpilledChunk {
        pub fn len(&self) -> usize {
            self.len
        }

        pub fn read(&self) -> Option<Vec<u8>> {
            let slot = self.store.shards[(self.id as usize) & (SHARDS - 1)].get(&self.id)?;
            match slot {
                Slot::Ram { data, .. } => Some(data.to_vec()),
                #[cfg(unix)]
                Slot::File {
                    file, offset, len, ..
                } => {
                    use std::os::unix::fs::FileExt;
                    let mut buf = vec![0_u8; len as usize];
                    file.file.read_exact_at(&mut buf, offset).ok()?;
                    Some(buf)
                }
            }
        }
    }

    impl Drop for SpilledChunk {
        fn drop(&mut self) {
            if let Some(slot) =
                self.store.shards[(self.id as usize) & (SHARDS - 1)].remove_if(&self.id, |_| true)
            {
                #[cfg(unix)]
                if let Slot::File {
                    file,
                    offset,
                    class,
                    ..
                } = slot
                {
                    file.free_extent(offset, class);
                }
            }
        }
    }

    pub fn spill_snapshot_chunk(bytes: &[u8]) -> Option<SpilledChunk> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let len = u32::try_from(bytes.len()).ok()?;
            let store = Arc::clone(SNAP_STORE.get_or_init(|| Arc::new(SnapshotSpillStore::new())));
            let file = store.spill_file()?;
            let id = store.next_id.fetch_add(1, Ordering::Relaxed);
            let (offset, class) = file.alloc_extent(bytes.len());
            if file.file.write_all_at(bytes, offset).is_err() {
                file.free_extent(offset, class);
                return None;
            }
            store.shards[(id as usize) & (SHARDS - 1)].insert(
                id,
                Slot::File {
                    file,
                    offset,
                    len,
                    class,
                    compressed: false,
                },
            );
            Some(SpilledChunk {
                id,
                len: bytes.len(),
                store,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = bytes;
            None
        }
    }

    pub fn install_native_external_store() {
        if nanocode_sync::external_store().is_none() {
            let store =
                Arc::clone(NATIVE_STORE.get_or_init(|| Arc::new(NativeExternalStore::new())));
            nanocode_sync::install_external_store(store);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use native::{SpilledChunk, install_native_external_store, spill_snapshot_chunk};

#[cfg(target_family = "wasm")]
#[derive(Debug)]
pub struct SpilledChunk;

#[cfg(target_family = "wasm")]
impl SpilledChunk {
    pub fn len(&self) -> usize {
        0
    }
    pub fn read(&self) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(target_family = "wasm")]
pub fn spill_snapshot_chunk(_bytes: &[u8]) -> Option<SpilledChunk> {
    None
}

#[cfg(target_family = "wasm")]
pub fn install_native_external_store() {}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use nanocode_sync::ExternalStore;

    #[test]
    fn native_put_uncompressed_roundtrips_and_reads_slices_without_ram() {
        let store = super::native::NativeExternalStore::new();
        let payload: Vec<u8> = (0..131_072).map(|i| (i % 251) as u8).collect();
        assert!(store.put_uncompressed(7, &payload));
        assert_eq!(
            store.ram_bytes(),
            0,
            "put_uncompressed must write straight to SpillFile without consuming RAM_CAP"
        );
        assert_eq!(store.get(7).as_deref(), Some(payload.as_slice()));
        let mut slice = vec![0_u8; 4096];
        assert!(store.read_at(7, 65_536, &mut slice));
        assert_eq!(&slice[..], &payload[65_536..65_536 + 4096]);
        store.drop_blob(7);
        assert!(store.get(7).is_none());
    }
}
