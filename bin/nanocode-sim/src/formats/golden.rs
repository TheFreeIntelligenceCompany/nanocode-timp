mod antigravity;
mod fold_cold;
mod gatelog;

pub(crate) use gatelog::{log_gates, shard_gates};
mod schema;
mod session;
mod state;

use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use super::FormatsStats;
use crate::{
    executor::{Clock, Ended, Executor, Task},
    rng::Rng,
    tidy_formats::CORPUS,
};

const GOLDEN: &str = "golden";
const FIXTURE: &str = "fixture";
const EXPECTED: &str = "expected";
const COMMAND: &str = "nanocode-sim --formats-corpus";

pub(super) struct Family {
    pub name: &'static str,
    pub versions: fn() -> Vec<String>,
    pub write: fn(&str) -> Result<Vec<u8>, String>,
    pub read: fn(&str, &[u8]) -> Result<String, String>,
}

const FAMILIES: [Family; 8] = [
    state::FAMILY,
    session::FAMILY,
    antigravity::FAMILY,
    schema::FAMILY,
    fold_cold::FAMILY,
    gatelog::FAMILY,
    gatelog::LOG,
    gatelog::SHARD,
];

fn run<T>(label: &str, future: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    let slot = Rc::new(RefCell::new(None));
    let task: Task<'_> = {
        let slot = Rc::clone(&slot);
        Box::pin(async move {
            *slot.borrow_mut() = Some(future.await);
        })
    };
    let clock = Clock::new();
    let ended = crate::host::entered(0, &clock, || {
        Executor::new(Arc::clone(&clock), Rng::derive(0, label)).run(vec![task], None)
    });
    if ended != Ended::Finished {
        return Err(format!("{label} did not finish: {ended:?}"));
    }
    slot.borrow_mut()
        .take()
        .ok_or_else(|| format!("{label} never answered"))?
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn filler(number: u64, label: &str, bytes: usize) -> String {
    let mut rng = Rng::derive(number, label);
    (0..bytes)
        .map(|_| char::from(HEX_DIGITS[rng.pick(HEX_DIGITS.len())]))
        .collect()
}

fn stem(family: &str, version: &str) -> String {
    format!("{family}-{}", version.replace('/', "_"))
}

fn directory(root: &Path) -> PathBuf {
    root.join(CORPUS).join(GOLDEN)
}

fn frozen(directory: &Path, stem: &str, suffix: &str) -> Result<Vec<u8>, String> {
    std::fs::read(directory.join(format!("{stem}.{suffix}")))
        .map_err(|error| format!("formats: golden: {stem}.{suffix}: {error}; {COMMAND} writes it"))
}

pub(super) fn check(root: &Path, stats: &mut FormatsStats) -> Result<(), String> {
    let directory = directory(root);
    let mut listed = BTreeSet::new();
    for family in &FAMILIES {
        for version in (family.versions)() {
            let stem = stem(family.name, &version);
            let fixture = frozen(&directory, &stem, FIXTURE)?;
            let want = frozen(&directory, &stem, EXPECTED)?;
            let seen = (family.read)(&version, &fixture).map_err(|error| {
                format!(
                    "formats: golden: the current reader refuses {} {version} as frozen in {stem}.{FIXTURE}: {error}",
                    family.name
                )
            })?;
            if seen.as_bytes() != want {
                return Err(format!(
                    "formats: golden: the current reader reads {} {version} other than {stem}.{EXPECTED} froze it",
                    family.name
                ));
            }
            stats.golden_fixtures += 1;
            stats.golden_bytes += fixture.len() as u64;
            listed.insert(stem);
        }
    }
    let names = std::fs::read_dir(&directory)
        .map_err(|error| format!("formats: golden: {}: {error}", directory.display()))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|error| format!("formats: golden: {error}"))?;
    for name in names {
        let stem = name
            .strip_suffix(&format!(".{FIXTURE}"))
            .or_else(|| name.strip_suffix(&format!(".{EXPECTED}")))
            .ok_or_else(|| {
                format!("formats: golden: {name} is neither a fixture nor its expected reading")
            })?;
        if !listed.contains(stem) {
            return Err(format!(
                "formats: golden: {name} froze a version no family lists any more; every 1.0 reader reads every frozen version"
            ));
        }
    }
    Ok(())
}

pub(super) fn generate(root: &Path) -> Result<usize, String> {
    let directory = directory(root);
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let mut written = 0;
    for family in &FAMILIES {
        for version in (family.versions)() {
            let stem = stem(family.name, &version);
            let path = directory.join(format!("{stem}.{FIXTURE}"));
            if path.exists() {
                continue;
            }
            let fixture = (family.write)(&version).map_err(|error| format!("{stem}: {error}"))?;
            let seen =
                (family.read)(&version, &fixture).map_err(|error| format!("{stem}: {error}"))?;
            std::fs::write(&path, &fixture).map_err(|error| error.to_string())?;
            std::fs::write(directory.join(format!("{stem}.{EXPECTED}")), seen)
                .map_err(|error| error.to_string())?;
            written += 2;
        }
    }
    Ok(written)
}
