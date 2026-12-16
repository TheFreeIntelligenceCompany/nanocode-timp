use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    ChecksumSkipped,
    TornAccepted,
    EntryRewritten,
    SqlFenceUnchecked,
    SqlGateSplit,
    ClosedThinkingWritten,
    ShardAcksBeforeFlush,
    ShardRowPerFrame,
    ShardIndexStale,
    SpillDropsBeforePut,
    PackIndexOffByOne,
    SpillDeletesRows,
    SqliteDuplicateCommitted,
    SqliteUncertainRetried,
    CompactionValuesDropped,
    CompactionCloseDropped,
    GateVersionForgotten,
    SqlLogDeferredBaseDropped,
    SoleLiveTip,
    TemplateMarkIgnored,
    SnapshotColdUnchecked,
    SnapshotPlainUnchecked,
    SnapshotLiftedIdsUnseen,
    SnapshotChunkUnchecked,
    SnapshotChunkGeneration,
    SnapshotChunkMissing,
    AtRiskRoundsIgnored,
    AtRiskCancelDropsCost,
    SnapshotChunkKeysUnindexed,
    DeltaCheckSkipped,
    DeltaKeyframeSkipped,
    DeltaCompactionChained,
    SnapshotTailsUnplaced,
    SpillUnprobed,
    ColdSealTakesAll,
    TemplateDictUnshipped,
    SectionsUnpaged,
    RowsUnretired,
    CompactionRowsKept,
    RowsCopied,
    HarnessDeduplicated,
    SqlChunksOrdInt4,
    ReplyCancelLosesThinking,
}

