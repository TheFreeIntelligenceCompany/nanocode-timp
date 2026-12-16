pub const FAMILY: &str = "gatelog";

pub const VERSION: u8 = 2;

pub const BASE_VERSION: u8 = 1;

pub const SHARD_FAMILY: &str = "gatelog_shard";

pub const SHARD_VERSION: u8 = 2;

pub const LOG_FAMILY: &str = "gatelog_log";

pub const LOG_VERSION: u8 = 1;

pub const SNAPSHOT_FAMILY: &str = "gatelog_snapshot";

pub const SNAPSHOT_VERSION: u8 = 8;

pub const SECTIONED_SNAPSHOT: u8 = 7;

pub const CHUNKED_SNAPSHOT: u8 = 8;

pub const SNAPSHOT_READS: [u8; 1] = [SNAPSHOT_VERSION];

pub const SNAPSHOT_RELEASES: [(u8, Option<&str>); 1] = [(CHUNKED_SNAPSHOT, Some("build-1d16897"))];

/// A sole SQLite gate store may keep a gate as a delta row: its zstd frame against the shipped
/// dictionary followed by the previous gate's plain bytes, rebuilt to the gate's own record bytes
/// on read. Gates whose sequence is 1 modulo 32 and compaction gates stay whole.
pub const GATE_DELTA_FAMILY: &str = "gatelog_delta";

pub const GATE_DELTA_VERSION: u8 = 1;

pub const GATE_DELTA_WINDOW_VERSION: u8 = 2;

const GATE_DELTA_RELEASES: [(u8, Option<&str>); 2] = [
    (GATE_DELTA_VERSION, Some("build-79b2d1e")),
    (GATE_DELTA_WINDOW_VERSION, None),
];

/// Whether sole SQLite stores write delta rows by default: not until a release reads them.
pub const DEFAULT_GATE_DELTA: Option<u8> = Some(GATE_DELTA_WINDOW_VERSION);

#[must_use]
pub fn gate_delta_releases() -> Vec<(u8, Option<&'static str>)> {
    GATE_DELTA_RELEASES.to_vec()
}

#[must_use]
pub fn gate_delta_default() -> Option<u8> {
    DEFAULT_GATE_DELTA
}

#[must_use]
pub fn gate_deltas_written() -> bool {
    gate_delta_default().is_some() || crate::sim::gate_deltas_released()
}

/// A Codex model output's gate keeps the response's model, status and usage after its id in the
/// retrieve block, split from it by a zero byte, so a reopened session reads its turns' usage back.
pub const CODEX_TURN_FAMILY: &str = "gatelog_codex_turn";

pub const CODEX_TURN_VERSION: u8 = 1;

const CODEX_TURN_RELEASES: [(u8, Option<&str>); 1] = [(CODEX_TURN_VERSION, Some("build-79b2d1e"))];

/// Whether Codex gates keep the envelope by default: not until every consumer reads it.
pub const DEFAULT_CODEX_TURN: Option<u8> = Some(CODEX_TURN_VERSION);

#[must_use]
pub fn codex_turn_releases() -> Vec<(u8, Option<&'static str>)> {
    CODEX_TURN_RELEASES.to_vec()
}

#[must_use]
pub fn codex_turn_default() -> Option<u8> {
    DEFAULT_CODEX_TURN
}

#[must_use]
pub fn codex_turns_written() -> bool {
    codex_turn_default().is_some() || crate::sim::codex_turns_released()
}

/// A compressed gate keeps its new chunks as one row: their hashes and plain lengths, then one
/// zstd frame of the chunks end to end, so each compresses against the ones before it. The gate's
/// flags mark it framed and its chunks read back plain; gates written before keep one zstd frame
/// per chunk row, and readers keep reading those while deployed stores hold them.
pub const GATE_FRAME_FAMILY: &str = "gatelog_frame";

pub const GATE_FRAME_VERSION: u8 = 1;

const GATE_FRAME_RELEASES: [(u8, Option<&str>); 1] = [(GATE_FRAME_VERSION, None)];

#[must_use]
pub fn gate_frame_releases() -> Vec<(u8, Option<&'static str>)> {
    GATE_FRAME_RELEASES.to_vec()
}

pub const TEMPLATE_VERSION: u8 = 1;

pub const CELLS_FAMILY: &str = "gatelog_cells";

/// Format 1 kept a session's stored Code Mode values inline in its journals row.
pub const CELLS_INLINE_VERSION: u8 = 1;

/// Format 2 keeps them in a row of their own, written only when they change.
pub const CELLS_SLOT_VERSION: u8 = 2;

pub const CELLS_VERSION: u8 = 3;

const CELLS_RELEASES: [(u8, Option<&str>); 3] = [
    (CELLS_INLINE_VERSION, Some("build-5716e5d")),
    (CELLS_SLOT_VERSION, Some("build-37c503f")),
    (CELLS_VERSION, None),
];

const LOG_RELEASES: [(u8, Option<&str>); 1] = [(LOG_VERSION, Some("build-8afb98b"))];

const SHARD_RELEASES: [(u8, Option<&str>); 1] = [(SHARD_VERSION, Some("build-8afb98b"))];

const RELEASES: [(u8, Option<&str>); 2] = [
    (BASE_VERSION, Some("build-8afb98b")),
    (VERSION, Some("build-a648294")),
];

#[must_use]
pub fn releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(VERSION),
        "the newest gate log format is registered last"
    );
    formats
}

#[must_use]
pub fn shard_releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = SHARD_RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(SHARD_VERSION),
        "the newest gate shard format is registered last"
    );
    formats
}

#[must_use]
pub fn snapshot_releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = SNAPSHOT_RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(SNAPSHOT_VERSION),
        "the newest gate log fold snapshot format is registered last"
    );
    formats
}

#[must_use]
pub fn snapshot_reads(version: u8) -> bool {
    SNAPSHOT_READS.contains(&version)
}

#[must_use]
pub fn cells_releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = CELLS_RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(CELLS_VERSION),
        "the newest Code Mode cell journal format is registered last"
    );
    formats
}

#[must_use]
pub fn log_releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = LOG_RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(LOG_VERSION),
        "the newest append-only gate log format is registered last"
    );
    formats
}
