use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    LargePages,
    OrderedSynced,
    CacheUnbounded,
    ExclusiveLocking,
    ReadSwitchesSync,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);
static SYNCED_WRITES: AtomicU64 = AtomicU64::new(0);
static SYNC_SWITCHES: AtomicU64 = AtomicU64::new(0);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub(crate) fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub fn reset_synced_writes() {
    SYNCED_WRITES.store(0, Ordering::SeqCst);
}

pub fn synced_writes() -> u64 {
    SYNCED_WRITES.load(Ordering::Acquire)
}

pub(crate) fn record_synced_write() {
    SYNCED_WRITES.fetch_add(1, Ordering::AcqRel);
}

pub fn reset_sync_switches() {
    SYNC_SWITCHES.store(0, Ordering::SeqCst);
}

pub fn sync_switches() -> u64 {
    SYNC_SWITCHES.load(Ordering::Acquire)
}

pub(crate) fn record_sync_switch() {
    SYNC_SWITCHES.fetch_add(1, Ordering::AcqRel);
}
