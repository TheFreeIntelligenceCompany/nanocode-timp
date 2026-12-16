use std::{
    future::Future,
    ops::Range,
    path::PathBuf,
    pin::Pin,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    claude::{
        sim::Mutation as ClaudeMutation,
        transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    },
    durability::SessionStore,
};
use nanocode_backend_antigravity::sim::Mutation as GeminiMutation;
use nanocode_durability::sim::Mutation as DurabilityMutation;
use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, SqlStore,
    StoreError, StoreFuture,
};
use nanocode_sync::{Atom, Budget, StreamExt};
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Executor, Task},
    rng::{FNV_OFFSET, Rng, fnv},
};

mod rebuilt;
mod scan;
mod thought;

pub(crate) use thought::Thought;

pub type Heap = nanocode_sys::alloc::Counted<std::alloc::System>;

pub const RETAINED_PER_HISTORY_BYTE: f64 = 1.05;
pub const RETAINED_PER_MESSAGE_BYTES: usize = 1 << 10;
pub const RETAINED_CONSTANT_BYTES: usize = 2 << 20;
pub const TRANSIENT_PER_LARGEST_MESSAGE: usize = 4;
pub const TRANSIENT_PER_REQUEST_BODY: usize = 1;
pub const TRANSIENT_CONSTANT_BYTES: usize = 4 << 20;
pub const REOPEN_GROWTH_MAX: usize = 2;
/// Prompt-cache keep tasks one open session may run: a closed agent's task must end with it.
const KEEP_TASKS_PER_SESSION: u64 = 1;
const PLATEAU_GROWTH_NUMERATOR: usize = 5;
const PLATEAU_GROWTH_DENOMINATOR: usize = 4;
const HOST_LIMITS: [&str; 14] = [
    "PREFIX", "CACHE_KEY", "CACHE_FLOOR", "WIRE_REBUILD", "REPLAY", "BUDGET", "WRITE", "REOPEN", "FLAT", "BUILD", "SLOPE", "TAIL",
    "REPARSE", "LEAK",
];
const REBUILT_FIELD: &str = "rebuilt=on";

pub(crate) const SESSION: &str = "0190f5a2-7c1e-7000-8000-00000000a11c";
pub(crate) const TOOL: &str = "blob";
pub(crate) const CLAUDE_MODEL: &str = "claude-haiku-5-5";
pub(crate) const BASE_URL: &str = "http://model.sim/v1";
pub(crate) const COMPACT_MARK: &str = "CRITICAL: Respond with TEXT ONLY.";
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const MIB: f64 = 1_048_576.0;
const RATIO_FLOOR_BYTES: usize = 1 << 20;
const OBSERVED_CHUNK_BYTES: usize = 64 << 10;
const CLOUDFLARE_VALUE_BYTES: u64 = 8_388_608;
const PROFILES: &[Profile] = &[
    Profile {
        name: "mixed",
        results: (200, 64 << 10),
        thought: None,
    },
    Profile {
        name: "tools",
        results: (1 << 10, 64 << 10),
        thought: None,
    },
    Profile {
        name: "chat",
        results: (64, 2 << 10),
        thought: None,
    },
    Profile {
        name: "agent",
        results: (200, 16 << 10),
        thought: None,
    },
    Profile {
        name: "thinking",
        results: (64 << 10, 1 << 20),
        thought: Some(Thought {
            thinking: (64 << 10, 512 << 10),
            signature: (512, 4 << 10),
            input: (16 << 10, 512 << 10),
        }),
    },
    Profile {
        name: RECORD_PROFILE,
        results: (200, 2 << 10),
        thought: Some(Thought {
            thinking: (4 << 20, 4 << 20),
            signature: (512, 512),
            input: (3_700_000, 3_700_000),
        }),
    },
    Profile {
        name: INPUT_PROFILE,
        results: (200, 2 << 10),
        thought: Some(Thought {
            thinking: (64 << 10, 64 << 10),
            signature: (512, 512),
            input: (6_000_000, 6_000_000),
        }),
    },
    Profile {
        name: RESPONSE_PROFILE,
        results: (200, 2 << 10),
        thought: Some(Thought {
            thinking: (2 << 20, 2 << 20),
            signature: (512, 512),
            input: (1_500_000, 1_500_000),
        }),
    },
];
const RESPONSE_PROFILE: &str = "response";
const RECORD_PROFILE: &str = "record";
const INPUT_PROFILE: &str = "input";
const GATE: &str = include_str!("../memory-gate.txt");
const STEP_TRANSIENT_ALLOC: &str = "step_transient_alloc";
const CONTENTS_COPIED: &str = "contents_copied";
static STEP_TRANSIENT_BYTES: AtomicUsize = AtomicUsize::new(0);
static THREADS: AtomicBool = AtomicBool::new(false);

type Opened<'a> = Pin<Box<dyn Future<Output = Result<nanocode::Agent, String>> + 'a>>;
type Build = fn(&Arc<Model>, Option<SessionStore>, Tools) -> Result<Nanocode, String>;

pub struct Backend {
    pub name: &'static str,
    pub array: &'static [u8],
    pub volatile: &'static [&'static [u8]],
    pub edits: &'static [&'static [u8]],
    pub floored: bool,
    pub runtime: Build,
    pub spawn: for<'a> fn(&'a Nanocode, bool) -> Opened<'a>,
    pub extract: fn() -> Arc<dyn nanocode_gates::Extract>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Reopen {
    Never,
    Open,
    Loaded,
    Replay,
    Marks,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Store {
    Pages,
    Memo,
    Gates,
}

pub struct Mode {
    pub name: &'static str,
    pub durable: bool,
    pub store: Store,
    pub reopen: Reopen,
}

struct Profile {
    name: &'static str,
    results: (usize, usize),
    thought: Option<Thought>,
}

impl Profile {
    fn named(name: &str) -> Option<&'static Self> {
        PROFILES.iter().find(|profile| profile.name == name)
    }
}

pub const BACKENDS: &[Backend] = &[
    Backend {
        name: "claude",
        array: b"messages",
        volatile: &[],
        edits: &[b"[Old tool result content cleared]"],
        floored: true,
        runtime: claude_runtime,
        spawn: claude_spawn,
        extract: || Arc::new(nanocode::claude::durability::ClaudeExtract::new(Vec::new())),
    },
    Backend {
        name: "codex",
        array: b"input",
        volatile: &[b"client_metadata"],
        edits: &[],
        floored: false,
        runtime: codex_runtime,
        spawn: codex_spawn,
        extract: || {
            Arc::new(nanocode_backend_codex::durability::CodexExtract::new(
                false,
                Vec::new(),
            ))
        },
    },
    Backend {
        name: "gemini",
        array: b"contents",
        // The trajectory step in each request's labels.
        volatile: &[b"labels"],
        edits: &[b"[Old tool result content cleared]"],
        floored: false,
        runtime: gemini_runtime,
        spawn: gemini_spawn,
        extract: || {
            Arc::new(nanocode_backend_antigravity::AntigravityExtract::new(
                Vec::new(),
            ))
        },
    },
];

pub const MODES: &[Mode] = &[
    Mode {
        name: "paged",
        durable: true,
        store: Store::Pages,
        reopen: Reopen::Never,
    },
    Mode {
        name: "memo",
        durable: true,
        store: Store::Memo,
        reopen: Reopen::Loaded,
    },
    Mode {
        name: "reload",
        durable: true,
        store: Store::Pages,
        reopen: Reopen::Open,
    },
    Mode {
        name: "replay",
        durable: true,
        store: Store::Pages,
        reopen: Reopen::Replay,
    },
    Mode {
        name: "gates",
        durable: true,
        store: Store::Gates,
        reopen: Reopen::Never,
    },
    Mode {
        name: "gates_reopen",
        durable: true,
        store: Store::Gates,
        reopen: Reopen::Marks,
    },
];

#[derive(Clone, Copy, PartialEq, Eq)]
struct Peak {
    measured: usize,
    margin: usize,
}

impl Peak {
    const fn limit(self) -> usize {
        self.measured + self.margin
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Rule {
    #[default]
    History,
    Index,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Full,
    Retained,
    Limits,
    Peak,
    Report,
    Measure,
}

#[derive(Clone, Copy, Default)]
struct Case {
    turns: Option<u64>,
    rounds: Option<u64>,
    profile: Option<&'static Profile>,
    rule: Rule,
    compact: Option<u64>,
    budget: Option<u64>,
    reopen: Option<usize>,
    plateau: bool,
    slope: Option<u64>,
    row_bytes: Option<u64>,
    released: bool,
    defaults: bool,
    threads: bool,
    blob_runs: bool,
    rebuilt: bool,
}

#[derive(Clone)]
struct Gated {
    combo: String,
    verdict: Verdict,
    peak: Option<Peak>,
    case: Case,
    line: String,
}

impl Gated {
    fn parse(entry: &str) -> Option<Self> {
        let mut fields = entry.split_whitespace();
        let first = fields.next()?;
        let (combo, verdict) = match first.split_once('=') {
            Some((combo, "retained")) => (combo, Verdict::Retained),
            Some((combo, "peak")) => (combo, Verdict::Peak),
            Some((combo, "report")) => (combo, Verdict::Report),
            Some((combo, "measure")) => (combo, Verdict::Measure),
            Some((combo, "limits")) => (combo, Verdict::Limits),
            Some(_) => return None,
            None => (first, Verdict::Full),
        };
        let (mut measured, mut margin) = (None, None);
        let mut case = Case::default();
        for field in fields {
            match field.split_once('=')? {
                ("peak_bytes", bytes) => measured = Some(bytes.parse().ok()?),
                ("margin_bytes", bytes) => margin = Some(bytes.parse().ok()?),
                ("turns", turns) => case.turns = Some(turns.parse().ok()?),
                ("rounds", rounds) => case.rounds = Some(rounds.parse().ok()?),
                ("profile", name) => case.profile = Some(Profile::named(name)?),
                ("rule", "index") => case.rule = Rule::Index,
                ("compact", turns) => case.compact = Some(turns.parse().ok()?),
                ("formats", "released") => case.released = true,
                ("formats", "default") => case.defaults = true,
                ("layout", "blob_runs") => case.blob_runs = true,
                ("budget", bytes) => case.budget = Some(bytes.parse().ok()?),
                ("reopen_bytes", bytes) => case.reopen = Some(bytes.parse().ok()?),
                ("flat", "plateau") => case.plateau = true,
                ("slope_ppm", ppm) => case.slope = Some(ppm.parse().ok()?),
                ("row_bytes", bytes) => case.row_bytes = Some(bytes.parse().ok()?),
                ("threads", "on") => case.threads = true,
                ("rebuilt", "on") => case.rebuilt = true,
                _ => return None,
            }
        }
        let peak = match (measured, margin) {
            (Some(measured), Some(margin)) => Some(Peak { measured, margin }),
            (None, None) => None,
            _ => return None,
        };
        let line = entry
            .split_whitespace()
            .filter(|field| *field != REBUILT_FIELD)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !line.contains(REBUILT_FIELD),
            "a line run elsewhere is not run elsewhere again"
        );
        Some(Self {
            combo: combo.to_owned(),
            verdict,
            peak,
            case,
            line,
        })
    }

    fn file() -> Vec<Self> {
        GATE.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| Self::parse(line).expect("memory-gate.txt lines parse"))
            .collect()
    }

