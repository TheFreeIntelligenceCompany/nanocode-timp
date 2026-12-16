use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    #[default]
    None = 0,
    SkipExclusion = 1,
    DropEvent = 2,
    AllowWrite = 3,
    DeferredDropped = 4,
    AmbiguousNamed = 5,
    ExistingRefused = 6,
    TiesUnordered = 7,
    WindowGap = 8,
    CompactionRace = 9,
    ReplayNonIdempotent = 10,
    GateCrossBatchStateLost = 11,
    GateSeqUnordered = 12,
    GateChunkUnbounded = 13,
}

static ACTIVE: AtomicU8 = AtomicU8::new(0);

impl Mutation {
    pub const ALL: [Self; 13] = [
        Self::SkipExclusion,
        Self::DropEvent,
        Self::AllowWrite,
        Self::DeferredDropped,
        Self::AmbiguousNamed,
        Self::ExistingRefused,
        Self::TiesUnordered,
        Self::WindowGap,
        Self::CompactionRace,
        Self::ReplayNonIdempotent,
        Self::GateCrossBatchStateLost,
        Self::GateSeqUnordered,
        Self::GateChunkUnbounded,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SkipExclusion => "skip_exclusion",
            Self::DropEvent => "drop_event",
            Self::AllowWrite => "allow_write",
            Self::DeferredDropped => "deferred_dropped",
            Self::AmbiguousNamed => "ambiguous_named",
            Self::ExistingRefused => "existing_refused",
            Self::TiesUnordered => "ties_unordered",
            Self::WindowGap => "window_gap",
            Self::CompactionRace => "compaction_race",
            Self::ReplayNonIdempotent => "replay_non_idempotent",
            Self::GateCrossBatchStateLost => "gate_cross_batch_state_lost",
            Self::GateSeqUnordered => "gate_seq_unordered",
            Self::GateChunkUnbounded => "gate_chunk_unbounded",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "none" => Some(Self::None),
            "skip_exclusion" => Some(Self::SkipExclusion),
            "drop_event" => Some(Self::DropEvent),
            "allow_write" => Some(Self::AllowWrite),
            "deferred_dropped" => Some(Self::DeferredDropped),
            "ambiguous_named" => Some(Self::AmbiguousNamed),
            "existing_refused" => Some(Self::ExistingRefused),
            "ties_unordered" => Some(Self::TiesUnordered),
            "window_gap" => Some(Self::WindowGap),
            "compaction_race" => Some(Self::CompactionRace),
            "replay_non_idempotent" => Some(Self::ReplayNonIdempotent),
            "gate_cross_batch_state_lost" => Some(Self::GateCrossBatchStateLost),
            "gate_seq_unordered" => Some(Self::GateSeqUnordered),
            "gate_chunk_unbounded" => Some(Self::GateChunkUnbounded),
            _ => None,
        }
    }
}

pub fn set_mutation(mutation: Mutation) {
    ACTIVE.store(mutation as u8, Ordering::Relaxed);
}

#[must_use]
pub fn mutated(mutation: Mutation) -> bool {
    ACTIVE.load(Ordering::Relaxed) == mutation as u8
}
