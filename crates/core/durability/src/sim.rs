use std::sync::atomic::{AtomicU8, Ordering};

std::thread_local! {
    static SNAPSHOTS_REFUSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn snapshots_refused() -> u64 {
    SNAPSHOTS_REFUSED.get()
}

pub fn refused_snapshot() {
    SNAPSHOTS_REFUSED.set(SNAPSHOTS_REFUSED.get() + 1);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    CheckMissesFormats,
    ConcurrentSkipsLockTimeout,
    PurgeUnbatched,
    PurgeSkipsDeadline,
    PurgeFinishesEarly,
    FoldStopsAtOwnFact,
    PayloadMissingUntyped,
    ContentRefDropped,
    StateFormatForgotten,
    MigrationReordered,
    ReadServesAhead,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

std::thread_local! {
    static RECORD_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[must_use]
pub fn record_reads() -> u64 {
    RECORD_READS.get()
}

pub(crate) fn record_read() {
    RECORD_READS.set(RECORD_READS.get() + 1);
}