    fn gated(&self) -> bool {
        matches!(
            self.verdict,
            Verdict::Full
                | Verdict::Retained
                | Verdict::Limits
                | Verdict::Peak
        )
    }

    fn thinking(&self) -> bool {
        self.case
            .profile
            .is_some_and(|profile| profile.thought.is_some())
    }

    fn profiled(&self, name: &str) -> bool {
        self.case
            .profile
            .is_some_and(|profile| profile.name == name)
    }
}

#[derive(Clone)]
struct Options {
    turns: u64,
    rounds: u64,
    min: usize,
    max: usize,
    thought: Option<Thought>,
    compact: Option<u64>,
    budget: Option<u64>,
    reopen: Option<usize>,
    plateau: bool,
    slope: Option<u64>,
    row_bytes: u64,
    released: bool,
    /// Writes only the default formats under a budget, as consumers do, rather than the newest
    /// Claude format and model_out_refs that a budget otherwise releases.
    defaults: bool,
    blob_runs: bool,
    seed: u64,
    only: Vec<Gated>,
    gate: bool,
    gate_transient: bool,
    step_transient: bool,
    budget_overrun: bool,
    claude: ClaudeMutation,
    stop_on_breach: bool,
    watched: &'static [&'static str],
    verbose: bool,
    retained_k: f64,
    retained_m: usize,
    gemini_copies: bool,
    threads: bool,
    mutation: MemoryMutation,
    extra: Vec<String>,
}

impl Options {
    const fn defaults() -> Self {
        Self {
            turns: 60,
            rounds: 16,
            min: 200,
            max: 64 << 10,
            thought: None,
            compact: None,
            released: false,
            defaults: false,
            blob_runs: false,
            budget: None,
            reopen: None,
            plateau: false,
            slope: None,
            row_bytes: CLOUDFLARE_VALUE_BYTES,
            seed: 1,
            only: Vec::new(),
            gate: false,
            gate_transient: true,
            step_transient: false,
            budget_overrun: false,
            claude: ClaudeMutation::None,
            stop_on_breach: false,
            watched: &[],
            verbose: false,
            retained_k: RETAINED_PER_HISTORY_BYTE,
            retained_m: RETAINED_PER_MESSAGE_BYTES,
            gemini_copies: false,
            threads: false,
            mutation: MemoryMutation::None,
            extra: Vec::new(),
        }
    }

    fn parse(args: &[String]) -> Option<Self> {
        let mut options = Self::defaults();
        let mut passed = args.iter();
        while let Some(flag) = passed.next() {
            if flag == "--only" {
                passed.next();
            } else {
                options.extra.push(flag.clone());
            }
        }
        let mut rest = args.iter();
        while let Some(flag) = rest.next() {
            match flag.as_str() {
                "--memory-gate" => options.gate = true,
                "--memory-gate-retained" => {
                    options.gate = true;
                    options.gate_transient = false;
                }
                "--verbose" => options.verbose = true,
                "--turns" => options.turns = rest.next()?.parse().ok()?,
                "--rounds" => options.rounds = rest.next()?.parse().ok()?,
                "--min-bytes" => options.min = rest.next()?.parse().ok()?,
                "--max-bytes" => options.max = rest.next()?.parse().ok()?,
                "--seed" => options.seed = rest.next()?.parse().ok()?,
                "--retained-k" => options.retained_k = rest.next()?.parse().ok()?,
                "--retained-m" => options.retained_m = rest.next()?.parse().ok()?,
                "--size-profile" => options.profiled(Profile::named(rest.next()?)?),
                "--memory-budget" => options.budget = Some(rest.next()?.parse().ok()?),
                "--reopen-bytes" => options.reopen = Some(rest.next()?.parse().ok()?),
                "--row-bytes" => options.row_bytes = rest.next()?.parse().ok()?,
                "--compact" => options.compact = Some(rest.next()?.parse().ok()?),
                "--released" => options.released = true,
                "--only" => {
                    for entry in rest.next()?.split(',') {
                        options.only.push(Gated::parse(entry)?);
                    }
                }
                "--mutation" => options.mutated(MemoryMutation::parse(rest.next()?)?),
                _ => return None,
            }
        }
        (options.min > 0 && options.min <= options.max && options.rounds > 0).then_some(options)
    }

    fn mutated(&mut self, mutation: MemoryMutation) {
        self.step_transient = mutation == MemoryMutation::StepTransientAlloc;
        self.budget_overrun = mutation == MemoryMutation::BudgetOverrun;
        self.claude = mutation.claude();
        self.gemini_copies = mutation == MemoryMutation::ContentsCopied;
        self.mutation = mutation;
        assert!(
            !(self.step_transient && self.budget_overrun),
            "one mutation sets at most one harness allocation"
        );
    }

    fn profiled(&mut self, profile: &Profile) {
        (self.min, self.max) = profile.results;
        self.thought = profile.thought;
        assert!(self.min > 0, "a profile's tool results have bytes");
        assert!(self.min <= self.max, "a profile's size range is ordered");
    }

    fn applied(&self, case: Case) -> Self {
        let mut options = self.clone();
        options.turns = case.turns.unwrap_or(options.turns);
        options.rounds = case.rounds.unwrap_or(options.rounds);
        if let Some(profile) = case.profile {
            options.profiled(profile);
        }
        if case.rule == Rule::Index {
            options.retained_k = 0.0;
        }
        options.compact = case.compact.or(options.compact);
        options.released |= case.released;
        options.defaults |= case.defaults;
        options.blob_runs |= case.blob_runs;
        options.budget = case.budget.or(options.budget);
        options.reopen = case.reopen.or(options.reopen);
        options.plateau |= case.plateau;
        options.slope = case.slope.or(options.slope);
        options.row_bytes = case.row_bytes.unwrap_or(options.row_bytes);
        options.threads |= case.threads;
        assert!(options.rounds > 0, "a case runs at least one round");
        options
    }

    fn runs(&self) -> Vec<(&'static Backend, &'static Mode, Option<&Gated>)> {
        let combos: Vec<(&'static Backend, &'static Mode)> = BACKENDS
            .iter()
            .flat_map(|backend| MODES.iter().map(move |mode| (backend, mode)))
            .collect();
        if self.only.is_empty() {
            return combos
                .into_iter()
                .map(|(backend, mode)| (backend, mode, None))
                .collect();
        }
        self.only
            .iter()
            .flat_map(|only| {
                combos
                    .iter()
                    .filter(|(backend, mode)| {
                        let full = format!("{}/{}", backend.name, mode.name);
                        if only.combo.contains('/') {
                            full == only.combo
                        } else {
                            full.contains(only.combo.as_str())
                        }
                    })
                    .map(move |(backend, mode)| (*backend, *mode, Some(only)))
            })
            .collect()
    }

    fn gates_transient(&self, entry: Option<&Gated>) -> bool {
        self.gate_transient && entry.is_none_or(|only| only.verdict != Verdict::Retained)
    }
}

fn verdict(options: &Options, entry: Option<&Gated>, combo: &str, report: &Report) -> bool {
    let reopens: Vec<String> = report
        .reopens
        .iter()
        .map(|(turn, heap)| format!("{turn}={heap}"))
        .collect();
    println!(
        "{combo:<14} largest durable write {} B (limit {}), budget {}, slope {} ppm, reopen heap {}, tail past due {} B, {}{:016x}",
        report.write_max,
        report.write_limit,
        report
            .budget
            .map_or_else(|| "none".to_owned(), |budget| format!("{budget} B")),
        report
            .slope_ppm()
            .map_or_else(|| "-".to_owned(), |ppm| ppm.to_string()),
        if reopens.is_empty() {
            "-".to_owned()
        } else {
            reopens.join(" ")
        },
        report.tail_past,
        rebuilt::DIGEST_MARK,
        report.written
    );
    let line = report.line(combo);
    let breaches = report.breaches();
    if breaches.is_empty() {
        println!("{line}  PASS");
        return false;
    }
    let breaches_text = breaches.join("+");
    if entry.is_some_and(|only| !only.gated()) {
        println!("{line}  MEMORY {breaches_text} VIOLATION (report only)");
        return false;
    }
    if entry.is_some_and(|only| only.verdict == Verdict::Limits) {
        let limited = breaches.iter().any(|breach| HOST_LIMITS.contains(breach));
        let suffix = if limited { "" } else { " (limits only)" };
        println!("{line}  MEMORY {breaches_text} VIOLATION{suffix}");
        return limited;
    }
    if entry.is_some_and(|only| only.verdict == Verdict::Peak) && !Report::peak_gated(&breaches) {
        println!("{line}  MEMORY {breaches_text} VIOLATION (peak only)");
        return false;
    }
    println!("{line}  MEMORY {breaches_text} VIOLATION");
    options.gates_transient(entry) || breaches.iter().any(|breach| *breach != "TRANSIENT")
}

