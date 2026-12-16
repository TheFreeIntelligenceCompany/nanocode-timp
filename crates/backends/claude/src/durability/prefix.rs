use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, PartialEq, Deserialize)]
pub(crate) struct Prefix {
    #[serde(default)]
    pub(crate) system: Option<std::sync::Arc<Value>>,
    #[serde(default)]
    pub(crate) tools: Vec<crate::ClaudeToolSpec>,
}

static PREFIXES: std::sync::LazyLock<nanocode_sync::AtomMap<String, std::sync::Arc<Prefix>>> =
    std::sync::LazyLock::new(nanocode_sync::AtomMap::default);

pub(crate) fn prefix(key: &str) -> Option<std::sync::Arc<Prefix>> {
    PREFIXES.get(key)
}

pub fn forget_templates() {
    PREFIXES.update(|prefixes| *prefixes = nanocode_sync::Map::default());
}

#[cfg(not(nanocode_gates_only))]
pub(crate) fn keep_prefix(key: &str, prefix: &std::sync::Arc<Prefix>) {
    if PREFIXES.get(key).is_none() {
        PREFIXES.insert(key.to_owned(), std::sync::Arc::clone(prefix));
    }
}