impl Mutation {
    pub const ALL: [Self; 43] = [
        Self::ChecksumSkipped,
        Self::TornAccepted,
        Self::EntryRewritten,
        Self::SqlFenceUnchecked,
        Self::SqlGateSplit,
        Self::ClosedThinkingWritten,
        Self::ShardAcksBeforeFlush,
        Self::ShardRowPerFrame,
        Self::ShardIndexStale,
        Self::SpillDropsBeforePut,
        Self::PackIndexOffByOne,
        Self::SpillDeletesRows,
        Self::SqliteDuplicateCommitted,
        Self::SqliteUncertainRetried,
        Self::CompactionValuesDropped,
        Self::CompactionCloseDropped,
        Self::GateVersionForgotten,
        Self::SqlLogDeferredBaseDropped,
        Self::SoleLiveTip,
        Self::TemplateMarkIgnored,
        Self::SnapshotColdUnchecked,
        Self::SnapshotPlainUnchecked,
        Self::SnapshotLiftedIdsUnseen,
        Self::SnapshotChunkUnchecked,
        Self::SnapshotChunkGeneration,
        Self::SnapshotChunkMissing,
        Self::AtRiskRoundsIgnored,
        Self::AtRiskCancelDropsCost,
        Self::SnapshotChunkKeysUnindexed,
        Self::DeltaCheckSkipped,
        Self::DeltaKeyframeSkipped,
        Self::DeltaCompactionChained,
        Self::SnapshotTailsUnplaced,
        Self::SpillUnprobed,
        Self::ColdSealTakesAll,
        Self::TemplateDictUnshipped,
        Self::SectionsUnpaged,
        Self::RowsUnretired,
        Self::CompactionRowsKept,
        Self::RowsCopied,
        Self::HarnessDeduplicated,
        Self::SqlChunksOrdInt4,
        Self::ReplyCancelLosesThinking,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ChecksumSkipped => "checksum_skipped",
            Self::TornAccepted => "torn_accepted",
            Self::EntryRewritten => "entry_rewritten",
            Self::SqlFenceUnchecked => "sql_fence_unchecked",
            Self::SqlGateSplit => "sql_gate_split",
            Self::ClosedThinkingWritten => "closed_thinking_written",
            Self::ShardAcksBeforeFlush => "shard_acks_before_flush",
            Self::ShardRowPerFrame => "shard_row_per_frame",
            Self::ShardIndexStale => "shard_index_stale",
            Self::SpillDropsBeforePut => "spill_drops_before_put",
            Self::PackIndexOffByOne => "pack_index_off_by_one",
            Self::SpillDeletesRows => "spill_deletes_rows",
            Self::SqliteDuplicateCommitted => "sqlite_duplicate_committed",
            Self::SqliteUncertainRetried => "sqlite_uncertain_retried",
            Self::CompactionValuesDropped => "compaction_values_dropped",
            Self::CompactionCloseDropped => "compaction_close_dropped",
            Self::GateVersionForgotten => "gate_version_forgotten",
            Self::SqlLogDeferredBaseDropped => "sql_log_deferred_base_dropped",
            Self::SoleLiveTip => "sole_live_tip",
            Self::TemplateMarkIgnored => "template_mark_ignored",
            Self::SnapshotColdUnchecked => "snapshot_cold_unchecked",
            Self::SnapshotPlainUnchecked => "snapshot_plain_unchecked",
            Self::SnapshotLiftedIdsUnseen => "snapshot_lifted_ids_unseen",
            Self::SnapshotChunkUnchecked => "snapshot_chunk_unchecked",
            Self::SnapshotChunkGeneration => "snapshot_chunk_generation",
            Self::SnapshotChunkMissing => "snapshot_chunk_missing",
            Self::AtRiskRoundsIgnored => "at_risk_rounds_ignored",
            Self::AtRiskCancelDropsCost => "at_risk_cancel_drops_cost",
            Self::SnapshotChunkKeysUnindexed => "snapshot_chunk_keys_unindexed",
            Self::DeltaCheckSkipped => "delta_check_skipped",
            Self::DeltaKeyframeSkipped => "delta_keyframe_skipped",
            Self::DeltaCompactionChained => "delta_compaction_chained",
            Self::SnapshotTailsUnplaced => "snapshot_tails_unplaced",
            Self::SpillUnprobed => "spill_unprobed",
            Self::TemplateDictUnshipped => "template_dict_unshipped",
            Self::ColdSealTakesAll => "cold_seal_takes_all",
            Self::SectionsUnpaged => "sections_unpaged",
            Self::RowsUnretired => "rows_unretired",
            Self::CompactionRowsKept => "compaction_rows_kept",
            Self::RowsCopied => "rows_copied",
            Self::HarnessDeduplicated => "harness_deduplicated",
            Self::SqlChunksOrdInt4 => "sql_chunks_ord_int4",
            Self::ReplyCancelLosesThinking => "reply_cancel_loses_thinking",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

std::thread_local! {
    static PAGED_SECTIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn paged_section() {
    PAGED_SECTIONS.set(PAGED_SECTIONS.get() + 1);
}

pub fn paged_sections() -> u64 {
    PAGED_SECTIONS.get()
}

std::thread_local! {
    static ROWS_LOST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn row_lost() {
    ROWS_LOST.set(ROWS_LOST.get() + 1);
}

pub fn rows_lost() -> u64 {
    ROWS_LOST.get()
}

pub(crate) fn retires_rows() -> bool {
    !mutated(Mutation::RowsUnretired)
}

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

static SECTIONS_VERIFIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn verify_sections(verified: bool) {
    SECTIONS_VERIFIED.store(verified, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn sections_verified() -> bool {
    SECTIONS_VERIFIED.load(std::sync::atomic::Ordering::Relaxed)
}

static SNAPSHOTS_INLINE_BELOW: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Sets the snapshot size under which a chunked snapshot keeps every section in its row, for
/// simulators and benchmarks; production processes never call it.
pub fn inline_snapshots_below(bytes: usize) {
    SNAPSHOTS_INLINE_BELOW.store(bytes, std::sync::atomic::Ordering::Release);
}

pub(crate) fn snapshots_inline_below() -> Option<usize> {
    match SNAPSHOTS_INLINE_BELOW.load(std::sync::atomic::Ordering::Acquire) {
        0 => None,
        bytes => Some(bytes),
    }
}

static GATE_DELTAS_RELEASED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Lets sole SQLite stores in this process write delta gate rows before their default flips, for
/// simulators and benchmarks; production processes never call it.
pub fn release_gate_deltas(released: bool) {
    GATE_DELTAS_RELEASED.store(released, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn gate_deltas_released() -> bool {
    GATE_DELTAS_RELEASED.load(std::sync::atomic::Ordering::Relaxed)
}

static CODEX_TURNS_RELEASED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn release_codex_turns(released: bool) {
    CODEX_TURNS_RELEASED.store(released, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn codex_turns_released() -> bool {
    CODEX_TURNS_RELEASED.load(std::sync::atomic::Ordering::Relaxed)
}
