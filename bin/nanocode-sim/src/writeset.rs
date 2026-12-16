use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    process::ExitCode,
};

use crate::rng::{FNV_OFFSET, Rng, fnv};

pub use real_native::child_main as native_child;
pub(crate) use lite::Lite;
pub(crate) use real_sessions::Media;

mod claims;
mod current;
mod disk;
mod lite;
mod meter;
mod real_antigravity_children;
mod real_claude_children;
mod real_codex_children;
mod real_core;
mod real_deferred;
mod real_native;
mod real_runtime;
mod real_sessions;
pub(crate) mod real_shard;
mod real_sql;
mod real_sqlite;
mod real_subagents;
mod real_workspace;
mod record;
mod render;
mod resume;
mod scale;
mod store;
mod store_do;
mod store_pg;
mod workload;
mod world;
mod writer;

const SCENARIO: &str = "write_set";
const COVERAGE_SEEDS: u64 = 64;
const INVARIANTS: usize = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    D1,
    D2,
    D3,
    D4,
    D5,
    D6,
    D7,
    D8,
    D9,
    D10,
    D11,
}

impl Invariant {
    const ALL: [Self; INVARIANTS] = [
        Self::D1,
        Self::D2,
        Self::D3,
        Self::D4,
        Self::D5,
        Self::D6,
        Self::D7,
        Self::D8,
        Self::D9,
        Self::D10,
        Self::D11,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::D1 => "D1",
            Self::D2 => "D2",
            Self::D3 => "D3",
            Self::D4 => "D4",
            Self::D5 => "D5",
            Self::D6 => "D6",
            Self::D7 => "D7",
            Self::D8 => "D8",
            Self::D9 => "D9",
            Self::D10 => "D10",
            Self::D11 => "D11",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteSetMutation {
    None,
    Record(record::Mutation),
    Disk(disk::Mutation),
    Store(store::Mutation),
    Pg(store_pg::Mutation),
    Do(store_do::Mutation),
    Workload(workload::Mutation),
    Writer(writer::Mutation),
    World(world::Mutation),
    Render(render::Mutation),
    Resume(resume::Mutation),
    Meter(meter::Mutation),
    Scale(scale::Mutation),
    Core(real_core::Mutation),
    Sql(real_sql::Mutation),
    Sqlite(real_sqlite::Mutation),
    Shard(real_shard::Mutation),
    Subagents(real_subagents::Mutation),
    Runtime(real_runtime::Mutation),
    Sessions(real_sessions::Mutation),
    Deferred(real_deferred::Mutation),
    Workspace(real_workspace::Mutation),
    CodexChildren(real_codex_children::Mutation),
    ClaudeChildren(real_claude_children::Mutation),
    AntigravityChildren(real_antigravity_children::Mutation),
    Native(real_native::Mutation),
}

impl WriteSetMutation {
    fn all() -> Vec<Self> {
        let mut all = vec![Self::None];
        all.extend(record::ALL.map(Self::Record));
        all.extend(disk::ALL.map(Self::Disk));
        all.extend(store::ALL.map(Self::Store));
        all.extend(store_pg::ALL.map(Self::Pg));
        all.extend(store_do::ALL.map(Self::Do));
        all.extend(workload::ALL.map(Self::Workload));
        all.extend(writer::ALL.map(Self::Writer));
        all.extend(world::ALL.map(Self::World));
        all.extend(render::ALL.map(Self::Render));
        all.extend(resume::ALL.map(Self::Resume));
        all.extend(meter::ALL.map(Self::Meter));
        all.extend(scale::ALL.map(Self::Scale));
        all.extend(real_core::ALL.map(Self::Core));
        all.extend(real_sql::ALL.map(Self::Sql));
        all.extend(real_sqlite::ALL.map(Self::Sqlite));
        all.extend(real_shard::ALL.map(Self::Shard));
        all.extend(real_subagents::ALL.map(Self::Subagents));
        all.extend(real_runtime::ALL.map(Self::Runtime));
        all.extend(real_sessions::ALL.map(Self::Sessions));
        all.extend(real_deferred::ALL.map(Self::Deferred));
        all.extend(real_workspace::ALL.map(Self::Workspace));
        all.extend(real_codex_children::ALL.map(Self::CodexChildren));
        all.extend(real_claude_children::ALL.map(Self::ClaudeChildren));
        all.extend(real_antigravity_children::ALL.map(Self::AntigravityChildren));
        all.extend(real_native::ALL.map(Self::Native));
        all
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::all()
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Record(mutation) => mutation.name(),
            Self::Disk(mutation) => mutation.name(),
            Self::Store(mutation) => mutation.name(),
            Self::Pg(mutation) => mutation.name(),
            Self::Do(mutation) => mutation.name(),
            Self::Workload(mutation) => mutation.name(),
            Self::Writer(mutation) => mutation.name(),
            Self::World(mutation) => mutation.name(),
            Self::Render(mutation) => mutation.name(),
            Self::Resume(mutation) => mutation.name(),
            Self::Meter(mutation) => mutation.name(),
            Self::Scale(mutation) => mutation.name(),
            Self::Core(mutation) => mutation.name(),
            Self::Sql(mutation) => mutation.name(),
            Self::Sqlite(mutation) => mutation.name(),
            Self::Shard(mutation) => mutation.name(),
            Self::Subagents(mutation) => mutation.name(),
            Self::Runtime(mutation) => mutation.name(),
            Self::Sessions(mutation) => mutation.name(),
            Self::Deferred(mutation) => mutation.name(),
            Self::Workspace(mutation) => mutation.name(),
            Self::CodexChildren(mutation) => mutation.name(),
            Self::ClaudeChildren(mutation) => mutation.name(),
            Self::AntigravityChildren(mutation) => mutation.name(),
            Self::Native(mutation) => mutation.name(),
        }
    }

    const fn target(self) -> Option<Invariant> {
        Some(match self {
            Self::None => return None,
            Self::Record(mutation) => mutation.target(),
            Self::Disk(mutation) => mutation.target(),
            Self::Store(mutation) => mutation.target(),
            Self::Pg(mutation) => mutation.target(),
            Self::Do(mutation) => mutation.target(),
            Self::Workload(mutation) => mutation.target(),
            Self::Writer(mutation) => mutation.target(),
            Self::World(mutation) => mutation.target(),
            Self::Render(mutation) => mutation.target(),
            Self::Resume(mutation) => mutation.target(),
            Self::Meter(mutation) => mutation.target(),
            Self::Scale(mutation) => mutation.target(),
            Self::Core(mutation) => mutation.target(),
            Self::Sql(mutation) => mutation.target(),
            Self::Sqlite(mutation) => mutation.target(),
            Self::Shard(mutation) => mutation.target(),
            Self::Subagents(mutation) => mutation.target(),
            Self::Runtime(mutation) => mutation.target(),
            Self::Sessions(mutation) => mutation.target(),
            Self::Deferred(mutation) => mutation.target(),
            Self::Workspace(mutation) => mutation.target(),
            Self::CodexChildren(mutation) => mutation.target(),
            Self::ClaudeChildren(mutation) => mutation.target(),
            Self::AntigravityChildren(mutation) => mutation.target(),
            Self::Native(mutation) => mutation.target(),
        })
    }

    pub fn names() -> String {
        Self::all()
            .iter()
            .skip(1)
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Mws,
    Current,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject {
    Model,
    Core,
    Sql,
    Sqlite,
    Shard,
    Runtime,
    Sessions,
    Subagents,
    RuntimeDeferred,
    RuntimeWorkspace,
    CodexChildren,
    ClaudeChildren,
    AntigravityChildren,
    Native,
}

impl Subject {
    const fn coverage(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::Model => &[
                disk::COVERAGE,
                meter::COVERAGE,
                store::COVERAGE,
                store::FAULTS,
                store::TAKEOVER,
                store_pg::COVERAGE,
                store_do::COVERAGE,
                store_do::SHARD,
                workload::COVERAGE,
                writer::COVERAGE,
                world::COVERAGE,
                resume::COVERAGE,
                render::COVERAGE,
                scale::COVERAGE,
            ],
            Self::Core => &[
                meter::COVERAGE,
                store::COVERAGE,
                store_pg::COVERAGE,
                store_do::COVERAGE,
                store_do::SHARD,
                workload::COVERAGE,
                writer::COVERAGE,
                world::COVERAGE,
                resume::COVERAGE,
                scale::COVERAGE,
            ],
            Self::Runtime => &[real_runtime::COVERAGE],
            Self::Sessions => &[real_sessions::COVERAGE],
            Self::Sqlite => &[real_sqlite::COVERAGE, claims::COVERAGE],
            Self::Subagents => &[real_subagents::COVERAGE],
            Self::RuntimeDeferred => &[real_deferred::COVERAGE],
            Self::RuntimeWorkspace => &[real_workspace::COVERAGE],
            Self::Shard => &[
                real_shard::COVERAGE,
                meter::COVERAGE,
                store::COVERAGE,
                store::FAULTS,
                workload::COVERAGE,
                writer::COVERAGE,
                world::COVERAGE,
                resume::COVERAGE,
            ],
            Self::CodexChildren => &[real_codex_children::COVERAGE],
            Self::ClaudeChildren => &[real_claude_children::COVERAGE],
            Self::AntigravityChildren => &[real_antigravity_children::COVERAGE],
            Self::Native => &[real_native::COVERAGE],
            Self::Sql => &[
                meter::COVERAGE,
                store::COVERAGE,
                store::FAULTS,
                store_pg::COVERAGE,
                workload::COVERAGE,
                writer::COVERAGE,
                world::COVERAGE,
                resume::COVERAGE,
                scale::COVERAGE,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WriteSetArgs {
    pub mutation: WriteSetMutation,
    pub store: Option<store::Shape>,
    pub layout: Layout,
    pub subject: Subject,
    pub scale: Option<u64>,
}

impl Default for WriteSetArgs {
    fn default() -> Self {
        Self {
            mutation: WriteSetMutation::None,
            store: None,
            layout: Layout::Mws,
            subject: Subject::Model,
            scale: None,
        }
    }
}

impl WriteSetArgs {
    pub fn takes(flag: &str) -> bool {
        matches!(flag, "--layout" | "--subject" | "--scale")
    }

    pub fn set(mut self, flag: &str, value: &str) -> Option<Self> {
        match flag {
            "--layout" => {
                self.layout = match value {
                    "mws" => Layout::Mws,
                    "current" => Layout::Current,
                    _ => return None,
                }
            }
            "--subject" => {
                self.subject = match value {
                    "model" => Subject::Model,
                    "core" => Subject::Core,
                    "sql" => Subject::Sql,
                    "sqlite" => Subject::Sqlite,
                    "shard" => Subject::Shard,
                    "runtime" => Subject::Runtime,
                    "sessions" => Subject::Sessions,
                    "subagents" => Subject::Subagents,
                    "runtime_deferred" => Subject::RuntimeDeferred,
                    "runtime_workspace" => Subject::RuntimeWorkspace,
                    "codex_children" => Subject::CodexChildren,
                    "claude_children" => Subject::ClaudeChildren,
                    "antigravity_children" => Subject::AntigravityChildren,
                    "native" => Subject::Native,
                    _ => return None,
                }
            }
            "--scale" => self.scale = Some(value.parse().ok().filter(|&turns: &u64| turns > 0)?),
            _ => return None,
        }
        Some(self)
    }

    pub fn store(mut self, value: &str) -> Option<Self> {
        self.store = Some(store::Shape::parse(value)?);
        Some(self)
    }

    pub fn mutated(self) -> bool {
        self.mutation != WriteSetMutation::None
    }

    pub fn experiment(self) -> bool {
        self.mutated() || self.layout == Layout::Current
    }

    /// The native subject's D6 reads `nanocode-store-sqlite`'s synced-write counter, which is process-wide, so
    /// its seeds must not share a process with other seeds' SQLite writes.
    pub fn single_seed(self) -> bool {
        self.subject == Subject::Native
    }
}

#[derive(Clone, Debug, Default)]
pub struct WriteSetStats {
    pub seeds: u64,
    counts: BTreeMap<&'static str, u64>,
    checked: [u64; INVARIANTS],
    failed: [u64; INVARIANTS],
    first: [Option<u64>; INVARIANTS],
    covered: BTreeSet<&'static str>,
}

impl WriteSetStats {
    pub fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        for (name, count) in &other.counts {
            *self.counts.entry(name).or_default() += count;
        }
        for at in 0..INVARIANTS {
            self.checked[at] += other.checked[at];
            self.failed[at] += other.failed[at];
            self.first[at] = match (self.first[at], other.first[at]) {
                (Some(mine), Some(theirs)) => Some(mine.min(theirs)),
                (mine, theirs) => mine.or(theirs),
            };
        }
        self.covered.extend(other.covered.iter().copied());
    }

    fn uncovered(&self, subject: Subject) -> Vec<&'static str> {
        subject
            .coverage()
            .concat()
            .into_iter()
            .filter(|point| !self.covered.contains(point))
            .collect()
    }

    fn summary(&self) -> String {
        self.counts
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

pub struct Run {
    pub seed: u64,
    pub rng: Rng,
    pub args: WriteSetArgs,
    pub shape: store::Shape,
    pub key: u64,
    pub meter: meter::Meter,
    stats: WriteSetStats,
    wrong: Vec<(Invariant, String)>,
    digest: u64,
}

impl Run {
    fn new(seed: u64, args: WriteSetArgs) -> Self {
        let mut rng = Rng::derive(seed, SCENARIO);
        let shape = match args.subject {
            Subject::Sql
            | Subject::Runtime
            | Subject::Sessions
            | Subject::Subagents
            | Subject::RuntimeDeferred
            | Subject::RuntimeWorkspace
            | Subject::CodexChildren
            | Subject::ClaudeChildren
            | Subject::AntigravityChildren => store::Shape::Pg,
            Subject::Shard => store::Shape::DoShard,
            Subject::Sqlite | Subject::Native => store::Shape::Do,
            Subject::Model | Subject::Core => {
                args.store.unwrap_or_else(|| store::Shape::pick(&mut rng))
            }
        };
        let key = rng.draw();
        Self {
            seed,
            rng,
            args,
            shape,
            key,
            meter: meter::Meter::default(),
            stats: WriteSetStats {
                seeds: 1,
                ..WriteSetStats::default()
            },
            wrong: Vec::new(),
            digest: fnv(FNV_OFFSET, &seed.to_le_bytes()),
        }
    }

    pub fn is(&self, mutation: WriteSetMutation) -> bool {
        self.args.mutation == mutation
    }

    pub const fn checked(&mut self, invariant: Invariant) {
        self.stats.checked[invariant.index()] += 1;
    }

    pub fn fail(&mut self, invariant: Invariant, message: String) {
        let at = invariant.index();
        if self.stats.failed[at] == 0 {
            self.stats.first[at] = Some(self.seed);
        }
        self.stats.failed[at] += 1;
        self.wrong.push((invariant, message));
    }

    pub fn count(&mut self, name: &'static str, by: u64) {
        *self.stats.counts.entry(name).or_default() += by;
    }

    pub fn cover(&mut self, point: &'static str) {
        self.stats.covered.insert(point);
    }

    pub fn mix(&mut self, bytes: &[u8]) {
        self.digest = fnv(self.digest, bytes);
    }

    fn verdict(&self) -> Option<String> {
        let wanted = self.args.mutation.target();
        let shape = self.shape.name();
        self.wrong
            .iter()
            .find(|(invariant, _)| wanted.is_none_or(|wanted| wanted == *invariant))
            .map(|(invariant, message)| format!("store={shape} {}: {message}", invariant.name()))
    }
}

fn run_seed(seed: u64, args: WriteSetArgs) -> Run {
    let mut run = Run::new(seed, args);
    let turns = workload::turns(&mut run);
    match run.args.layout {
        Layout::Mws => match run.args.subject {
            Subject::Model => writer::drive(&mut run, &turns),
            Subject::Core => real_core::drive(&mut run, &turns),
            Subject::Sql => real_sql::drive(&mut run, &turns),
            Subject::Sqlite => real_sqlite::drive(&mut run, &turns),
            Subject::Shard => real_shard::drive(&mut run, &turns),
            Subject::Runtime => real_runtime::drive(&mut run, &turns),
            Subject::Sessions => real_sessions::drive(&mut run, &turns),
            Subject::Subagents => real_subagents::drive(&mut run, &turns),
            Subject::RuntimeDeferred => real_deferred::drive(&mut run, &turns),
            Subject::RuntimeWorkspace => real_workspace::drive(&mut run, &turns),
            Subject::CodexChildren => real_codex_children::drive(&mut run, &turns),
            Subject::ClaudeChildren => real_claude_children::drive(&mut run, &turns),
            Subject::AntigravityChildren => {
                real_antigravity_children::drive(&mut run, &turns);
            }
            Subject::Native => real_native::drive(&mut run, &turns),
        },
        Layout::Current => current::drive(&mut run, &turns),
    }
    meter::judge(&mut run);
    scale::judge(&mut run);
    run
}

pub fn judge(
    seed: u64,
    args: WriteSetArgs,
    twice: bool,
    verbose: bool,
    totals: &mut WriteSetStats,
) -> Option<String> {
    let first = match std::panic::catch_unwind(|| run_seed(seed, args)) {
        Ok(first) => first,
        Err(panic) => return Some(format!("panic: {}", panicked(&*panic))),
    };
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} store={} stats={}",
            first.digest,
            first.shape.name(),
            first.stats.summary()
        );
    }
    let verdict = first.verdict();
    if verdict.is_some() || !twice {
        return verdict;
    }
    let second = match std::panic::catch_unwind(|| run_seed(seed, args)) {
        Ok(second) => second,
        Err(panic) => return Some(format!("panic on the second run: {}", panicked(&*panic))),
    };
    (second.digest != first.digest || second.verdict().is_some()).then(|| {
        format!(
            "nondeterminism: digest {:016x} then {:016x}",
            first.digest, second.digest
        )
    })
}

fn panicked(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_default()
}

pub fn replay(seed: u64, args: WriteSetArgs) -> String {
    let mut command = format!("nanocode-sim --scenario {SCENARIO} --seed {seed}");
    if let Some(shape) = args.store {
        command.push_str(" --store ");
        command.push_str(shape.name());
    }
    if args.layout == Layout::Current {
        command.push_str(" --layout current");
    }
    if args.subject == Subject::Core {
        command.push_str(" --subject core");
    }
    if args.subject == Subject::Sql {
        command.push_str(" --subject sql");
    }
    if args.subject == Subject::Sqlite {
        command.push_str(" --subject sqlite");
    }
    if args.subject == Subject::Shard {
        command.push_str(" --subject shard");
    }
    if args.subject == Subject::Runtime {
        command.push_str(" --subject runtime");
    }
    if args.subject == Subject::Sessions {
        command.push_str(" --subject sessions");
    }
    if args.subject == Subject::Subagents {
        command.push_str(" --subject subagents");
    }
    if args.subject == Subject::RuntimeDeferred {
        command.push_str(" --subject runtime_deferred");
    }
    if args.subject == Subject::RuntimeWorkspace {
        command.push_str(" --subject runtime_workspace");
    }
    if args.subject == Subject::Native {
        command.push_str(" --subject native");
    }
    if let Some(turns) = args.scale {
        command.push_str(&format!(" --scale {turns}"));
    }
    if args.mutated() {
        command.push_str(" --mutation ");
        command.push_str(args.mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    args: WriteSetArgs,
    totals: &WriteSetStats,
) -> ExitCode {
    for invariant in Invariant::ALL {
        let at = invariant.index();
        println!(
            "INVARIANT {} checked={} failed={} first_seed={}",
            invariant.name(),
            totals.checked[at],
            totals.failed[at],
            totals.first[at].map_or_else(|| "-".to_owned(), |seed| seed.to_string())
        );
    }
    println!(
        "RESULT seeds={}..{} scenario={SCENARIO} layout={:?} mutation={} passed={passed} failed={failed} twice={twice} stats={}",
        seeds.start,
        seeds.end,
        args.layout,
        args.mutation.name(),
        totals.summary()
    );
    if args.layout == Layout::Current {
        let held: Vec<_> = current::FAILING
            .iter()
            .filter(|invariant| totals.failed[invariant.index()] == 0)
            .map(|invariant| invariant.name())
            .collect();
        if held.is_empty() {
            println!(
                "LAYOUT current breaks {}",
                current::FAILING.map(Invariant::name).join(",")
            );
            return ExitCode::SUCCESS;
        }
        println!("LAYOUT current unexpectedly holds {}", held.join(","));
        return ExitCode::FAILURE;
    }
    let uncovered = totals.uncovered(args.subject);
    if !args.mutated() {
        if failed == 0 && (totals.seeds < COVERAGE_SEEDS || uncovered.is_empty()) {
            return ExitCode::SUCCESS;
        }
        if !uncovered.is_empty() {
            println!(
                "COVERAGE {SCENARIO} points never reached: {}",
                uncovered.join(",")
            );
        }
        return ExitCode::FAILURE;
    }
    if failed > 0 {
        println!("MUTATION {} caught by {failed} seeds", args.mutation.name());
        ExitCode::SUCCESS
    } else {
        println!("MUTATION {} NOT caught", args.mutation.name());
        ExitCode::FAILURE
    }
}
