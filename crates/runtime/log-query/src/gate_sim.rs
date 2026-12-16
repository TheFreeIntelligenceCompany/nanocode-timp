use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GateMutation {
    #[default]
    None = 0,
    ReplayNonIdempotent = 1,
    GateCrossBatchStateLost = 2,
    GateSeqUnordered = 3,
    GateChunkUnbounded = 4,
}

static ACTIVE: AtomicU8 = AtomicU8::new(0);

pub fn set_mutation(mutation: GateMutation) {
    ACTIVE.store(mutation as u8, Ordering::Relaxed);
}

#[must_use]
pub fn mutated(mutation: GateMutation) -> bool {
    ACTIVE.load(Ordering::Relaxed) == mutation as u8
}
