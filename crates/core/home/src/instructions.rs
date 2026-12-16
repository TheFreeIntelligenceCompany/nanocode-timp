use std::path::{Path, PathBuf};
#[cfg(not(target_family = "wasm"))]
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

#[cfg(not(target_family = "wasm"))]
use nanocode_sync::Kept;
use serde::Serialize;

use crate::{
    AgentHome, Diagnostic, Scope,
    fs_util::{PathState, path_state, read_bounded},
};

pub const MAX_INSTRUCTION_FILE_BYTES: usize = 32 * 1024;

#[cfg(not(target_family = "wasm"))]
pub const INSTRUCTION_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionKind {
    AgentsOverride,

    Agents,

    Claude,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InstructionSource {
    pub path: PathBuf,
    pub canonical_path: PathBuf,
    pub scope: Scope,
    pub kind: InstructionKind,

    pub text: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GlobalInstructions {
    pub sources: Vec<InstructionSource>,
    pub diagnostics: Vec<Diagnostic>,
}

impl GlobalInstructions {
    pub fn combined(&self) -> Option<String> {
        combine(&self.sources)
    }
}

pub const PROJECT_DOC_SEPARATOR: &str = "\n\n--- project-doc ---\n\n";

#[must_use]
pub fn combine_instructions(global: Option<&str>, project: Option<&str>) -> Option<String> {
    match (global, project) {
        (Some(global), Some(project)) => Some(format!("{global}{PROJECT_DOC_SEPARATOR}{project}")),
        (Some(text), None) | (None, Some(text)) => Some(text.to_owned()),
        (None, None) => None,
    }
}

pub(crate) fn combine(sources: &[InstructionSource]) -> Option<String> {
    (!sources.is_empty()).then(|| {
        sources
            .iter()
            .map(|source| source.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    })
}

pub(crate) enum Loaded {
    Source(InstructionSource),

    Empty,
    Missing,
}

pub(crate) fn load_candidate(
    path: &Path,
    scope: Scope,
    kind: InstructionKind,
    limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Loaded {
    let canonical = match path_state(path) {
        Ok(PathState::File { canonical }) => canonical,
        Ok(PathState::Absent) => return Loaded::Missing,
        Ok(PathState::Dangling) => {
            diagnostics.push(Diagnostic::warning(path, "dangling symlink ignored"));
            return Loaded::Missing;
        }
        Ok(_) => {
            diagnostics.push(Diagnostic::warning(path, "not a regular file; ignored"));
            return Loaded::Missing;
        }
        Err(error) => {
            diagnostics.push(Diagnostic::warning(path, format!("unreadable: {error}")));
            return Loaded::Missing;
        }
    };
    load_resolved(path, canonical, scope, kind, limit, diagnostics)
}

pub(crate) fn load_resolved(
    path: &Path,
    canonical: PathBuf,
    scope: Scope,
    kind: InstructionKind,
    limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Loaded {
    match read_bounded(&canonical, limit) {
        Ok((text, truncated)) => {
            if truncated {
                diagnostics.push(Diagnostic::warning(
                    path,
                    format!("exceeds {limit} bytes; truncated"),
                ));
            }
            let text = text.trim();
            if text.is_empty() {
                return Loaded::Empty;
            }
            Loaded::Source(InstructionSource {
                path: path.to_path_buf(),
                canonical_path: canonical,
                scope,
                kind,
                text: text.to_owned(),
                truncated,
            })
        }
        Err(error) => {
            diagnostics.push(Diagnostic::warning(path, format!("unreadable: {error}")));
            Loaded::Missing
        }
    }
}

pub(crate) fn push_unique(
    sources: &mut Vec<InstructionSource>,
    source: InstructionSource,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if let Some(existing) = sources
        .iter()
        .find(|s| s.canonical_path == source.canonical_path)
    {
        diagnostics.push(Diagnostic::info(
            &source.path,
            format!("same file as {}; included once", existing.path.display()),
        ));
        return false;
    }
    if let Some(existing) = sources.iter().find(|s| s.text == source.text) {
        diagnostics.push(Diagnostic::info(
            &source.path,
            format!("identical to {}; included once", existing.path.display()),
        ));
        return false;
    }
    sources.push(source);
    true
}

pub fn global_instructions(nanocode_home: &Path) -> GlobalInstructions {
    let mut result = GlobalInstructions::default();
    for (name, kind) in [
        ("AGENTS.override.md", InstructionKind::AgentsOverride),
        ("AGENTS.md", InstructionKind::Agents),
    ] {
        match load_candidate(
            &nanocode_home.join(name),
            Scope::User,
            kind,
            MAX_INSTRUCTION_FILE_BYTES,
            &mut result.diagnostics,
        ) {
            Loaded::Source(source) => {
                push_unique(&mut result.sources, source, &mut result.diagnostics);
                break;
            }
            Loaded::Empty | Loaded::Missing => {}
        }
    }
    result
}

#[cfg(not(target_family = "wasm"))]
pub fn global_instructions_cached(nanocode_home: &Path) -> Arc<GlobalInstructions> {
    static CACHE: OnceLock<Kept<PathBuf, Arc<GlobalInstructions>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Kept::new(INSTRUCTION_CACHE_TTL, 64));
    let key = nanocode_home.to_path_buf();
    let Ok(cached) = cache.get_or_try(&key, || {
        Ok::<_, std::convert::Infallible>(Arc::new(global_instructions(nanocode_home)))
    });
    cached
}

impl AgentHome {
    pub fn global_instructions(&self) -> GlobalInstructions {
        global_instructions(self.nanocode_home())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn global_instructions_cached(&self) -> Arc<GlobalInstructions> {
        global_instructions_cached(self.nanocode_home())
    }
}