pub fn main(args: &[String]) -> ExitCode {
    let Some(options) = Options::parse(args) else {
        eprintln!(
            "usage: nanocode-sim --memory [--memory-gate | --memory-gate-retained] [--only 'BACKEND/MODE[=retained|=limits|=report|=measure] [peak_bytes=N margin_bytes=N] [turns=N] [rounds=N] [profile=P] [rule=index] [compact=N] [budget=N] [reopen_bytes=N] [row_bytes=N] [formats=released|default] [layout=blob_runs] [rebuilt=on]',...] [--mutation {}] [--turns N] [--rounds N] [--size-profile mixed|tools|chat|agent|thinking|record|response|input] [--memory-budget N] [--reopen-bytes N] [--row-bytes N] [--compact N] [--released] [--min-bytes N] [--max-bytes N] [--seed S] [--retained-k K] [--retained-m M] [--verbose]",
            MemoryMutation::names()
        );
        return ExitCode::FAILURE;
    };
    Heap::start();
    println!(
        "memory invariant: retained <= {} x history + {} B x messages + {} MiB, step transient <= {TRANSIENT_PER_REQUEST_BODY} x request body + {TRANSIENT_PER_LARGEST_MESSAGE} x largest message + {} MiB, wire prefix byte-stable",
        options.retained_k,
        options.retained_m,
        RETAINED_CONSTANT_BYTES >> 20,
        TRANSIENT_CONSTANT_BYTES >> 20
    );
    println!(
        "tool results {}..{} bytes, log-uniform",
        options.min, options.max
    );
    println!(
        "{:<14} {:>9} {:>6} {:>9} {:>7} {:>7} {:>7} {:>9} {:>8} {:>9} {:>9} {:>7}  verdict",
        "combo",
        "history",
        "msgs",
        "retained",
        "max",
        "final",
        "B/msg",
        "transient",
        "xbody",
        "peak",
        "limit",
        "prefix"
    );
    let mut breached = 0_usize;
    let mut broken = 0_usize;
    let mut failed = 0_usize;
    let runs = options.runs();
    for only in &options.only {
        if !runs
            .iter()
            .any(|(_, _, entry)| entry.is_some_and(|entry| std::ptr::eq(entry, only)))
        {
            failed += 1;
            println!("{:<14} ERROR no backend/mode runs this line: {}", only.combo, only.line);
        }
    }
    for (backend, mode, entry) in runs {
        let combo = format!("{}/{}", backend.name, mode.name);
        let run = entry.map_or_else(|| options.clone(), |only| options.applied(only.case));
        let measured = measure(backend, mode, &run, entry.and_then(|only| only.peak))
            .and_then(|report| rebuilt::judged(entry, &options, report));
        match measured {
            Ok(report) => {
                if let Some(wrong) = report.references.and_then(References::wrong) {
                    failed += 1;
                    println!("{combo:<14} ERROR {wrong}");
                }
                broken += usize::from(report.unstable > 0);
                breached += usize::from(verdict(&options, entry, &combo, &report));
            }
            Err(error) => {
                failed += 1;
                println!("{combo:<14} ERROR {error}");
            }
        }
    }
    if failed > 0 || broken > 0 || (options.gate && breached > 0) {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryMutation {
    None,
    StepTransientAlloc,
    BudgetOverrun,
    FirstTurnRehydrates,
    BufferRequestBody,
    ContentsCopied,
    ResumableReadsHistory,
    CommittedKeysOwned,
    AdmittedRunsUnjoined,
    GatesInputCopied,
    WireTypedKept,
    SharedPrefixCacheKey,
}

impl MemoryMutation {
    const ALL: [Self; 12] = [
        Self::None,
        Self::StepTransientAlloc,
        Self::BudgetOverrun,
        Self::FirstTurnRehydrates,
        Self::BufferRequestBody,
        Self::ContentsCopied,
        Self::ResumableReadsHistory,
        Self::CommittedKeysOwned,
        Self::AdmittedRunsUnjoined,
        Self::GatesInputCopied,
        Self::WireTypedKept,
        Self::SharedPrefixCacheKey,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::StepTransientAlloc => STEP_TRANSIENT_ALLOC,
            Self::BudgetOverrun => "budget_overrun",
            Self::FirstTurnRehydrates => "first_turn_rehydrates",
            Self::BufferRequestBody => "buffer_request_body",
            Self::ContentsCopied => CONTENTS_COPIED,
            Self::ResumableReadsHistory => "resumable_reads_history",
            Self::CommittedKeysOwned => "committed_keys_owned",
            Self::AdmittedRunsUnjoined => "admitted_runs_unjoined",
            Self::GatesInputCopied => "gates_input_copied",
            Self::WireTypedKept => "wire_typed_kept",
            Self::SharedPrefixCacheKey => "shared_prefix_cache_key",
        }
    }

    fn judges(self, entry: &Gated) -> bool {
        let peaked = !entry.thinking()
            && entry.gated()
            && entry.peak.is_some()
            && entry.case.reopen.is_none();
        let referring = entry.verdict == Verdict::Report
            && entry.case.budget.is_some()
            && false;
        let gates_reopen = entry.combo == "claude/gates_reopen" && entry.gated();
        match self {
            Self::None => peaked || referring || gates_reopen,
            Self::StepTransientAlloc => peaked,
            Self::BudgetOverrun => entry.case.budget.is_some() && entry.gated(),
            Self::FirstTurnRehydrates => {
                entry.case.reopen.is_some() && entry.gated() && entry.combo != "claude/cold"
            }
            Self::CommittedKeysOwned => entry.case.slope.is_some(),
            Self::BufferRequestBody => {
                entry.case.budget.is_some() && entry.peak.is_some() && entry.gated()
            }
            Self::ContentsCopied => peaked && entry.combo.starts_with("gemini/"),
            Self::ResumableReadsHistory => {
                entry.combo == "claude/memo" && entry.case.compact.is_some() && entry.gated()
            }
            Self::GatesInputCopied => {
                entry.profiled(INPUT_PROFILE)
                    && entry.peak.is_some()
                    && entry.combo == "claude/gates"
            }
            Self::AdmittedRunsUnjoined => {
                entry.verdict == Verdict::Measure
                    && entry.combo == "claude/log"
                    && entry.peak.is_some()
                    && entry.case.compact.is_some()
                    && entry.case.budget.is_none()
            }
            Self::WireTypedKept => {
                !entry.thinking()
                    && (entry.combo == "claude/memo" || entry.combo == "claude/gates")
                    && entry.gated()
                    && entry.profiled("tools")
            }
            Self::SharedPrefixCacheKey => {
                entry.combo == "codex/paged" && entry.gated()
            }
        }
    }

    const fn longest(self) -> bool {
        matches!(
            self,
            Self::FirstTurnRehydrates
                | Self::AdmittedRunsUnjoined
                )
    }

    const fn watched(self) -> &'static [&'static str] {
        match self {
            Self::None
            | Self::StepTransientAlloc
            | Self::ContentsCopied => &[],
            Self::WireTypedKept => &["PEAK", "REOPEN", "RETAINED"],
            Self::BudgetOverrun => &["BUDGET"],
            Self::FirstTurnRehydrates => {
                &["REOPEN", "FLAT", "BUDGET"]
            }
            Self::BufferRequestBody
            | Self::AdmittedRunsUnjoined
            | Self::GatesInputCopied => &["PEAK"],
            Self::CommittedKeysOwned => &["SLOPE"],
            Self::ResumableReadsHistory => &["TRANSIENT", "PEAK"],
            Self::SharedPrefixCacheKey => &["CACHE_KEY"],
        }
    }

    const fn claude(self) -> ClaudeMutation {
        match self {
            Self::None
            | Self::StepTransientAlloc
            | Self::BudgetOverrun
            | Self::ContentsCopied
            | Self::ResumableReadsHistory
            | Self::CommittedKeysOwned
            | Self::GatesInputCopied => ClaudeMutation::None,
            Self::FirstTurnRehydrates => {
                ClaudeMutation::FirstTurnRehydratesConversation
            }
            Self::BufferRequestBody => ClaudeMutation::BufferRequestBody,
            Self::AdmittedRunsUnjoined => ClaudeMutation::AdmittedRunsUnjoined,
            Self::WireTypedKept => ClaudeMutation::WireTypedKept,
            Self::SharedPrefixCacheKey => ClaudeMutation::None,
        }
    }

    const fn durability_core(self) -> nanocode_durability_core::sim::Mutation {
        match self {
            _ => nanocode_durability_core::sim::Mutation::None,
        }
    }

    const fn gates(self) -> nanocode_gates::sim::Mutation {
        match self {
            Self::GatesInputCopied => nanocode_gates::sim::Mutation::BlobsCopied,
            _ => nanocode_gates::sim::Mutation::None,
        }
    }

    const fn codex(self) -> nanocode_backend_codex::sim::Mutation {
        match self {
            Self::SharedPrefixCacheKey => nanocode_backend_codex::sim::Mutation::SharedPrefixCacheKey,
            _ => nanocode_backend_codex::sim::Mutation::None,
        }
    }

    const fn durability(self) -> DurabilityMutation {
        match self {
            Self::ResumableReadsHistory => DurabilityMutation::ResumableReadsHistory,
            Self::CommittedKeysOwned => DurabilityMutation::CommittedKeysOwned,
            _ => DurabilityMutation::None,
        }
    }

    pub fn names() -> String {
        Self::ALL[1..]
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryStats {
    pub seeds: u64,
    pub turns: u64,
    pub peak_bytes_max: u64,
}

impl MemoryStats {
    pub fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.turns += other.turns;
        self.peak_bytes_max = self.peak_bytes_max.max(other.peak_bytes_max);
    }
}

fn gated_combo(gated: &Gated) -> Option<(&'static Backend, &'static Mode)> {
    BACKENDS.iter().find_map(|backend| {
        MODES
            .iter()
            .find(|mode| gated.combo == format!("{}/{}", backend.name, mode.name))
            .map(|mode| (backend, mode))
    })
}

fn judged(seed: u64, mutation: MemoryMutation, totals: &mut MemoryStats) -> Option<String> {
    let mut gated: Vec<Gated> = Gated::file()
        .into_iter()
        .filter(|entry| mutation.judges(entry))
        .collect();
    if mutation.longest() {
        let turns_max = gated.iter().map(|entry| entry.case.turns).max().flatten();
        gated.retain(|entry| entry.case.turns == turns_max);
        assert!(
            gated.iter().all(|entry| entry.case.turns == turns_max),
            "a longest-line canary runs only on the longest line it judges"
        );
    }
    if gated.is_empty() {
        return Some(format!(
            "memory-gate.txt lists no combo that mutation {} judges",
            mutation.name()
        ));
    }
    let at = usize::try_from(seed % gated.len() as u64).expect("a combo index fits");
    let entry = gated[at].clone();
    let Some((backend, mode)) = gated_combo(&entry) else {
        return Some(format!("memory-gate.txt names no combo {}", entry.combo));
    };
    let mut options = Options::defaults().applied(entry.case);
    if seed != 0 && (entry.combo == "claude/gates" || entry.combo == "claude/gates_reopen") {
        options.seed = seed;
    }
    options.gate = true;
    options.gate_transient = entry.verdict == Verdict::Full;
    options.mutated(mutation);
    // A peak-only combo breaches its retained bound from the start, and a thread's mutation
    // fails a later turn rather than breaching a gate, so their runs go on.
    options.stop_on_breach = !matches!(
        mutation,
        MemoryMutation::None | MemoryMutation::ContentsCopied
    );
    options.watched = mutation.watched();
    options.only = vec![entry.clone()];
    Heap::start();
    let measured = measure(backend, mode, &options, entry.peak)
        .and_then(|report| rebuilt::judged(Some(&entry), &options, report));
    let report = match measured {
        Ok(report) => report,
        Err(error) => return Some(format!("memory {}: {error}", entry.combo)),
    };
    totals.seeds += 1;
    totals.turns += report.turns;
    totals.peak_bytes_max = totals.peak_bytes_max.max(report.peak as u64);
    if let Some(wrong) = report.references.and_then(References::wrong) {
        return Some(format!("memory {}: {wrong}", entry.combo));
    }
    if mutation == MemoryMutation::None && entry.verdict == Verdict::Report {
        return (report.unstable > 0).then(|| {
            format!(
                "memory {}: {} requests broke the wire prefix",
                entry.combo, report.unstable
            )
        });
    }
    let breaches = report.breaches();
    let caught = match entry.verdict {
        Verdict::Peak => Report::peak_gated(&breaches),
        _ => report.caught(&options),
    };
    caught.then(|| {
        format!(
            "memory {}: {} breached: peak {} B past limit {}, transient {} B",
            entry.combo,
            breaches.join("+"),
            report.peak,
            report
                .peak_limit
                .map_or_else(|| "none".to_owned(), |limit| format!("{limit} B")),
            report.transient
        )
    })
}

pub fn judge(
    seed: u64,
    mutation: MemoryMutation,
    twice: bool,
    verbose: bool,
    totals: &mut MemoryStats,
) -> Option<String> {
    let first = judged(seed, mutation, totals);
    if verbose {
        println!("seed {seed} memory stats={totals:?}");
    }
    if first.is_some() || !twice {
        return first;
    }
    judged(seed, mutation, totals)
}

pub fn replay(seed: u64, mutation: MemoryMutation) -> String {
    let mut command = format!("nanocode-sim --scenario memory --seed {seed}");
    if mutation != MemoryMutation::None {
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
    mutation: MemoryMutation,
    totals: &MemoryStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=memory mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        MemoryMutation::None if failed == 0 => ExitCode::SUCCESS,
        MemoryMutation::None => ExitCode::FAILURE,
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

#[derive(Default)]
struct Report {
    turns: u64,
    history: usize,
    messages: usize,
    largest: usize,
    retained: usize,
    ratio_max: f64,
    ratio_final: f64,
    retained_over: bool,
    transient: usize,
    transient_over: bool,
    peak: usize,
    peak_limit: Option<usize>,
    budget: Option<usize>,
    write_max: u64,
    write_limit: u64,
    reopens: Vec<(u64, usize)>,
    reopen_limit: Option<usize>,
    keep_tasks_max: u64,
    keep_limit: Option<u64>,
    plateau: bool,
    slope_limit: Option<u64>,
    kept_first: Option<(usize, usize)>,
    body: usize,
    requests: u64,
    unstable: u64,
    shared_cache_key: u64,
    unfloored_clear: u64,
    wire_rebuilds: u64,
    wire_rebuild_limit: Option<u64>,
    replayed_calls: u64,
    references: Option<References>,
    written: u64,
    rebuilt_differs: bool,
    tail_past: u64,
    reparsed: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct References {
    referred: u64,
    blobbed: u64,
}

impl References {
    fn wrong(self) -> Option<String> {
        if self.referred == 0 {
            return Some(
                "a log session under a memory budget wrote no model output by reference".to_owned(),
            );
        }
        (self.blobbed > 0).then(|| {
            format!(
                "{} of {} model outputs by reference stored their response as a blob",
                self.blobbed, self.referred
            )
        })
    }
}

impl Report {
    fn line(&self, combo: &str) -> String {
        format!(
            "{combo:<14} {:>8.1}M {:>6} {:>8.1}M {:>7.2} {:>7.2} {:>7.0} {:>8.1}M {:>8.2} {:>9} {:>9} {:>7}",
            self.history as f64 / MIB,
            self.messages,
            self.retained as f64 / MIB,
            self.ratio_max,
            self.ratio_final,
            self.retained.saturating_sub(self.history) as f64 / self.messages.max(1) as f64,
            self.transient as f64 / MIB,
            self.transient as f64 / self.body.max(1) as f64,
            self.peak,
            self.peak_limit
                .map_or_else(|| "-".to_owned(), |limit| limit.to_string()),
            if self.unstable == 0 {
                "stable"
            } else {
                "broken"
            },
        )
    }

    /// Retained bytes the run gained per million bytes of history after its first turn: what a
    /// session keeps for each record it has written, when its agent is closed and reopened.
    fn slope_ppm(&self) -> Option<u64> {
        let (history, retained) = self.kept_first?;
        let grown = self
            .history
            .checked_sub(history)
            .filter(|grown| *grown > 0)?;
        let kept = self.retained.saturating_sub(retained) as u128;
        u64::try_from(kept * 1_000_000 / grown as u128).ok()
    }

    fn caught(&self, options: &Options) -> bool {
        if options.watched.is_empty() {
            return self.gating(options.gate_transient);
        }
        self.breaches()
            .iter()
            .any(|breach| options.watched.contains(breach))
    }

    /// Whether breaches hold one a peak-only combo gates: its peak, its wire prefix or a replay.
    fn peak_gated(breaches: &[&str]) -> bool {
        breaches
            .iter()
            .any(|breach| !matches!(*breach, "RETAINED" | "TRANSIENT"))
    }

    fn gating(&self, gate_transient: bool) -> bool {
        self.breaches()
            .iter()
            .any(|breach| gate_transient || *breach != "TRANSIENT")
    }

    /// Whether the reopen heap grows with the session. A line gated on its first reopen breaches
    /// past twice that heap. A flat=plateau line, whose budget lets a reopen keep records up to a
    /// share of it, breaches when its later half of reopens peaks more than a quarter above its
    /// earlier half: the heap may climb toward the budget, but must level off.
    fn grew(&self) -> bool {
        let heaps = self
            .reopens
            .iter()
            .map(|(_, heap)| *heap)
            .collect::<Vec<_>>();
        if self.plateau {
            let (early, late) = heaps.split_at(heaps.len() / 2);
            let (Some(early), Some(late)) = (early.iter().max(), late.iter().max()) else {
                return false;
            };
            return late * PLATEAU_GROWTH_DENOMINATOR > early * PLATEAU_GROWTH_NUMERATOR;
        }
        heaps
            .first()
            .is_some_and(|first| heaps.iter().any(|heap| *heap > REOPEN_GROWTH_MAX * first))
    }

    fn breaches(&self) -> Vec<&'static str> {
        let mut breaches = Vec::new();
        if self.retained_over {
            breaches.push("RETAINED");
        }
        if self.transient_over {
            breaches.push("TRANSIENT");
        }
        if self.peak_limit.is_some_and(|limit| self.peak > limit) {
            breaches.push("PEAK");
        }
        if self.unstable > 0 {
            breaches.push("PREFIX");
        }
        if self.shared_cache_key > 0 {
            breaches.push("CACHE_KEY");
        }
        if self.unfloored_clear > 0 {
            breaches.push("CACHE_FLOOR");
        }
        if self
            .wire_rebuild_limit
            .is_some_and(|limit| self.wire_rebuilds > limit)
        {
            breaches.push("WIRE_REBUILD");
        }
        if self.replayed_calls > 0 {
            breaches.push("REPLAY");
        }
        if self.budget.is_some_and(|budget| self.peak > budget) {
            breaches.push("BUDGET");
        }
        if self.write_max > self.write_limit {
            breaches.push("WRITE");
        }
        if let Some(limit) = self.reopen_limit
            && self.reopens.iter().any(|(_, heap)| *heap > limit)
        {
            breaches.push("REOPEN");
        }
        if self.grew() {
            breaches.push("FLAT");
        }
        if self
            .keep_limit
            .is_some_and(|limit| self.keep_tasks_max > limit)
        {
            breaches.push("LEAK");
        }
        if self.rebuilt_differs {
            breaches.push("BUILD");
        }
        if let Some(limit) = self.slope_limit
            && self.slope_ppm().is_some_and(|ppm| ppm > limit)
        {
            breaches.push("SLOPE");
        }
        if self.tail_past > 0 {
            breaches.push("TAIL");
        }
        if self.reparsed > 0 {
            breaches.push("REPARSE");
        }
        breaches
    }

    fn sample(
        &mut self,
        options: &Options,
        (retained, transient, peak): (usize, usize, usize),
        model: &Model,
    ) {
        let (history, messages, largest, body) = (
            model.history(),
            model.messages(),
            model.largest(),
            model.body(),
        );
        self.kept_first.get_or_insert((history, retained));
        self.history = history;
        self.messages = messages;
        self.largest = largest;
        self.retained = retained;
        self.transient = self.transient.max(transient);
        self.peak = self.peak.max(peak);
        let ratio = retained as f64 / history.max(1) as f64;
        if history >= RATIO_FLOOR_BYTES {
            self.ratio_max = self.ratio_max.max(ratio);
        }
        self.ratio_final = ratio;
        let allowed = options.retained_k * history as f64
            + (options.retained_m * messages) as f64
            + RETAINED_CONSTANT_BYTES as f64;
        self.retained_over |= retained as f64 > allowed;
        self.transient_over |= transient
            > TRANSIENT_PER_REQUEST_BODY * body
                + TRANSIENT_PER_LARGEST_MESSAGE * largest
                + TRANSIENT_CONSTANT_BYTES;
        self.body = body;
    }
}

fn measure(
    backend: &Backend,
    mode: &Mode,
    options: &Options,
    peak: Option<Peak>,
) -> Result<Report, String> {
    let label = format!("memory {} {}", backend.name, mode.name);
    let result = std::cell::RefCell::new(None);
    let clock = Clock::new();
    crate::host::enter(options.seed, &clock);
    let mut executor = Executor::new(Arc::clone(&clock), Rng::derive(options.seed, &label));
    let task: Task<'_> = Box::pin(async {
        result.replace(Some(session(backend, mode, options, peak).await));
    });
    let ended = executor.run(vec![task], None);
    let stuck = match ended {
        crate::executor::Ended::Finished => None,
        crate::executor::Ended::Crashed => Some("crashed"),
        crate::executor::Ended::Stuck => Some("stuck"),
    };
    drop(executor);
    loop {
        let spawned = crate::host::spawned();
        if spawned.is_empty() {
            break;
        }
        drop(spawned);
    }
    STEP_TRANSIENT_BYTES.store(0, Ordering::Release);
    result
        .into_inner()
        .unwrap_or_else(|| {
            Err(format!(
                "the session did not finish: the executor {}",
                stuck.unwrap_or("returned early")
            ))
        })
        .map(|mut report| {
            report.peak_limit = peak.map(Peak::limit);
            report
        })
}

async fn session(
    backend: &Backend,
    mode: &Mode,
    options: &Options,
    peak: Option<Peak>,
) -> Result<Report, String> {
    let transient = match (options.step_transient, peak) {
        (false, _) => 0,
        (true, Some(peak)) => peak.limit(),
        (true, None) => return Err(format!("{STEP_TRANSIENT_ALLOC} sizes from a peak limit")),
    };
    let transient = match (options.budget_overrun, options.budget) {
        (false, _) => transient,
        (true, Some(budget)) => usize::try_from(budget).expect("a budget fits") + 1,
        (true, None) => return Err("budget_overrun sizes from a budget".to_owned()),
    };
    STEP_TRANSIENT_BYTES.store(transient, Ordering::Release);
    THREADS.store(options.threads, Ordering::Release);
    nanocode::claude::sim::mutate(options.claude);
    nanocode_backend_codex::sim::mutate(options.mutation.codex());
    nanocode::claude::sim::verify_request_bodies(
        options.mutation == MemoryMutation::None
            && backend.name == "claude"
            && mode.name == "cold"
            && options.turns == 450
            && options.reopen == Some(33_554_432)
            && !options.released,
    );
    nanocode_durability::sim::mutate(options.mutation.durability());
    nanocode_durability_core::sim::mutate(options.mutation.durability_core());
    nanocode_gates::sim::mutate(options.mutation.gates());
    release_formats(
        options.released,
        options.budget.is_some() && !options.defaults,
    );
    if options.gemini_copies {
        nanocode_backend_antigravity::sim::mutate(GeminiMutation::ContentsCopied);
    }
    let disk = Disk::create(backend.name, mode.name)?;
    let outcome = run(backend, mode, options, &disk, peak).await;
    let written = disk.digest();
    disk.remove();
    release_formats(false, false);
    nanocode::claude::sim::mutate(ClaudeMutation::None);
    nanocode_backend_codex::sim::mutate(nanocode_backend_codex::sim::Mutation::None);
    nanocode::claude::sim::verify_request_bodies(false);
    nanocode_durability::sim::mutate(DurabilityMutation::None);
    nanocode_durability_core::sim::mutate(nanocode_durability_core::sim::Mutation::None);
    nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
    nanocode_backend_antigravity::sim::mutate(GeminiMutation::None);
    let mut report = outcome?;
    report.written = written?;
    Ok(report)
}

fn release_formats(released: bool, budgeted: bool) {
    nanocode::claude::sim::release_formats(released || budgeted);
}

struct Stores {
    session: Option<SessionStore>,
    largest: Arc<AtomicU64>,
}



impl Stores {
    async fn open(
        backend: &Backend,
        mode: &Mode,
        disk: &Disk,
        options: &Options,
    ) -> Result<Self, String> {
        let budget = options.budget;
        let largest = Arc::new(AtomicU64::new(0));
        if !mode.durable {
            return Ok(Self {
                session: None,
                largest,
            });
        }
        let store = match mode.store {
            Store::Gates => {
                let sqlite = crate::writeset::Lite::open_at(&disk.0.join("gates.sqlite"))?;
                let gates: nanocode_gates::SharedGates = Arc::new(
                    nanocode_gatelog::SqlGates::sole(sqlite)
                        .await
                        .map_err(|error| format!("gate log: {error}"))?,
                );
                let (store, logs) = nanocode_agent_host::gate_sessions(gates, (backend.extract)());
                GATE_FACTS.set(Some(Arc::clone(logs.facts())));
                let store = nanocode::session_store(store)
                    .map_err(|error| format!("session store: {error}"))?;
                store
            }
            Store::Pages | Store::Memo => {
                let lite = crate::writeset::Lite::open_at(&disk.0.join("records.sqlite"))?;
                let mut sql = SqlStore::new(Measured {
                    lite,
                    largest: Arc::clone(&largest),
                });
                sql.migrate()
                    .await
                    .map_err(|error| format!("records schema: {error}"))?;
                let store = nanocode::session_store(sql)
                    .map_err(|error| format!("session store: {error}"))?;
                store
            }
        };
        let store = if mode.store == Store::Memo {
            store.with_payload_memo()
        } else {
            store
        };
        let session = match budget {
            Some(bytes) => store.with_memory_budget(Budget::bounded(bytes)),
            None => store,
        };
        Ok(Self {
            session: Some(session),
            largest,
        })
    }


    fn largest_write(&self) -> u64 {
        self.largest.load(Ordering::Acquire)
    }

    async fn flush(&mut self) -> Result<(), String> { Ok(()) }
}




async fn run(
    backend: &Backend,
    mode: &Mode,
    options: &Options,
    disk: &Disk,
    peak: Option<Peak>,
) -> Result<Report, String> {
    let model = Arc::new(Model::new(backend, options));
    let mut stores = Stores::open(backend, mode, disk, options).await?;
    let runtime = (backend.runtime)(&model, stores.session.clone(), tools())?;
    let baseline = Heap::count().live;
    let keep_tasks = nanocode::claude::sim::keep_tasks();
    let mut report = Report {
        peak_limit: peak.map(Peak::limit),
        budget: options
            .budget
            .map(|bytes| usize::try_from(bytes).expect("a budget fits")),
        reopen_limit: options.reopen,
        keep_limit: (backend.name == "claude" && mode.reopen != Reopen::Never)
            .then_some(KEEP_TASKS_PER_SESSION),
        plateau: options.plateau,
        slope_limit: options.slope,
        write_limit: options.row_bytes,
        ..Report::default()
    };
    let reparsed = nanocode::claude::sim::records_reparsed();
    let wire_rebuilds_before = nanocode::claude::sim::wire_rebuilds();
    let marks = marks(mode, options.turns, options.compact, options.seed);
    let total = options.turns
        + u64::from(matches!(
            mode.reopen,
            Reopen::Marks
        ));
    let mut agent = Some((backend.spawn)(&runtime, mode.durable).await?);
    for turn in 0..total {
        let start = Heap::reset_peak();
        let held = if marks.contains(&turn) {
            let session = stores.session.as_ref();
            let heap = reopened(&runtime, session, &model, &mut agent, (turn, baseline)).await?;
            report.reopens.push((turn, heap));
            Heap::count().live
        } else {
            let session = stores.session.as_ref();
            turned(&runtime, session, mode, &model, &mut agent, turn).await?
        };
        report.write_max = stores.largest_write();
        report.keep_tasks_max = report
            .keep_tasks_max
            .max(nanocode::claude::sim::keep_tasks().saturating_sub(keep_tasks));
        let end = Heap::count();
        let retained = end.live.saturating_sub(baseline);
        let transient = end.peak.saturating_sub(start.max(end.live).max(held));
        report.sample(options, (retained, transient, end.peak), &model);
        report.turns = turn + 1;
        if options.verbose {
            println!(
                "  turn {turn}: history {:.2} MiB retained {:.2} MiB transient {:.2} MiB peak {} B",
                model.history() as f64 / MIB,
                retained as f64 / MIB,
                transient as f64 / MIB,
                end.peak
            );
        }
        if options.stop_on_breach && report.caught(options) {
            break;
        }
    }
    report.reparsed = nanocode::claude::sim::records_reparsed() - reparsed;
    report.requests = model.requests.load(Ordering::Acquire);
    report.unstable = model.unstable.load(Ordering::Acquire);
    report.shared_cache_key = model.shared_cache_key.load(Ordering::Acquire);
    report.unfloored_clear = model.unfloored_clear.load(Ordering::Acquire);
    report.wire_rebuilds =
        nanocode::claude::sim::wire_rebuilds().saturating_sub(wire_rebuilds_before);
    report.wire_rebuild_limit = (backend.name == "claude").then_some(0);
    report.replayed_calls = model.replayed.load(Ordering::Acquire);
    close(agent.take()).await;
    drop(runtime.shutdown().await);
    stores.flush().await?;
    Ok(report)
}

fn marks(mode: &Mode, turns: u64, compact: Option<u64>, seed: u64) -> Vec<u64> {
    if mode.store == Store::Gates && mode.reopen == Reopen::Marks && turns >= 8 {
        if seed != Options::defaults().seed {
            let mut rng = Rng::derive(seed, "gates_reopen_marks");
            let mut chosen = std::collections::BTreeSet::new();
            if let Some(period) = compact.filter(|&p| p >= 2 && turns >= p * 2) {
                // Sample at a consistent seeded phase across compaction cycles so earlier and
                // later reopens compare like-for-like live history windows instead of comparing
                // a turn right after compaction against a full pre-compaction window.
                let cycles = turns / period;
                let half = (period / 2).max(1);
                let phase = half + rng.below(period - half + 1);
                let slots = cycles.min(4);
                for slot in 0..slots {
                    let cycle = if slots <= 1 {
                        0
                    } else {
                        (slot * (cycles - 1)) / (slots - 1)
                    };
                    let mark = (cycle * period + phase).min(turns);
                    if mark > 0 {
                        chosen.insert(mark);
                    }
                }
                if chosen.len() < 2 {
                    chosen.insert(period.min(turns));
                    chosen.insert(turns);
                }
            } else {
                let count = 2 + rng.below(3) as usize;
                for _ in 0..count {
                    let m = (turns / 4).max(2) + rng.below((turns - (turns / 4).max(2)).max(1));
                    chosen.insert(m.min(turns));
                }
                chosen.insert(turns);
            }
            return chosen.into_iter().collect();
        }
        let mut marks: Vec<u64> = [turns / 4, turns / 2, (turns * 3) / 4, turns]
            .into_iter()
            .filter(|mark| *mark > 0)
            .collect();
        marks.dedup();
        return marks;
    }
    let first = match mode.reopen {
        Reopen::Marks => turns / 16,
        Reopen::Never | Reopen::Open | Reopen::Loaded | Reopen::Replay => return Vec::new(),
    };
    let mut marks: Vec<u64> = [first, turns / 4, turns / 2, turns]
        .into_iter()
        .filter(|mark| *mark > 0)
        .collect();
    marks.dedup();
    assert!(
        marks.windows(2).all(|pair| pair[0] < pair[1]),
        "marks ascend"
    );
    marks
}


async fn reopened(
    runtime: &Nanocode,
    store: Option<&SessionStore>,
    model: &Model,
    agent: &mut Option<nanocode::Agent>,
    (turn, baseline): (u64, usize),
) -> Result<usize, String> {
    close(agent.take()).await;
    Heap::reset_peak();
    let opened = reopen(runtime, store, Reopen::Open).await?;
    model.begin(turn);
    prompt(&opened, turn).await?;
    let heap = Heap::count().peak.saturating_sub(baseline);
    assert!(heap > 0, "a reopen and its first turn hold heap");
    *agent = Some(opened);
    assert!(agent.is_some(), "the reopened agent stays open");
    Ok(heap)
}

async fn turned(
    runtime: &Nanocode,
    store: Option<&SessionStore>,
    mode: &Mode,
    model: &Model,
    agent: &mut Option<nanocode::Agent>,
    turn: u64,
) -> Result<usize, String> {
    if turn > 0 && matches!(mode.reopen, Reopen::Open | Reopen::Loaded | Reopen::Replay) {
        close(agent.take()).await;
        *agent = Some(reopen(runtime, store, mode.reopen).await?);
    }
    model.begin(turn);
    prompt(agent.as_ref().ok_or("no agent")?, turn).await?;
    let held = Heap::count().live;
    if mode.reopen == Reopen::Replay {
        close(agent.take()).await;
        let reopened = reopen(runtime, store, Reopen::Open).await?;
        model.replaying(true);
        let replayed = prompt(&reopened, turn).await;
        model.replaying(false);
        replayed?;
        *agent = Some(reopened);
    }
    Ok(held)
}

pub(crate) async fn close(agent: Option<nanocode::Agent>) {
    if let Some(agent) = agent {
        drop(agent.flush().await);
        drop(agent);
    }
}

pub(crate) async fn reopen(
    runtime: &Nanocode,
    store: Option<&SessionStore>,
    how: Reopen,
) -> Result<nanocode::Agent, String> {
    let opened = match (how, store) {
        (Reopen::Loaded, Some(store)) => {
            let resumable = store
                .load_resumable_deferred(SESSION)
                .await
                .map_err(|error| format!("load: {error}"))?;
            runtime.open_resumable(store, resumable).await
        }
        _ => runtime.open_session(SESSION).await,
    };
    let (agent, events) = opened.map_err(|error| format!("reopen: {error}"))?;
    drop(events);
    Ok(agent)
}

pub(crate) async fn prompt(agent: &nanocode::Agent, turn: u64) -> Result<(), String> {
    let request = format!("memory-turn-{turn}");
    let running = agent
        .prompt(PromptRequest::new(format!("turn {turn}: read the blobs")).request_id(&request))
        .await
        .map_err(|error| format!("turn {turn}: {error}"))?;
    running
        .result()
        .await
        .map(drop)
        .map_err(|error| format!("turn {turn} result: {error}"))
}

pub(crate) fn tools() -> Tools {
    gated_tools(None)
}

pub(crate) fn gated_tools(gate: Option<Arc<dyn nanocode::turnlog::EffectGate>>) -> Tools {
    let builder = match gate {
        Some(gate) => Tools::builder().effect_gate(gate),
        None => Tools::builder(),
    };
    builder
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Read a blob of the given size",
            json!({"type": "object", "properties": {"bytes": {"type": "integer"}, "turn": {"type": "integer"}, "round": {"type": "integer"}}, "required": ["bytes"]}),
            Arc::new(Blob),
        ))
        .build()
        .expect("the memory tools build")
}

