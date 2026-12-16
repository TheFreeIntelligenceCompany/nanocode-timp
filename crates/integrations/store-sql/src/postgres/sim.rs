use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    WaitsUnbounded,
    CallBoundSkipsCancel,
    UnacquiredReadBusy,
    UnacquiredWriteBusy,
    StartupDropsSettings,
    PartialTipSkipsGate,
    StaleRootSnapshotTrusted,
    StaleSnapshotFence,
    SqlChunksOrdInt4,
}

impl Mutation {
    pub const ALL: [Self; 9] = [
        Self::WaitsUnbounded,
        Self::CallBoundSkipsCancel,
        Self::UnacquiredReadBusy,
        Self::UnacquiredWriteBusy,
        Self::StartupDropsSettings,
        Self::PartialTipSkipsGate,
        Self::StaleRootSnapshotTrusted,
        Self::StaleSnapshotFence,
        Self::SqlChunksOrdInt4,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::WaitsUnbounded => "waits_unbounded",
            Self::CallBoundSkipsCancel => "call_bound_skips_cancel",
            Self::UnacquiredReadBusy => "unacquired_read_busy",
            Self::UnacquiredWriteBusy => "unacquired_write_busy",
            Self::StartupDropsSettings => "startup_drops_settings",
            Self::PartialTipSkipsGate => "partial_tip_skips_gate",
            Self::StaleRootSnapshotTrusted => "stale_root_snapshot_trusted",
            Self::StaleSnapshotFence => "stale_snapshot_fence",
            Self::SqlChunksOrdInt4 => "sql_chunks_ord_int4",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        std::iter::once(Self::None)
            .chain(Self::ALL)
            .find(|mutation| mutation.name() == name)
    }
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

#[must_use]
pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

static ROWS_BUFFERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads every data row through the connection's read buffer, growing it to the largest row, as
/// connections did before they read large rows column by column: for measuring what that costs.
pub fn buffer_rows(buffered: bool) {
    ROWS_BUFFERED.store(buffered, Ordering::SeqCst);
}

#[must_use]
pub(crate) fn rows_buffered() -> bool {
    ROWS_BUFFERED.load(Ordering::Relaxed)
}
