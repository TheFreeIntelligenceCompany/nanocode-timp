mod durable;
mod golden;

pub(crate) use golden::{log_gates, shard_gates};

use std::{ops::Range, path::Path, process::ExitCode};

use nanocode_durability_core::{
    EncodedPayload, JournalState, Transition, sim as durability_sim,
};
use nanocode_sync::block_on;
use nanocode_turnlog::{Encoder, FormatError, Formats, Layout, Release, Written};

use crate::{
    rng::{FNV_OFFSET, Rng, fnv},
    tidy,
    tidy_formats::{self, FORMATS},
};

const OPERATIONS: Range<u64> = 8..40;
const KEYS: usize = 6;
const LONG_PAYLOAD_BYTES: usize = 96;
const STEER_PPM: u64 = 300_000;
const SEAL_PPM: u64 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatsMutation {
    None,
    StateFormatForgotten,
    MigrationReordered,
    GateVersionForgotten,
}

impl FormatsMutation {
    const ALL: [Self; 4] = [
        Self::None,
        Self::StateFormatForgotten,
        Self::MigrationReordered,
        Self::GateVersionForgotten,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::StateFormatForgotten => "state_format_forgotten",
            Self::MigrationReordered => "migration_reordered",
            Self::GateVersionForgotten => "gate_version_forgotten",
        }
    }

    pub fn names() -> String {
        Self::ALL[1..]
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }

    const fn durability(self) -> durability_sim::Mutation {
        match self {
            Self::None | Self::GateVersionForgotten => durability_sim::Mutation::None,
            Self::StateFormatForgotten => durability_sim::Mutation::StateFormatForgotten,
            Self::MigrationReordered => durability_sim::Mutation::MigrationReordered,
        }
    }

    const fn gatelog(self) -> nanocode_gatelog::sim::Mutation {
        match self {
            Self::GateVersionForgotten => nanocode_gatelog::sim::Mutation::GateVersionForgotten,
            _ => nanocode_gatelog::sim::Mutation::None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FormatsStats {
    pub seeds: u64,
    pub durable_operations: u64,
    pub durable_pages: u64,
    pub golden_fixtures: u64,
    pub golden_bytes: u64,
}

impl FormatsStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.golden_fixtures += other.golden_fixtures;
        self.golden_bytes += other.golden_bytes;
        self.durable_operations += other.durable_operations;
        self.durable_pages += other.durable_pages;
    }
}

fn claude_state(root: &Path) -> Result<(), String> {
    let family = nanocode::claude::formats::FAMILY;
    let generated = tidy_formats::lines(root)
        .map_err(|error| format!("formats: generating {FORMATS}: {error}"))?;
    let default = format!("default {family} {}", nanocode::claude::formats::writable());
    if !generated.lines().any(|line| line == default) {
        return Err(format!("formats: the generated defaults omit '{default}'"));
    }
    Ok(())
}

fn opt_ins() -> Result<(), String> {
    let every = Layout::ALL
        .iter()
        .fold(u16::MIN, |bits, layout| bits | layout.bit());
    if every.count_ones() as usize != Layout::ALL.len() {
        return Err(format!(
            "{} layouts share {} opt-in bits, one each",
            Layout::ALL.len(),
            every.count_ones()
        ));
    }
    for (layout, release) in Formats::layouts() {
        let reads = Formats::layout(layout).is_ok();
        let by_default = reads
            && (release == Release::Unreleased || layout.default_written() == Written::Written);
        if Formats::written(layout, every) != reads
            || Formats::written(layout, u16::MIN) != by_default
        {
            return Err(format!(
                "formats: layout {} is written without a release that reads it and a default or opt-in that names it",
                layout.name()
            ));
        }
        if Formats::writing(layout).is_ok() != Formats::writes(layout) {
            return Err(format!(
                "formats: layout {} is accepted as writable where the writer would not write it",
                layout.name()
            ));
        }
        if !reads && Formats::opt_in(layout).is_ok() {
            return Err(format!(
                "formats: an opt-in to layout {} is accepted though no release reads it",
                layout.name()
            ));
        }
    }
    Ok(())
}

fn refusals() -> Result<(), String> {
    let writable = Formats::writable();
    for (format, _) in Formats::all() {
        match (Encoder::new(format), format > writable) {
            (Ok(encoder), false) if encoder.format() == format => {}
            (
                Err(FormatError::Unreleased {
                    asked,
                    writable: at,
                }),
                true,
            ) if asked == format && at == writable => {}
            (answer, newer) => {
                return Err(format!(
                    "formats: an encoder for format {} (newer than writable: {newer}) answers {:?}",
                    format.version(),
                    answer.map(|encoder| encoder.format())
                ));
            }
        }
    }
    Ok(())
}

fn transition(state: &mut JournalState, entry: Transition) -> Result<u64, String> {
    let revision = state.revision() + 1;
    state
        .apply_transition(revision, entry)
        .map_err(|error| format!("formats: a durable session refuses a transition: {error}"))?;
    assert_eq!(
        state.revision(),
        revision,
        "a transition advances the revision"
    );
    Ok(revision)
}

