use std::sync::atomic::{AtomicU16, Ordering};

use nanocode_digest::Blake3;
use nanocode_sys::base64::{URL_SAFE_NO_PAD, encoded_length};

use crate::formats::{Formats, Release};

const PAGED_ROOT_RELEASE: Release = Release::First("build-eebf5b4");
const PAGED_BLOBS_RELEASE: Release = Release::First("build-1510879");
const RESPONSE_PARTS_RELEASE: Release = Release::Unreleased;
const MODEL_OUT_REFS_RELEASE: Release = Release::First("build-646164e");
const INDEX_RUNS_RELEASE: Release = Release::First("build-2296406");
const BLOB_RUNS_RELEASE: Release = Release::First("build-4841d5d");
const PAGED_ROOT_DEFAULT: Written = Written::Unwritten;
const PAGED_BLOBS_DEFAULT: Written = Written::Unwritten;
const RESPONSE_PARTS_DEFAULT: Written = Written::Unwritten;
const MODEL_OUT_REFS_DEFAULT: Written = Written::Written;
const INDEX_RUNS_DEFAULT: Written = Written::Unwritten;
const BLOB_RUNS_DEFAULT: Written = Written::Written;
const NONE_OPTED: u16 = 0;
static OPTED: AtomicU16 = AtomicU16::new(NONE_OPTED);
const CHILD_SCOPE_DOMAIN: &[u8] = b"nanocode child scope\0";
pub const CHILD_SCOPE_DIGEST_BYTES: usize = 16;
pub const CHILD_SCOPE_CHARS: usize = match encoded_length(CHILD_SCOPE_DIGEST_BYTES, false) {
    Some(chars) => chars,
    None => panic!("a child scope digest encodes to a bounded key"),
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Written {
    Written,
    Unwritten,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Layout {
    PagedRoot,
    PagedBlobs,
    ResponseParts,
    ModelOutRefs,
    IndexRuns,
    BlobRuns,
}

impl Layout {
    pub const ALL: [Self; 6] = [
        Self::PagedRoot,
        Self::PagedBlobs,
        Self::ResponseParts,
        Self::ModelOutRefs,
        Self::IndexRuns,
        Self::BlobRuns,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::PagedRoot => "paged_root",
            Self::PagedBlobs => "paged_blobs",
            Self::ResponseParts => "response_parts",
            Self::ModelOutRefs => "model_out_refs",
            Self::IndexRuns => "index_runs",
            Self::BlobRuns => "blob_runs",
        }
    }

    const fn release(self) -> Release {
        match self {
            Self::PagedRoot => PAGED_ROOT_RELEASE,
            Self::PagedBlobs => PAGED_BLOBS_RELEASE,
            Self::ResponseParts => RESPONSE_PARTS_RELEASE,
            Self::ModelOutRefs => MODEL_OUT_REFS_RELEASE,
            Self::IndexRuns => INDEX_RUNS_RELEASE,
            Self::BlobRuns => BLOB_RUNS_RELEASE,
        }
    }

    #[must_use]
    pub const fn default_written(self) -> Written {
        match self {
            Self::PagedRoot => PAGED_ROOT_DEFAULT,
            Self::PagedBlobs => PAGED_BLOBS_DEFAULT,
            Self::ResponseParts => RESPONSE_PARTS_DEFAULT,
            Self::ModelOutRefs => MODEL_OUT_REFS_DEFAULT,
            Self::IndexRuns => INDEX_RUNS_DEFAULT,
            Self::BlobRuns => BLOB_RUNS_DEFAULT,
        }
    }

    #[must_use]
    pub const fn bit(self) -> u16 {
        assert!(
            (self as u32) < u16::BITS,
            "every layout has its own opt-in bit"
        );
        1 << self as u16
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutError {
    Unreleased { layout: Layout },
    Unwritten { layout: Layout },
    Removed { name: &'static str },
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreleased { layout } => write!(
                formatter,
                "layout {} has no release that reads it, so the previous release would not find what it writes",
                layout.name()
            ),
            Self::Unwritten { layout } => write!(
                formatter,
                "layout {} is read by a release but neither its default nor this process's opt-in writes it",
                layout.name()
            ),
            Self::Removed { name } => write!(
                formatter,
                "layout {name} was removed and no build writes it, so a child keeps its state on its parent's log"
            ),
        }
    }
}

impl std::error::Error for LayoutError {}

impl Formats {
    #[must_use]
    pub fn layouts() -> Vec<(Layout, Release)> {
        let layouts: Vec<(Layout, Release)> = Layout::ALL
            .iter()
            .map(|layout| (*layout, layout.release()))
            .collect();
        assert_eq!(layouts.len(), Layout::ALL.len());
        layouts
    }

    pub fn layout(layout: Layout) -> Result<Layout, LayoutError> {
        if layout.release() == Release::Unreleased {
            return Err(LayoutError::Unreleased { layout });
        }
        assert!(
            Layout::ALL.contains(&layout),
            "a writable layout is registered"
        );
        Ok(layout)
    }

    pub fn opt_in(layout: Layout) -> Result<(), LayoutError> {
        let layout = Self::layout(layout)?;
        OPTED.fetch_or(layout.bit(), Ordering::SeqCst);
        Ok(())
    }

    pub fn writing(layout: Layout) -> Result<Layout, LayoutError> {
        let layout = Self::layout(layout)?;
        if Self::writes(layout) {
            return Ok(layout);
        }
        Err(LayoutError::Unwritten { layout })
    }

    #[must_use]
    pub fn opted() -> u16 {
        OPTED.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn writes(layout: Layout) -> bool {
        Self::written(layout, Self::opted())
    }

    #[must_use]
    pub fn written(layout: Layout, opted: u16) -> bool {
        let Ok(layout) = Self::layout(layout) else {
            return false;
        };
        false
            || layout.release() == Release::Unreleased
            || layout.default_written() == Written::Written
            || opted & layout.bit() != 0
    }
}

#[must_use]
pub fn child_scope_key(parent: &str, state: &str) -> String {
    assert!(!parent.is_empty(), "a child scope names its parent");
    assert!(!state.is_empty(), "a child scope names its state");
    let parent_bytes = u64::try_from(parent.len()).expect("a scope name's length fits in u64");
    let mut hasher = Blake3::new();
    hasher
        .update(CHILD_SCOPE_DOMAIN)
        .update(&parent_bytes.to_le_bytes())
        .update(parent.as_bytes())
        .update(state.as_bytes());
    let digest = hasher.finalize();
    let truncated = digest.as_bytes().get(..CHILD_SCOPE_DIGEST_BYTES);
    let key = URL_SAFE_NO_PAD.encode(truncated.expect("a digest holds the key's bytes"));
    assert_eq!(
        key.len(),
        CHILD_SCOPE_CHARS,
        "a child scope key is fixed-width"
    );
    assert!(child_scope_keyed(&key), "a child scope key decodes as one");
    key
}

#[must_use]
pub fn child_scope_keyed(scope: &str) -> bool {
    if scope.len() != CHILD_SCOPE_CHARS {
        return false;
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(scope) else {
        return false;
    };
    assert_eq!(
        bytes.len(),
        CHILD_SCOPE_DIGEST_BYTES,
        "a fixed-width key decodes to the digest's width"
    );
    URL_SAFE_NO_PAD.encode(&bytes) == scope
}
