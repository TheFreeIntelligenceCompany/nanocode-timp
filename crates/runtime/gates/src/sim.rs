use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use nanocode_workspace_fs::Digest;

use crate::effects::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    ReplyBeforeGate,
    RedispatchOnResume,
    RecoverSkipped,
    CompactionIgnored,
    ViewInline,
    ViewCurrent,
    ViewUnverified,
    RootsIgnored,
    RootsKept,
    SeenIgnored,
    CompactionFlushed,
    SeenUnaged,
    CompactionPromptsDropped,
    AckSkipped,
    RebuildUnbased,
    CompactionBuffered,
    LiveErrorMasked,
    CompactionRouteDropped,
    SessionUnindexed,
    PreviewForgotten,
    HistoryRepliesDropped,
    NativeResultDropped,
    NativeUsesUnreconciled,
    BoundaryUnpinned,
    ResumableReread,
    ClaimUnchecked,
    ToolTableDropped,
    SnapshotUnvalidated,
    SnapshotUnchecked,
    SnapshotUnpriced,
    SnapshotReadsTip,
    SnapshotDuePriced,
    CellsUnreplayed,
    CellsRedispatched,
    SteerReadFromOperations,
    TakeoverUnclaimed,
    BlobsCopied,
    WaypointSkipped,
    PendingTemplateUnread,
    TurnStartPast,
    CloseByPrompt,
    TurnIndexStale,
    SnapshotHeadMisread,
    StaleClaimed,
    SteerOpenUnread,
    AnswersUnread,
    ReplayedUntipped,
    TurnCostUnread,
    ExecNamedCell,
    HarnessDeduplicated,
    CellSlotsReadEach,
    CellPrefixRewritten,
    ReplyWhenOpen,
    CompactionContextNoticeDropped,
}

impl Mutation {
    pub const ALL: [Self; 55] = [
        Self::None,
        Self::ReplyBeforeGate,
        Self::RedispatchOnResume,
        Self::RecoverSkipped,
        Self::CompactionIgnored,
        Self::ViewInline,
        Self::ViewCurrent,
        Self::ViewUnverified,
        Self::RootsIgnored,
        Self::RootsKept,
        Self::SeenIgnored,
        Self::CompactionFlushed,
        Self::SeenUnaged,
        Self::CompactionPromptsDropped,
        Self::AckSkipped,
        Self::RebuildUnbased,
        Self::CompactionBuffered,
        Self::LiveErrorMasked,
        Self::CompactionRouteDropped,
        Self::SessionUnindexed,
        Self::PreviewForgotten,
        Self::HistoryRepliesDropped,
        Self::NativeResultDropped,
        Self::NativeUsesUnreconciled,
        Self::BoundaryUnpinned,
        Self::ResumableReread,
        Self::ClaimUnchecked,
        Self::ToolTableDropped,
        Self::SnapshotUnvalidated,
        Self::SnapshotUnchecked,
        Self::SnapshotUnpriced,
        Self::SnapshotReadsTip,
        Self::SnapshotDuePriced,
        Self::CellsUnreplayed,
        Self::CellsRedispatched,
        Self::SteerReadFromOperations,
        Self::TakeoverUnclaimed,
        Self::BlobsCopied,
        Self::WaypointSkipped,
        Self::PendingTemplateUnread,
        Self::TurnStartPast,
        Self::CloseByPrompt,
        Self::TurnIndexStale,
        Self::SnapshotHeadMisread,
        Self::StaleClaimed,
        Self::SteerOpenUnread,
        Self::AnswersUnread,
        Self::ReplayedUntipped,
        Self::TurnCostUnread,
        Self::ExecNamedCell,
        Self::HarnessDeduplicated,
        Self::CellSlotsReadEach,
        Self::CellPrefixRewritten,
        Self::ReplyWhenOpen,
        Self::CompactionContextNoticeDropped,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReplyBeforeGate => "runtime_reply_before_gate",
            Self::RedispatchOnResume => "runtime_redispatch_on_resume",
            Self::RecoverSkipped => "runtime_recover_skipped",
            Self::CompactionIgnored => "runtime_compaction_ignored",
            Self::ViewInline => "workspace_view_inline",
            Self::ViewCurrent => "workspace_view_current",
            Self::ViewUnverified => "workspace_view_unverified",
            Self::RootsIgnored => "workspace_roots_ignored",
            Self::RootsKept => "workspace_roots_kept",
            Self::SeenIgnored => "gates_seen_ignored",
            Self::CompactionFlushed => "runtime_compaction_flushed",
            Self::SeenUnaged => "runtime_seen_unaged",
            Self::CompactionPromptsDropped => "runtime_compaction_prompts_dropped",
            Self::AckSkipped => "runtime_ack_skipped",
            Self::RebuildUnbased => "gates_rebuild_unbased",
            Self::CompactionBuffered => "gates_compaction_buffered",
            Self::LiveErrorMasked => "gates_live_error_masked",
            Self::CompactionRouteDropped => "gates_compaction_route_dropped",
            Self::SessionUnindexed => "gates_session_unindexed",
            Self::PreviewForgotten => "gates_preview_forgotten",
            Self::HistoryRepliesDropped => "gates_history_replies_dropped",
            Self::NativeResultDropped => "gates_native_result_dropped",
            Self::NativeUsesUnreconciled => "gates_native_uses_unreconciled",
            Self::BoundaryUnpinned => "gates_boundary_unpinned",
            Self::ResumableReread => "gates_resumable_reread",
            Self::ClaimUnchecked => "gates_claim_unchecked",
            Self::ToolTableDropped => "tool_table_dropped",
            Self::SnapshotUnvalidated => "gates_snapshot_unvalidated",
            Self::SnapshotUnchecked => "gates_snapshot_unchecked",
            Self::SnapshotUnpriced => "gates_snapshot_unpriced",
            Self::SnapshotReadsTip => "gates_snapshot_reads_tip",
            Self::SnapshotDuePriced => "gates_snapshot_due_priced",
            Self::CellsUnreplayed => "gates_cells_unreplayed",
            Self::CellsRedispatched => "gates_cells_redispatched",
            Self::SteerReadFromOperations => "gates_steer_read_from_operations",
            Self::TakeoverUnclaimed => "gates_takeover_unclaimed",
            Self::BlobsCopied => "gates_blobs_copied",
            Self::WaypointSkipped => "gates_waypoint_skipped",
            Self::PendingTemplateUnread => "gates_pending_template_unread",
            Self::TurnStartPast => "gates_turn_start_past",
            Self::CloseByPrompt => "gates_close_by_prompt",
            Self::TurnIndexStale => "gates_turn_index_stale",
            Self::SnapshotHeadMisread => "gates_snapshot_head_misread",
            Self::StaleClaimed => "gates_stale_claimed",
            Self::SteerOpenUnread => "gates_steer_open_unread",
            Self::AnswersUnread => "gates_answers_unread",
            Self::ReplayedUntipped => "gates_replayed_untipped",
            Self::TurnCostUnread => "gates_turn_cost_unread",
            Self::ExecNamedCell => "gates_exec_named_cell",
            Self::HarnessDeduplicated => "gates_harness_deduplicated",
            Self::CellPrefixRewritten => "rewrites_journal",
            Self::CellSlotsReadEach => "gates_cell_slots_read_each",
            Self::ReplyWhenOpen => "gates_reply_when_open",
            Self::CompactionContextNoticeDropped => "gates_compaction_context_notice_dropped",
        }
    }
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub use crate::waypoints::WAYPOINTS;