fn operation(rng: &mut Rng, state: &mut JournalState, number: u64) -> Result<(), String> {
    let encoded =
        |value: String| EncodedPayload::encode(&value).map_err(|error| format!("formats: {error}"));
    let operation_id = format!("operation-{number}");
    let input = encoded(format!("input {number}"))?;
    transition(
        state,
        Transition::OperationAccepted {
            operation_id: operation_id.clone(),
            input,
        },
    )?;
    if rng.chance(STEER_PPM) {
        transition(
            state,
            Transition::SteerAccepted {
                message_id: Some(format!("steer-{number}")),
                operation_id: operation_id.clone(),
                steer_index: 1,
                accepted_after_model_call_index: 0,
                input: encoded(format!("steer {number}"))?,
                input_key: Some(format!("steer-input-{number}")),
            },
        )?;
        transition(
            state,
            Transition::SteerWithdrawn {
                operation_id: operation_id.clone(),
                steer_index: 1,
            },
        )?;
    }
    transition(
        state,
        Transition::OperationCompleted {
            operation_id,
            checkpoint: encoded(format!("checkpoint {number}"))?,
            output: encoded(format!("output {number}"))?,
        },
    )?;
    if rng.chance(SEAL_PPM) {
        state
            .seal_receipts()
            .map_err(|error| format!("formats: {error}"))?;
    }
    Ok(())
}

fn durable_state(rng: &mut Rng, stats: &mut FormatsStats) -> Result<(), String> {
    let mut state = JournalState::default();
    let operations = rng.range(OPERATIONS.start, OPERATIONS.end);
    for number in 0..operations {
        operation(rng, &mut state, number)?;
    }
    state
        .seal_receipts()
        .map_err(|error| format!("formats: {error}"))?;
    let records = state
        .stage_records()
        .into_iter()
        .map(|record| (record.key, record.value.to_string()))
        .collect();
    let payload = state
        .checkpoint_payload::<serde_json::Value>(None)
        .map_err(|error| format!("formats: {error}"))?;
    let read = durable::read(&payload, state.revision(), &records).map_err(|error| {
        format!(
            "formats: the previous release refuses a durable session written by default at state format {}: {error}",
            state.format()
        )
    })?;
    if read.operations != operations || read.format != state.format() {
        return Err(format!(
            "formats: the previous release reads {} operations at state format {} where the session wrote {operations} at {}",
            read.operations,
            read.format,
            state.format()
        ));
    }
    stats.durable_operations += read.operations;
    stats.durable_pages += read.pages;
    Ok(())
}

struct Outcome {
    digest: u64,
    wrong: Option<String>,
    stats: FormatsStats,
}

fn run_seed(seed: u64, mutation: FormatsMutation) -> Outcome {
    let time = crate::executor::Clock::new();
    crate::host::entered(seed, &time, || outcome(seed, mutation))
}

fn outcome(seed: u64, mutation: FormatsMutation) -> Outcome {
    let mut rng = Rng::derive(seed, "formats");
    let mut stats = FormatsStats {
        seeds: 1,
        ..FormatsStats::default()
    };
    durability_sim::mutate(mutation.durability());
    nanocode_gatelog::sim::mutate(mutation.gatelog());
    let root = tidy::workspace_root();
    let checked = refusals()
        .and_then(|()| opt_ins())
        .and_then(|()| claude_state(&root))
        .and_then(|()| golden::check(&root, &mut stats))
        .and_then(|()| durable_state(&mut rng, &mut stats))
        .map(|()| fnv(FNV_OFFSET, &stats.golden_bytes.to_le_bytes()));
    durability_sim::mutate(durability_sim::Mutation::None);
    nanocode_gatelog::sim::mutate(nanocode_gatelog::sim::Mutation::None);
    let (digest, wrong) = match checked {
        Ok(digest) => (fnv(digest, &seed.to_le_bytes()), None),
        Err(wrong) => (0, Some(wrong)),
    };
    Outcome {
        digest,
        wrong,
        stats,
    }
}

pub fn judge(
    seed: u64,
    mutation: FormatsMutation,
    twice: bool,
    verbose: bool,
    totals: &mut FormatsStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} stats={:?}",
            first.digest, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first.wrong;
    }
    let second = run_seed(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "nondeterminism: digest {:016x} then {:016x}",
            first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: FormatsMutation) -> String {
    let mut command = format!("nanocode-sim --scenario formats --seed {seed}");
    if mutation != FormatsMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: FormatsMutation,
    totals: &FormatsStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=formats mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        FormatsMutation::None if failed == 0 => ExitCode::SUCCESS,
        FormatsMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}

pub fn write_corpus() -> ExitCode {
    let root = tidy::workspace_root();
    match block_on(generate(&root)) {
        Ok(written) => {
            println!(
                "FORMATS wrote {written} corpus files and {}",
                tidy_formats::FORMATS
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("FORMATS {error}");
            ExitCode::FAILURE
        }
    }
}

async fn generate(root: &Path) -> Result<usize, String> {
    let written = golden::generate(root)?;
    let table = tidy_formats::lines(root).map_err(|error| error.to_string())?;
    std::fs::write(root.join(FORMATS), table).map_err(|error| error.to_string())?;
    Ok(written)
}