struct Blob;

impl nanocode::FunctionHandler for Blob {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let field = |key: &str| input.get(key).and_then(Value::as_u64).unwrap_or(0);
            let bytes = usize::try_from(field("bytes")).unwrap_or(0);
            let transient = STEP_TRANSIENT_BYTES.load(Ordering::Acquire);
            if transient > 0 && field("round") == 0 {
                let held = vec![0_u8; transient];
                assert_eq!(
                    std::hint::black_box(&held).len(),
                    transient,
                    "the step's transient holds its bytes"
                );
            }
            Ok(Value::String(blob(bytes, field("turn"), field("round"))))
        })
    }
}

fn blob(bytes: usize, turn: u64, round: u64) -> String {
    let mut text = String::with_capacity(bytes + 96);
    let mut line = 0_u64;
    while text.len() < bytes {
        let word = fnv(
            fnv(FNV_OFFSET, &turn.to_le_bytes()),
            &(round << 32 | line).to_le_bytes(),
        );
        text.push_str(&format!(
            "t{turn} r{round} l{line} {word:016x} lorem ipsum dolor sit amet\n"
        ));
        line += 1;
    }
    text.truncate(bytes);
    text
}

pub struct Model {
    array: &'static [u8],
    volatile: &'static [&'static [u8]],
    edits: &'static [&'static [u8]],
    floored: bool,
    rounds: u64,
    min: usize,
    max: usize,
    thought: Option<Thought>,
    seed: u64,
    compact_turns: Option<u64>,
    turn: AtomicU64,
    round: AtomicU64,
    requests: AtomicU64,
    unstable: AtomicU64,
    shared_cache_key: AtomicU64,
    unfloored_clear: AtomicU64,
    replayed: AtomicU64,
    replaying: AtomicBool,
    compacted: AtomicBool,
    filled: AtomicBool,
    history: AtomicUsize,
    largest: AtomicUsize,
    body: AtomicUsize,
    prefix: Atom<(u64, Vec<u64>)>,
    lengths: Atom<Vec<usize>>,
    kept: std::sync::Mutex<Option<Vec<Vec<u8>>>>,
}