static TURN_INDEX_VERIFIED: AtomicBool = AtomicBool::new(false);
std::thread_local! {
    static TURN_INDEX_USES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Makes every session that reads its turns from a fold snapshot's turn index also fold every
/// turn fact and fail when the two differ.
pub fn verify_turn_index(verified: bool) {
    TURN_INDEX_VERIFIED.store(verified, Ordering::SeqCst);
}

pub(crate) fn turn_index_verified() -> bool {
    TURN_INDEX_VERIFIED.load(Ordering::Relaxed)
}

/// How many times a session read its turns from a fold snapshot's turn index.
pub fn turn_index_uses() -> u64 {
    TURN_INDEX_USES.get()
}

pub(crate) fn turn_index_used() {
    TURN_INDEX_USES.set(TURN_INDEX_USES.get() + 1);
}

std::thread_local! {
    static WAYPOINT_CAP: std::cell::Cell<u64> = const { std::cell::Cell::new(WAYPOINTS) };
}
std::thread_local! {
    static RELEASED_WALKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
std::thread_local! {
    static SECTIONS_REFUSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
std::thread_local! {
    static VERSIONS_REFUSED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
static STRICT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(Strict::Off as u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Version,
    Broken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Strict {
    Off,
    Current,
}

std::thread_local! {
    static STRICT_HERE: std::cell::Cell<Option<Strict>> = const { std::cell::Cell::new(None) };
}

/// Sets how every thread that holds no setting of its own treats a refused snapshot.
pub fn strict_by_default(strict: Strict) {
    STRICT.store(strict as u8, Ordering::SeqCst);
}

/// Sets how this thread treats a refused snapshot and returns what it was.
pub fn strict_snapshots(strict: Strict) -> Strict {
    let was = self::strict();
    STRICT_HERE.set(Some(strict));
    was
}

fn strict() -> Strict {
    STRICT_HERE
        .get()
        .unwrap_or(match STRICT.load(Ordering::SeqCst) {
            1 => Strict::Current,
            _ => Strict::Off,
        })
}

pub fn sections_refused() -> u64 {
    SECTIONS_REFUSED.get()
}

pub fn versions_refused() -> u64 {
    VERSIONS_REFUSED.get()
}

pub(crate) fn refused_sections(refusal: Refusal) {
    SECTIONS_REFUSED.set(SECTIONS_REFUSED.get() + 1);
    if refusal == Refusal::Version {
        VERSIONS_REFUSED.set(VERSIONS_REFUSED.get() + 1);
    }
    match (strict(), refusal) {
        (Strict::Off, _) => {}
        (_, refusal) => panic!(
            "gates_snapshot_refused: a resume refused a stored snapshot ({refusal:?}) and folded the gate log instead"
        ),
    }
}

pub(crate) fn snapshot_read_failed(error: &dyn std::fmt::Display) {
    assert!(
        strict() == Strict::Off,
        "gates_snapshot_read_failed: a resume could not read its stored snapshot ({error}) and folded the gate log instead"
    );
}

pub fn cap_waypoints(count: u64) {
    assert!(count > 0, "a session keeps at least one waypoint");
    WAYPOINT_CAP.set(count);
}

pub(crate) fn waypoints() -> u64 {
    WAYPOINT_CAP.get()
}

pub fn released_walks() -> u64 {
    RELEASED_WALKS.get()
}

pub(crate) fn walked_released() {
    RELEASED_WALKS.set(RELEASED_WALKS.get() + 1);
}

pub(crate) fn viewed(workspace: &dyn Workspace, path: &str, digest: Digest) -> Digest {
    if mutated(Mutation::ViewCurrent) {
        workspace
            .manifest()
            .get(path)
            .and_then(nanocode_workspace_fs::Entry::digest)
            .unwrap_or(digest)
    } else {
        digest
    }
}
