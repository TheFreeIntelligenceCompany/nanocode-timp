use std::{collections::BTreeMap, path::Path};

use nanocode_digest::blake3;
use nanocode_durability_core::{EncodedPayload, JournalState, MARKER_FORMATS, Transition};
use nanocode_turnlog::{Format, Formats, Release};

pub const FORMATS: &str = "bin/nanocode-sim/formats.txt";
pub const CORPUS: &str = "bin/nanocode-sim/formats";
const CODEC: &str = "crates/core/turnlog/src/codec.rs";
const REGISTRY: &str = "crates/core/turnlog/src/formats.rs";
const LAYOUTS: &str = "crates/core/turnlog/src/layouts.rs";
const UNRELEASED: &str = "unreleased";
const COMMAND: &str = "nanocode-sim --formats-corpus";
const DEFAULT: &str = "default";
const ROW_FORMAT: &str = "row_format";
const DURABILITY_STATE: &str = "durability_state";
const WRITTEN: &str = "written";
const UNWRITTEN: &str = "unwritten";
const PROBE: &str = "probe";
const READ: &str = "read";
const DEPLOYED: &str = "deployed";
const COMMENT: char = '#';
const DATE_SHAPE: &str = "dddd-dd-dd";
const RULE: &str = "a writer writes only what the previous release reads (docs/CONCURRENCY.md rule 11): ship the reader first, then record 'read <tag>' on its line";
const DEPLOY_RULE: &str = "every downstream consumer in the downstream list (NANOCODE_DOWNSTREAM) must run a reader build in production, confirmed by its deployed version, and run it 24 h clean under its own rollout rule; then add 'deployed <YYYY-MM-DD>' after 'read <tag>' on its line (scripts/check --downstream reports which consumers run a reader build)";
const HEADER: &str = "\
# Each format line reads '<family> <version> <state>' (a row format line has no family and ends with
# its encoder digest). A format moves through three states, in order:
#   unreleased                         no released build reads it
#   read <tag>                         released build <tag> is the first that reads it
#   read <tag> deployed <YYYY-MM-DD>   every downstream consumer in the downstream list
#                                      (NANOCODE_DOWNSTREAM) runs a reader build in production,
#                                      confirmed by its deployed version, and has run it 24 h clean
#                                      under its own rollout rule; the date is when the last window ended
# A writer and its reader ship in the same release, so a default may name a format in any state;
# a consumer rolled back past that release cannot read what the default wrote. nanocode-sim
# --formats-corpus rewrites this file and keeps each deployed date; add the date by hand once
# scripts/check --downstream shows every consumer on a reader build.
";
pub const DIGEST_NAME_CHARS: usize = 12;

struct Declared {
    name: &'static str,
    source: &'static str,
    declaration: &'static str,
    released: &'static [(&'static str, &'static str)],
}

const DECLARED: [Declared; 2] = [
    Declared {
        name: "session_checkpoint",
        source: "crates/core/agent/src/session/contract.rs",
        declaration: "const CHECKPOINT_FORMAT: &str = ",
        released: &[("nanocode-session-checkpoint/1", "build-de300ce")],
    },
    Declared {
        name: "antigravity_state",
        source: "crates/backends/antigravity/src/pages.rs",
        declaration: "pub(crate) const PAGED: &str = ",
        released: &[
            ("antigravity.v1", "build-3274348"),
            ("antigravity.v2", "build-db12e71"),
        ],
    },
];

const fn sources(format: Format) -> &'static [&'static str] {
    match format {
        Format::Tagged => &[CODEC],
        Format::Stamped => &[CODEC, REGISTRY],
    }
}

pub fn digest(root: &Path, format: Format) -> std::io::Result<String> {
    digest_of(root, sources(format))
}

fn digest_of(root: &Path, sources: &[&str]) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    for source in sources {
        bytes.extend_from_slice(source.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&std::fs::read(root.join(source))?);
        bytes.push(0);
    }
    Ok(blake3(&bytes).to_hex().as_str().to_owned())
}

fn state(release: Option<&str>) -> String {
    release.map_or_else(|| UNRELEASED.to_owned(), |tag| format!("{READ} {tag}"))
}

const fn release_name(release: Release) -> Option<&'static str> {
    match release {
        Release::First(name) => Some(name),
        Release::Unreleased => None,
    }
}

fn invalid(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
}

fn durability_default() -> Result<u8, nanocode_durability_core::Error> {
    let mut state = JournalState::default();
    let payload = EncodedPayload::encode(PROBE)?;
    state.apply_transition(
        1,
        Transition::OperationAccepted {
            operation_id: PROBE.to_owned(),
            input: payload.clone(),
        },
    )?;
    state.apply_transition(
        2,
        Transition::OperationCompleted {
            operation_id: PROBE.to_owned(),
            checkpoint: payload.clone(),
            output: payload,
        },
    )?;
    state.seal_receipts()?;
    assert!(
        state.has_operations(),
        "the probe's operation is sealed, not lost"
    );
    Ok(state.format())
}