#[derive(Clone, Copy)]
struct Round {
    turn: u64,
    round: u64,
}

enum Reply {
    Tool { id: String, input: Value, at: Round },
    Text { text: String, at: Round },
}

impl Reply {
    const fn at(&self) -> Round {
        match self {
            Self::Tool { at, .. } | Self::Text { at, .. } => *at,
        }
    }
}

impl Model {
    pub(crate) fn sized(backend: &Backend, rounds: u64, min: usize, max: usize, seed: u64) -> Self {
        Self::new(
            backend,
            &Options {
                turns: 0,
                rounds,
                min,
                max,
                seed,
                ..Options::defaults()
            },
        )
    }

    fn new(backend: &Backend, options: &Options) -> Self {
        Self {
            array: backend.array,
            volatile: backend.volatile,
            edits: backend.edits,
            floored: backend.floored,
            rounds: options.rounds,
            min: options.min,
            max: options.max,
            thought: options.thought,
            seed: options.seed,
            compact_turns: options.compact,
            turn: AtomicU64::new(0),
            round: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            unstable: AtomicU64::new(0),
            shared_cache_key: AtomicU64::new(0),
            unfloored_clear: AtomicU64::new(0),
            replayed: AtomicU64::new(0),
            replaying: AtomicBool::new(false),
            compacted: AtomicBool::new(false),
            filled: AtomicBool::new(false),
            history: AtomicUsize::new(0),
            largest: AtomicUsize::new(0),
            body: AtomicUsize::new(0),
            prefix: Atom::new((0, Vec::new())),
            lengths: Atom::new(Vec::new()),
            kept: std::sync::Mutex::new(None),
        }
    }

