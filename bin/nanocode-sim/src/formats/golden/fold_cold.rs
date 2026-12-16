use super::Family;

pub(super) const FAMILY: Family = Family {
    name: nanocode::claude::formats::FOLD_COLD_FAMILY,
    versions,
    write,
    read,
};

fn versions() -> Vec<String> {
    nanocode::claude::formats::fold_cold_releases()
        .into_iter()
        .map(|(format, _)| format.to_string())
        .collect()
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    match version {
        "2" => nanocode::claude::sim::fold_cold_fixture_for_sim(false),
        "3" => nanocode::claude::sim::fold_cold_fixture_for_sim(true),
        other => Err(format!("no writer writes claude_fold_cold {other}")),
    }
}

fn read(_version: &str, fixture: &[u8]) -> Result<String, String> {
    nanocode::claude::sim::fold_cold_reading_for_sim(fixture)
}
