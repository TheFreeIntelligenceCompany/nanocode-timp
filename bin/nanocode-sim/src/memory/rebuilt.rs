use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use super::{Gated, MemoryMutation, Options, Report};
use crate::rng::{FNV_OFFSET, fnv};

pub(super) const DIGEST_MARK: &str = "log digest ";
const REBUILT_MODIFIED_SHIFT_SECS: u64 = 1;
const DIGEST_HEX_CHARS: usize = 16;

pub(super) fn digest(root: &Path) -> Result<u64, String> {
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory)
            .map_err(|error| format!("disk dir {}: {error}", directory.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|error| format!("disk entry: {error}"))?
                .path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|error| format!("disk path: {error}"))?
                    .to_path_buf();
                files.push((relative, path));
            }
        }
    }
    files.sort();
    let mut hash = FNV_OFFSET;
    for (relative, path) in &files {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("disk file {}: {error}", path.display()))?;
        hash = fnv(hash, relative.as_os_str().as_encoded_bytes());
        hash = fnv(hash, &(bytes.len() as u64).to_le_bytes());
        hash = fnv(hash, &bytes);
    }
    assert!(
        files.iter().all(|(relative, _)| relative.is_relative()),
        "a digest names each file under the disk's root"
    );
    Ok(hash)
}

pub(super) fn judged(
    entry: Option<&Gated>,
    options: &Options,
    mut report: Report,
) -> Result<Report, String> {
    let Some(entry) = entry.filter(|entry| entry.case.rebuilt) else {
        return Ok(report);
    };
    let mut extra = options.extra.clone();
    if options.mutation != MemoryMutation::None && !extra.iter().any(|flag| flag == "--mutation") {
        extra.push("--mutation".to_owned());
        extra.push(options.mutation.name().to_owned());
    }
    let elsewhere = written_elsewhere(&entry.line, &extra)?;
    report.rebuilt_differs = elsewhere != report.written;
    assert_eq!(
        report.rebuilt_differs,
        report.breaches().contains(&"BUILD"),
        "a rebuilt run that wrote other bytes breaches BUILD"
    );
    Ok(report)
}

fn written_elsewhere(line: &str, extra: &[String]) -> Result<u64, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("the simulator's executable: {error}"))?;
    let copy = std::env::temp_dir().join(format!("nanocode-sim-rebuilt-{}", std::process::id()));
    let outcome = run_copy(&executable, &copy, line, extra);
    drop(std::fs::remove_file(&copy));
    outcome
}

fn run_copy(executable: &Path, copy: &Path, line: &str, extra: &[String]) -> Result<u64, String> {
    std::fs::copy(executable, copy).map_err(|error| format!("copy the simulator: {error}"))?;
    let modified = std::fs::metadata(executable)
        .and_then(|metadata| metadata.modified())
        .map_err(|error| format!("the simulator's modified time: {error}"))?;
    let shifted = modified + Duration::from_secs(REBUILT_MODIFIED_SHIFT_SECS);
    std::fs::File::options()
        .write(true)
        .open(copy)
        .and_then(|file| file.set_modified(shifted))
        .map_err(|error| format!("date the simulator's copy: {error}"))?;
    let output = Command::new(copy)
        .arg("--memory")
        .arg("--only")
        .arg(line)
        .args(extra)
        .output()
        .map_err(|error| format!("run the simulator's copy: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let printed = stdout
        .lines()
        .find_map(|text| text.split_once(DIGEST_MARK))
        .and_then(|(_, rest)| rest.get(..DIGEST_HEX_CHARS))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok());
    printed.ok_or_else(|| {
        format!(
            "the simulator's copy printed no {DIGEST_MARK}({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or_default()
        )
    })
}