    /// Numbers its replies from `first`, so a model answering an agent reopened from another
    /// model's session never reuses one of its tool call ids.
    pub(crate) fn numbered_from(self, first: u64) -> Self {
        self.requests.store(first, Ordering::Release);
        self
    }

    /// Keeps every request body it answers, for a caller that reads what the agent sent.
    pub(crate) fn keeping(self) -> Self {
        *self
            .kept
            .lock()
            .expect("the kept bodies are never poisoned") = Some(Vec::new());
        self
    }

    pub(crate) fn kept(&self) -> Vec<Vec<u8>> {
        self.kept
            .lock()
            .expect("the kept bodies are never poisoned")
            .clone()
            .unwrap_or_default()
    }

    fn keep(&self, body: Vec<u8>) {
        if let Some(kept) = self
            .kept
            .lock()
            .expect("the kept bodies are never poisoned")
            .as_mut()
        {
            kept.push(body);
        }
    }

    fn keeps(&self) -> bool {
        self.kept
            .lock()
            .expect("the kept bodies are never poisoned")
            .is_some()
    }

    pub(crate) fn thinking_sized(
        mut self,
        thinking: (usize, usize),
        signature: (usize, usize),
        input: (usize, usize),
    ) -> Self {
        self.thought = Some(thought::Thought {
            thinking,
            signature,
            input,
        });
        self
    }