fn declared(root: &Path, format: &Declared) -> std::io::Result<String> {
    let text = std::fs::read_to_string(root.join(format.source))?;
    let mut values = text.lines().filter_map(|line| {
        let value = line
            .trim()
            .strip_prefix(format.declaration)?
            .strip_suffix(';')?;
        Some(value.trim_matches('"').to_owned())
    });
    let value = values.next().ok_or_else(|| {
        invalid(format!(
            "{} declares no '{}'",
            format.source, format.declaration
        ))
    })?;
    if values.next().is_some() {
        return Err(invalid(format!(
            "{} declares '{}' more than once",
            format.source, format.declaration
        )));
    }
    assert!(!value.is_empty(), "a declared format has a value");
    Ok(value)
}

fn readers(root: &Path, text: &mut String) -> std::io::Result<()> {
    for (format, release) in Formats::all() {
        let line = format!(
            "{} {} {}\n",
            format.version(),
            state(release_name(release)),
            digest(root, format)?
        );
        text.push_str(&line);
    }
    for (layout, release) in Formats::layouts() {
        let line = format!(
            "{} {} {}\n",
            layout.name(),
            state(release_name(release)),
            digest_of(root, &[LAYOUTS])?
        );
        text.push_str(&line);
    }
    for (format, release) in JournalState::state_formats() {
        text.push_str(&format!("{DURABILITY_STATE} {format} {}\n", state(release)));
    }
    for (format, release) in nanocode::claude::formats::releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode::claude::formats::FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode::claude::formats::fold_cold_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode::claude::formats::FOLD_COLD_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::log_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::LOG_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::shard_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::SHARD_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::snapshot_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::SNAPSHOT_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::gate_delta_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::GATE_DELTA_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::codex_turn_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::CODEX_TURN_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::gate_frame_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::GATE_FRAME_FAMILY,
            state(release)
        ));
    }
    for (format, release) in nanocode_gatelog::formats::cells_releases() {
        text.push_str(&format!(
            "{} {format} {}\n",
            nanocode_gatelog::formats::CELLS_FAMILY,
            state(release)
        ));
    }
    for marker in &MARKER_FORMATS {
        text.push_str(&format!(
            "{} {} {}\n",
            marker.family,
            marker.version,
            state(marker.release)
        ));
    }
    for record in &nanocode_agent::RECORD_FORMATS {
        text.push_str(&format!(
            "{} {} {}\n",
            record.family,
            record.version,
            state(record.release)
        ));
    }
    for format in &DECLARED {
        for (value, release) in format.released {
            text.push_str(&format!(
                "{} {value} {}\n",
                format.name,
                state(Some(release))
            ));
        }
    }
    Ok(())
}

fn defaults(root: &Path, text: &mut String) -> std::io::Result<()> {
    text.push_str(&format!(
        "{DEFAULT} {ROW_FORMAT} {}\n",
        Formats::writable().version()
    ));
    for (layout, _) in Formats::layouts() {
        let written = if Formats::writes(layout) {
            WRITTEN
        } else {
            UNWRITTEN
        };
        text.push_str(&format!("{DEFAULT} {} {written}\n", layout.name()));
    }
    let state = durability_default().map_err(invalid)?;
    text.push_str(&format!("{DEFAULT} {DURABILITY_STATE} {state}\n"));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode::claude::formats::FAMILY,
        nanocode::claude::formats::writable()
    ));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode::claude::formats::FOLD_COLD_FAMILY,
        nanocode::claude::formats::fold_cold_writable()
    ));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode_gatelog::formats::SNAPSHOT_FAMILY,
        nanocode_gatelog::formats::SNAPSHOT_VERSION
    ));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode_gatelog::formats::GATE_DELTA_FAMILY,
        nanocode_gatelog::formats::gate_delta_default()
            .map_or_else(|| UNWRITTEN.to_owned(), |format| format.to_string())
    ));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode_gatelog::formats::CODEX_TURN_FAMILY,
        nanocode_gatelog::formats::codex_turn_default()
            .map_or_else(|| UNWRITTEN.to_owned(), |format| format.to_string())
    ));
    text.push_str(&format!(
        "{DEFAULT} {} {}\n",
        nanocode_gatelog::formats::GATE_FRAME_FAMILY,
        nanocode_gatelog::formats::GATE_FRAME_VERSION
    ));
    for format in &DECLARED {
        text.push_str(&format!(
            "{DEFAULT} {} {}\n",
            format.name,
            declared(root, format)?
        ));
    }
    for marker in &MARKER_FORMATS {
        let written = if marker.written { WRITTEN } else { UNWRITTEN };
        text.push_str(&format!("{DEFAULT} {} {written}\n", marker.family));
    }
    for record in &nanocode_agent::RECORD_FORMATS {
        let written = if record.written { WRITTEN } else { UNWRITTEN };
        text.push_str(&format!("{DEFAULT} {} {written}\n", record.family));
    }
    Ok(())
}

