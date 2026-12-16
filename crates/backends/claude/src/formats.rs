pub const FAMILY: &str = "claude_state";

pub const NEWEST_FORMAT: u8 = INDEXED_FOLD;

pub(crate) const CODE_CALL_PAGES: u8 = 2;

pub(crate) const INDEXED_FOLD: u8 = 3;

const DEFAULT_FORMAT: u8 = INDEXED_FOLD;

const RELEASES: [(u8, Option<&str>); 3] = [
    (1, Some("build-db12e71")),
    (CODE_CALL_PAGES, Some("build-eebf5b4")),
    (INDEXED_FOLD, Some("build-432b8bf")),
];

#[must_use]
pub fn releases() -> Vec<(u8, Option<&'static str>)> {
    let formats = RELEASES.to_vec();
    assert_eq!(
        formats.last().map(|(format, _)| *format),
        Some(NEWEST_FORMAT),
        "the newest Claude format is registered last"
    );
    assert!(
        formats.is_sorted_by_key(|(format, _)| *format),
        "the Claude formats are registered in order"
    );
    formats
}

#[must_use]
pub fn writable() -> u8 {
    if crate::sim::formats_released() {
        return NEWEST_FORMAT;
    }
    let released = RELEASES
        .iter()
        .any(|(format, release)| *format == DEFAULT_FORMAT && release.is_some());
    assert!(released, "a release reads the default Claude format");
    assert!(
        DEFAULT_FORMAT <= NEWEST_FORMAT,
        "the default Claude format is registered"
    );
    DEFAULT_FORMAT
}

pub(crate) fn writes(format: u8) -> bool {
    assert!(
        RELEASES.iter().any(|(known, _)| *known == format),
        "a Claude format is registered"
    );
    assert!(
        format <= NEWEST_FORMAT,
        "a Claude format is at most the newest"
    );
    writable() >= format
}

pub const FOLD_COLD_FAMILY: &str = "claude_fold_cold";

const FOLD_COLD_RELEASES: [(u8, Option<&str>); 2] = [
    (
        crate::durability::v7::FOLD_COLD_VERSION,
        Some("build-1d16897"),
    ),
    (crate::durability::v7::FOLD_COLD_WIRE_VERSION, None),
];

#[must_use]
pub fn fold_cold_releases() -> Vec<(u8, Option<&'static str>)> {
    FOLD_COLD_RELEASES.to_vec()
}

#[must_use]
pub const fn fold_cold_writable() -> u8 {
    crate::durability::v7::FOLD_COLD_WIRE_VERSION
}