    pub(crate) fn begin(&self, turn: u64) {
        self.turn.store(turn, Ordering::Release);
        self.round.store(0, Ordering::Release);
    }

    pub(crate) const fn compacting(mut self, turns: u64) -> Self {
        self.compact_turns = Some(turns);
        self
    }

    fn input_tokens(&self, reply: &Reply) -> u64 {
        let turn = self.turn.load(Ordering::Acquire);
        let full = matches!(reply, Reply::Text { .. })
            && self
                .compact_turns
                .is_some_and(|turns| (turn + 1) % turns == 0);
        self.filled.store(full, Ordering::Release);
        if full {
            nanocode::claude::default_context_window_tokens(CLAUDE_MODEL)
        } else {
            1
        }
    }

    fn replaying(&self, on: bool) {
        self.replaying.store(on, Ordering::Release);
    }

    fn history(&self) -> usize {
        self.history.load(Ordering::Acquire)
    }

    fn messages(&self) -> usize {
        self.lengths.read(Vec::len)
    }

    fn largest(&self) -> usize {
        self.largest.load(Ordering::Acquire)
    }

    fn body(&self) -> usize {
        self.body.load(Ordering::Acquire)
    }

    fn size(&self, turn: u64, round: u64) -> usize {
        self.log_uniform((self.min, self.max), &format!("blob {turn} {round}"))
    }

    fn log_uniform(&self, (min, max): (usize, usize), label: &str) -> usize {
        assert!(min > 0, "a log-uniform size starts above zero");
        assert!(min <= max, "a log-uniform range is ordered");
        let mut rng = Rng::derive(self.seed, label);
        let span = (max as f64 / min as f64).ln();
        let unit = rng.below(1_000_000) as f64 / 1_000_000.0;
        ((min as f64) * (span * unit).exp()) as usize
    }

    fn sizes(&self, Round { turn, round }: Round) -> Option<thought::Sizes> {
        self.thought.map(|thought| thought::Sizes {
            thinking: self.log_uniform(thought.thinking, &format!("thinking {turn} {round}")),
            signature: self.log_uniform(thought.signature, &format!("signature {turn} {round}")),
            input: self.log_uniform(thought.input, &format!("input {turn} {round}")),
        })
    }

    fn reply(&self, scanned: Scanned) -> Reply {
        let number = self.requests.fetch_add(1, Ordering::AcqRel) + 1;
        if self.replaying.load(Ordering::Acquire) {
            self.replayed.fetch_add(1, Ordering::AcqRel);
        }
        // A thread's continuation carries only what is new, so its prefix says nothing.
        if !scanned.continued {
            self.observe(scanned);
        }
        let turn = self.turn.load(Ordering::Acquire);
        let round = self.round.fetch_add(1, Ordering::AcqRel);
        let at = Round { turn, round };
        if round >= self.rounds {
            return Reply::Text {
                text: format!("turn {turn} done"),
                at,
            };
        }
        Reply::Tool {
            id: format!("call_{number}"),
            input: json!({"bytes": self.size(turn, round), "turn": turn, "round": round}),
            at,
        }
    }

    fn dump(&self, chunk: &[u8]) {
        let Some(dump) = std::env::var_os("NANOCODE_SIM_MEMORY_DUMP") else {
            return;
        };
        let number = self.requests.load(Ordering::Acquire) + 1;
        drop(std::fs::create_dir_all(&dump));
        let path = PathBuf::from(&dump).join(format!("{number:05}.json"));
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            drop(std::io::Write::write_all(&mut file, chunk));
        }
    }

    fn marker(&self) -> Option<Marker> {
        self.compact_turns
            .map(|_| Marker::new(COMPACT_MARK.as_bytes()))
    }

    fn scanned_bytes(&self, body: &[u8]) -> Scanned {
        let mut scanner = scan::Scanner::new(self.array, self.volatile, self.edits);
        let mut marker = self.marker();
        for chunk in body.chunks(OBSERVED_CHUNK_BYTES) {
            self.dump(chunk);
            scanner.feed(chunk);
            if let Some(marker) = marker.as_mut() {
                marker.feed(chunk);
            }
        }
        if self.keeps() {
            self.keep(body.to_vec());
        }
        Scanned {
            scan: scanner.finish(),
            bytes: body.len(),
            compacting: marker.is_some_and(|marker| marker.found),
            continued: continues(body),
        }
    }

    async fn scanned(
        &self,
        body: &nanocode_http::layer::RequestBody,
    ) -> Result<Scanned, nanocode_http::layer::Error> {
        let mut scanner = scan::Scanner::new(self.array, self.volatile, self.edits);
        let mut marker = self.marker();
        let mut bytes = 0_usize;
        let mut tail = Vec::new();
        let mut whole = self.keeps().then(Vec::new);
        let mut chunks = body.open();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            if let Some(whole) = whole.as_mut() {
                whole.extend_from_slice(&chunk);
            }
            self.dump(&chunk);
            scanner.feed(&chunk);
            if let Some(marker) = marker.as_mut() {
                marker.feed(&chunk);
            }
            bytes += chunk.len();
            tail.extend_from_slice(&chunk[chunk.len().saturating_sub(TAIL_BYTES)..]);
            tail.drain(..tail.len().saturating_sub(TAIL_BYTES));
        }
        assert_eq!(
            bytes as u64,
            body.length(),
            "a request body yields its length"
        );
        if let Some(whole) = whole {
            self.keep(whole);
        }
        Ok(Scanned {
            scan: scanner.finish(),
            bytes,
            compacting: marker.is_some_and(|marker| marker.found),
            continued: continues(&tail),
        })
    }

    fn observe(&self, Scanned { scan, bytes, .. }: Scanned) {
        self.body.fetch_max(bytes, Ordering::AcqRel);
        self.largest.fetch_max(scan.largest, Ordering::AcqRel);
        let mut lengths = self.lengths.read(Vec::clone);
        lengths.resize(lengths.len().max(scan.lengths.len()), 0);
        for (kept, seen) in lengths.iter_mut().zip(&scan.lengths) {
            *kept = (*kept).max(*seen);
        }
        self.history.store(lengths.iter().sum(), Ordering::Release);
        self.lengths.set(lengths);
        let fresh = self.compacted.swap(false, Ordering::AcqRel);
        let filled = self.filled.swap(false, Ordering::AcqRel);
        let stable = self.prefix.read(|(head, items)| {
            fresh
                || items.is_empty()
                || ((filled || *head == scan.head)
                    && scan.items.len() >= items.len()
                    && items
                        .iter()
                        .zip(&scan.items)
                        .zip(&scan.edited)
                        .all(|((before, now), edited)| before == now || *edited))
        });
        if !stable {
            self.unstable.fetch_add(1, Ordering::AcqRel);
        }
        if scan.shared_prefix_cache_key {
            self.shared_cache_key.fetch_add(1, Ordering::AcqRel);
        }
        if self.floored && scan.edited.iter().any(|&edited| edited) && !scan.item_cache_mark {
            self.unfloored_clear.fetch_add(1, Ordering::AcqRel);
        }
        self.prefix.set((scan.head, scan.items));
    }
}

struct Scanned {
    scan: scan::Scan,
    bytes: usize,
    compacting: bool,
    continued: bool,
}

struct Marker {
    mark: &'static [u8],
    tail: Vec<u8>,
    found: bool,
}

impl Marker {
    fn new(mark: &'static [u8]) -> Self {
        assert!(mark.len() > 1, "a mark spans more than one byte");
        Self {
            mark,
            tail: Vec::with_capacity(2 * mark.len()),
            found: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        let keep = self.mark.len() - 1;
        let head = chunk.get(..keep).unwrap_or(chunk);
        self.tail.extend_from_slice(head);
        self.found = self.found || holds(&self.tail, self.mark) || holds(chunk, self.mark);
        if let Some(end) = chunk.len().checked_sub(keep).and_then(|at| chunk.get(at..)) {
            self.tail.clear();
            self.tail.extend_from_slice(end);
        } else {
            let excess = self.tail.len().saturating_sub(keep);
            self.tail.drain(..excess);
        }
        assert!(
            self.tail.len() <= keep,
            "the carried tail stays shorter than the mark"
        );
    }
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((first, _)) = needle.split_first() else {
        return true;
    };
    haystack
        .iter()
        .enumerate()
        .filter(|(_, byte)| *byte == first)
        .any(|(at, _)| haystack.get(at..at + needle.len()) == Some(needle))
}

const TAIL_BYTES: usize = 1 << 10;

fn continues(body: &[u8]) -> bool {
    let tail = &body[body.len().saturating_sub(TAIL_BYTES)..];
    tail.windows(CONTINUE_MARK.len())
        .any(|window| window == CONTINUE_MARK)
}

const CONTINUE_MARK: &[u8] = b"\"previous_message_id\"";

struct ClaudeWire(Arc<Model>);

impl ClaudeWire {
    fn answered(&self, scanned: Scanned) -> HttpResponse {
        if !scanned.compacting {
            return self.answer(self.0.reply(scanned));
        }
        assert!(
            self.0.compact_turns.is_some(),
            "only a compacting mock looks for the mark"
        );
        self.0.compacted.store(true, Ordering::Release);
        let turn = self.0.turn.load(Ordering::Acquire);
        sse_response(crate::server::events(
            CLAUDE_MODEL,
            &format!("compact{turn}"),
            &json!({"type": "text", "text": ""}),
            Some(json!({"type": "text_delta", "text": format!("summary before turn {turn}")})),
            "end_turn",
        ))
    }

