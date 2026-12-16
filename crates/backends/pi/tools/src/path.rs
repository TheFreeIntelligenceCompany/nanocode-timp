use std::path::{Component, Path, PathBuf};

fn normalize_unicode_spaces(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            ' ' | ' '..=' ' | ' ' | ' ' | '　' => ' ',
            _ => ch,
        })
        .collect()
}

#[must_use]
pub fn expand_path(file_path: &str) -> String {
    let normalized = normalize_unicode_spaces(file_path);
    let stripped = normalized.strip_prefix('@').unwrap_or(&normalized);
    if stripped == "~" {
        return home_dir().unwrap_or_else(|| "~".to_owned());
    }
    if let Some(rest) = stripped.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return format!("{}/{}", home.trim_end_matches('/'), rest);
    }
    stripped.to_owned()
}

fn home_dir() -> Option<String> {
    #[cfg(not(target_family = "wasm"))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var("USERPROFILE").ok().filter(|v| !v.is_empty()))
    }
    #[cfg(target_family = "wasm")]
    {
        None
    }
}

#[must_use]
pub fn resolve_to_cwd(file_path: &str, cwd: &Path) -> PathBuf {
    let expanded = expand_path(file_path);
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    normalize_path(&joined)
}

#[must_use]
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}