fn generated(root: &Path) -> std::io::Result<String> {
    let mut text = HEADER.to_owned();
    readers(root, &mut text)?;
    defaults(root, &mut text)?;
    assert!(text.ends_with('\n'), "every format line ends");
    Ok(text)
}

fn undeployed(line: &str) -> (String, Option<&str>) {
    let words: Vec<&str> = line.split(' ').collect();
    let Some(at) = words.iter().position(|word| *word == DEPLOYED) else {
        return (line.to_owned(), None);
    };
    let date = words.get(at + 1).copied();
    let kept: Vec<&str> = words
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != at && *index != at + 1)
        .map(|(_, word)| *word)
        .collect();
    (kept.join(" "), date)
}

/// A line's words through 'read <tag>': what a deployed date belongs to, so the date survives a
/// change to the digest a layout or row format line ends with.
fn released(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    match words.iter().position(|word| *word == READ) {
        Some(at) if at + 1 < words.len() => words[..at + 2].join(" "),
        _ => line.to_owned(),
    }
}

fn deployments(recorded: &str) -> BTreeMap<String, String> {
    recorded
        .lines()
        .filter(|line| !line.starts_with(COMMENT) && !line.starts_with(DEFAULT))
        .filter_map(|line| {
            let (key, date) = undeployed(line);
            Some((released(&key), date?.to_owned()))
        })
        .collect()
}

fn with_deployments(generated: &str, deployed: &BTreeMap<String, String>) -> String {
    let mut text = String::with_capacity(generated.len());
    for line in generated.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let read = words.iter().position(|word| *word == READ);
        match (deployed.get(&released(line)), read) {
            (Some(date), Some(at)) if at + 1 < words.len() => {
                let mut placed = words[..at + 2].to_vec();
                placed.extend([DEPLOYED, date.as_str()]);
                placed.extend(&words[at + 2..]);
                text.push_str(&placed.join(" "));
            }
            _ => text.push_str(line),
        }
        text.push('\n');
    }
    text
}

pub fn lines(root: &Path) -> std::io::Result<String> {
    let recorded = std::fs::read_to_string(root.join(FORMATS)).unwrap_or_default();
    Ok(with_deployments(&generated(root)?, &deployments(&recorded)))
}

enum Stage {
    Unreleased,
    Read,
    Deployed,
}

fn stage(line: &str) -> Option<Stage> {
    let words: Vec<&str> = line.split(' ').collect();
    if words.contains(&UNRELEASED) {
        return Some(Stage::Unreleased);
    }
    let at = words.iter().position(|word| *word == READ)?;
    words.get(at + 1)?;
    if words.get(at + 2) == Some(&DEPLOYED) {
        return Some(Stage::Deployed);
    }
    Some(Stage::Read)
}

fn dated(date: &str) -> bool {
    date.len() == DATE_SHAPE.len()
        && date.bytes().zip(DATE_SHAPE.bytes()).all(|(byte, shape)| {
            if shape == b'd' {
                byte.is_ascii_digit()
            } else {
                byte == shape
            }
        })
}

fn deployed_lines(recorded: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for line in recorded
        .lines()
        .filter(|line| !line.starts_with(COMMENT) && !line.starts_with(DEFAULT))
    {
        let (key, date) = undeployed(line);
        let Some(date) = date else {
            continue;
        };
        if !dated(date) {
            problems.push(format!(
                "{FORMATS}: '{line}' records deployed '{date}', which is not a YYYY-MM-DD date"
            ));
        }
        match stage(&key) {
            Some(Stage::Read) => {}
            _ => problems.push(format!(
                "{FORMATS}: '{line}' records deployed before 'read <tag>'; {RULE}, then {DEPLOY_RULE}"
            )),
        }
    }
    problems
}

pub fn check(root: &Path) -> std::io::Result<Vec<String>> {
    let recorded = std::fs::read_to_string(root.join(FORMATS))?;
    let wanted = lines(root)?;
    let mut problems = Vec::new();
    for (line, want) in recorded.lines().zip(wanted.lines()) {
        if line != want {
            problems.push(format!(
                "{FORMATS}: records '{line}' where the registries and the encoder sources give '{want}'; a format or a default changed, so run {COMMAND} to regenerate the corpus and the digests, then check the previous release still reads them with nanocode-sim --scenario formats"
            ));
        }
    }
    if recorded.lines().count() != wanted.lines().count() {
        problems.push(format!(
            "{FORMATS}: records {} lines where the registries give {}; run {COMMAND}",
            recorded.lines().count(),
            wanted.lines().count()
        ));
    }
    problems.extend(deployed_lines(&recorded));
    Ok(problems)
}