    fn answer(&self, reply: Reply) -> HttpResponse {
        let input_tokens = self.0.input_tokens(&reply);
        let number = self.0.requests.load(Ordering::Acquire);
        if let Some(sizes) = self.0.sizes(reply.at()) {
            return thought_response(reply, number, input_tokens, sizes);
        }
        let (block, delta, stop) = match reply {
            Reply::Tool { id, input, .. } => (
                json!({"type": "tool_use", "id": format!("toolu_{id}"), "name": TOOL, "input": {}}),
                json!({"type": "input_json_delta", "partial_json": input.to_string()}),
                "tool_use",
            ),
            Reply::Text { text, .. } => (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": text}),
                "end_turn",
            ),
        };
        sse_response(crate::server::events_after(
            CLAUDE_MODEL,
            &format!("mem{number}"),
            (&block, Some(delta)),
            stop,
            input_tokens,
        ))
    }
}

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let scanned = self.0.scanned_bytes(request.body.as_bytes());
            drop(request);
            Ok(self.answered(scanned))
        })
    }

    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let scanned = self.0.scanned(&request.body).await?;
            drop(request);
            Ok(self.answered(scanned))
        })
    }
}

fn thought_response(
    reply: Reply,
    number: u64,
    input_tokens: u64,
    sizes: thought::Sizes,
) -> HttpResponse {
    let Round { turn, round } = reply.at();
    let block = match reply {
        Reply::Tool { id, input, .. } => thought::Block::Tool { id, input },
        Reply::Text { text, .. } => thought::Block::Text(text),
    };
    let events = thought::Events::new(
        format!("mem{number}"),
        input_tokens,
        sizes,
        turn << 32 | round,
        block,
    );
    HttpResponse::new(
        nanocode_http::types::StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::iter(events)),
    )
}

pub(crate) fn sse_response(sse: String) -> HttpResponse {
    HttpResponse::new(
        nanocode_http::types::StatusCode::OK,
        event_stream(),
        Box::pin(nanocode_sync::stream::once(
            async move { Ok(sse.into_bytes()) },
        )),
    )
}

pub(crate) fn event_stream() -> nanocode_http::types::HeaderMap {
    let mut headers = nanocode_http::types::HeaderMap::new();
    headers.insert(
        nanocode_http::types::header::CONTENT_TYPE,
        nanocode_http::types::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        "request-id",
        nanocode_http::types::HeaderValue::from_static("req_sim"),
    );
    headers
}

struct CodexWire(Arc<Model>);

impl nanocode::http::Layer for CodexWire {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let reply = self.0.reply(self.0.scanned(&request.body).await?);
            drop(request);
            let number = self.0.requests.load(Ordering::Acquire);
            let id = format!("resp_mem{number}");
            let item = match reply {
                Reply::Tool {
                    id: call, input, ..
                } => json!({
                    "type": "function_call",
                    "id": format!("fc_{call}"),
                    "call_id": call,
                    "name": TOOL,
                    "arguments": input.to_string(),
                }),
                Reply::Text { text, .. } => json!({
                    "type": "message",
                    "id": format!("msg_{number}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}],
                }),
            };
            let events = [
                json!({"type": "response.created", "response": {"id": id}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let sse: String = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )
                })
                .collect();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

static GATE_FACTS: std::sync::LazyLock<nanocode_sync::Atom<Option<Arc<nanocode_gates::GateFacts>>>> = std::sync::LazyLock::new(|| nanocode_sync::Atom::new(None));

fn builder(store: Option<SessionStore>, tools: Tools) -> nanocode::NanocodeBuilder {
    let builder = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir());
    let builder = match store {
        Some(store) => builder.durability(store),
        None => builder,
    };
    let facts = GATE_FACTS.update(|slot| slot.take());
    match facts {
        Some(facts) => builder.gate_turns(facts),
        None => builder,
    }
}

pub(crate) fn claude_runtime(
    model: &Arc<Model>,
    store: Option<SessionStore>,
    tools: Tools,
) -> Result<Nanocode, String> {
    let client = ClaudeClient::messages_api(BASE_URL, "sk-sim", CONNECT_TIMEOUT, IDLE_TIMEOUT)
        .map_err(|error| format!("claude client: {error}"))?
        .with_transport(ClaudeWire(Arc::clone(model)));
    let threads = THREADS.load(Ordering::Acquire);
    builder(store, tools)
        .claude(
            nanocode::ClaudeHarness::new(client)
                .direct_tools_for(|_| true)
                .configure(move |claude| Ok(claude.message_threads(threads))),
        )
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

pub(crate) fn claude_spawn(runtime: &Nanocode, durable: bool) -> Opened<'_> {
    Box::pin(async move {
        let spawn = runtime
            .spawn()
            .backend::<nanocode::Claude>()
            .model(nanocode::ClaudeModel::Haiku55);
        let spawn = if durable {
            spawn.session_id(SESSION)
        } else {
            spawn
        };
        let (agent, events) = spawn
            .build()
            .await
            .map_err(|error| format!("spawn: {error}"))?;
        drop(events);
        Ok(agent)
    })
}

fn codex_runtime(
    model: &Arc<Model>,
    store: Option<SessionStore>,
    tools: Tools,
) -> Result<Nanocode, String> {
    let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
        .api_base_url(BASE_URL)
        .transport(nanocode::codex::transport::ResponsesTransport::Https)
        .http_layer(CodexWire(Arc::clone(model)))
        .model(nanocode::codex::Model::Luna)
        .build()
        .map_err(|error| format!("openai client: {error}"))?;
    builder(store, tools)
        .openai(nanocode::CodexHarness::new(openai).direct_tools_for(|_| true))
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

fn codex_spawn(runtime: &Nanocode, durable: bool) -> Opened<'_> {
    Box::pin(async move {
        let spawn = runtime
            .spawn()
            .backend::<nanocode::Codex>()
            .model(nanocode::codex::Model::Luna);
        let spawn = if durable {
            spawn.session_id(SESSION)
        } else {
            spawn
        };
        let (agent, events) = spawn
            .build()
            .await
            .map_err(|error| format!("spawn: {error}"))?;
        drop(events);
        Ok(agent)
    })
}

struct GeminiWire(Arc<Model>);

impl nanocode_http::layer::Sender for GeminiWire {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            let reply = self.0.reply(self.0.scanned(&request.body).await?);
            drop(request);
            let part = match reply {
                Reply::Tool { input, .. } => {
                    json!({"functionCall": {"name": TOOL, "args": input}})
                }
                Reply::Text { text, .. } => json!({"text": text}),
            };
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": [part]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
                "modelVersion": GEMINI_MODEL,
            });
            let sse = format!("data: {chunk}\n\n");
            Ok(nanocode_http::layer::Response::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

const GEMINI_MODEL: &str = "gemini-4-neon";

fn gemini_runtime(
    model: &Arc<Model>,
    store: Option<SessionStore>,
    tools: Tools,
) -> Result<Nanocode, String> {
    let harness = nanocode::antigravity::AntigravityHarness::new()
        .direct_tools_for(|_| true)
        .endpoint(nanocode::antigravity::Endpoint {
            base_url: "http://model.sim".to_owned(),
            auth: nanocode::antigravity::Auth::ApiKey("sim".to_owned()),
            user_agent: "sim".to_owned(),
            route: nanocode::antigravity::Route::GeminiApi,
            notice: None,
        })
        .sender(Arc::new(GeminiWire(Arc::clone(model))))
        .app_data(std::env::temp_dir().join("nanocode-sim-memory-gemini"));
    nanocode::antigravity::GoogleBuilder::google(builder(store, tools), harness)
        .for_backend::<crate::antigravitydurable::Gemini>()
        .model(GEMINI_MODEL)
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

fn gemini_spawn(runtime: &Nanocode, durable: bool) -> Opened<'_> {
    Box::pin(async move {
        let spawn = runtime
            .spawn()
            .backend::<crate::antigravitydurable::Gemini>()
            .model(GEMINI_MODEL);
        let spawn = if durable {
            spawn.session_id(SESSION)
        } else {
            spawn
        };
        let (agent, events) = spawn
            .build()
            .await
            .map_err(|error| format!("spawn: {error}"))?;
        drop(events);
        Ok(agent)
    })
}

struct Disk(Arc<PathBuf>);

impl Disk {
    fn create(backend: &str, mode: &str) -> Result<Self, String> {
        let root = std::env::temp_dir().join(format!(
            "nanocode-sim-memory-{}-{backend}-{mode}",
            std::process::id()
        ));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(&root).map_err(|error| format!("store dir: {error}"))?;
        Ok(Self(Arc::new(root)))
    }

    fn remove(&self) {
        drop(std::fs::remove_dir_all(self.0.as_path()));
    }

    fn digest(&self) -> Result<u64, String> {
        rebuilt::digest(self.0.as_path())
    }
}

struct Measured {
    lite: Arc<crate::writeset::Lite>,
    largest: Arc<AtomicU64>,
}

impl Measured {
    fn saw(&self, bytes: usize) {
        self.largest.fetch_max(bytes as u64, Ordering::AcqRel);
    }
}

impl Sql for Measured {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        for statement in statements {
            for param in statement.params.iter() {
                self.saw(param.len());
            }
        }
        self.lite.transaction(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        self.lite.call_bound()
    }

    fn binary_rows(&self) -> bool {
        self.lite.binary_rows()
    }

    fn stream<'a>(
        &'a self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        for statement in statements {
            for param in statement.params.iter() {
                self.saw(match param {
                    SqlParam::Text(text) => text.len(),
                    SqlParam::Bytes(bytes) => bytes.len(),
                    SqlParam::BytesArray(values) => values.iter().map(|value| value.len()).sum(),
                    SqlParam::Int(_) => 0,
                });
            }
        }
        self.lite.stream(access, settle, operation, statements, sink)
    }
}
