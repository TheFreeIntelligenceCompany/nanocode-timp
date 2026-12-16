use crate::{
    answers::{self, Answers},
    command::Commands,
    fetch::{Credentials, Fetch, Network, Stepping},
    file::{Capture, Source},
    fs::FileSystem,
    host::{Host, Vfs},
    machine::{Identity, Machine},
};
use nanocode_bytes::Bytes;
use psh_engine::{
    HostFile, ShellConfig,
    util::{UtilEntry, UtilPolicy},
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::OnceLock,
    task::{Context, Poll, Waker},
};

fn with_host(bundled: &[UtilEntry], git: Option<UtilEntry>) -> Vec<UtilEntry> {
    let mut all: Vec<UtilEntry> = bundled
        .iter()
        .map(|entry| match git {
            Some(git) if entry.names == git.names => git,
            _ => *entry,
        })
        .collect();
    all.extend_from_slice(psh_utils::HOST_FACTS);
    all.extend_from_slice(&crate::net::UTILITIES);
    all
}

fn utilities() -> &'static [UtilEntry] {
    static ALL: OnceLock<Vec<UtilEntry>> = OnceLock::new();
    ALL.get_or_init(|| with_host(psh_utils::REGISTRY, Some(crate::net::GIT)))
}

fn utilities_without_git() -> &'static [UtilEntry] {
    static ALL: OnceLock<Vec<UtilEntry>> = OnceLock::new();
    ALL.get_or_init(|| with_host(psh_utils::WITHOUT_GIT, None))
}

#[must_use]
pub fn has(name: &[u8], network: bool) -> bool {
    let named = |known: &&str| known.as_bytes() == name;
    let offline = !network
        && crate::net::UTILITIES
            .iter()
            .any(|entry| entry.names.iter().any(named));
    !offline
        && (psh_engine::is_builtin(name)
            || psh_engine::util::shells().iter().any(named)
            || utilities()
                .iter()
                .any(|entry| entry.names.iter().any(named)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub fuel: u64,
    pub output: u64,
    pub file: u64,
    pub operations: u64,
    pub depth: u32,
    pub memory: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Fuel,
    Memory,
    Missing,
    Operations,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The script's exit status, or minus the signal whose default action ended it
    /// (`kill -USR1 $$` untrapped): a process running the script would have died by
    /// that signal, which a wait status reads as Python's `returncode` does.
    Exited(i32),
    Cancelled,
    Refused(Limit),
    Unanswered(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub written: BTreeSet<Vec<u8>>,
    pub removed: BTreeSet<Vec<u8>>,
    pub made: BTreeSet<Vec<u8>>,
    pub linked: BTreeSet<Vec<u8>>,
    pub modes: BTreeSet<Vec<u8>>,
    pub moved: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Changes {
    pub(crate) fn wrote(&mut self, path: Vec<u8>) {
        self.removed.remove(&path);
        self.written.insert(path);
    }

    pub(crate) fn removed(&mut self, path: Vec<u8>) {
        self.written.remove(&path);
        self.made.remove(&path);
        self.linked.remove(&path);
        self.modes.remove(&path);
        self.removed.insert(path);
    }

    pub(crate) fn moved(&mut self, from: Vec<u8>, to: Vec<u8>) {
        let mut carried = false;
        for (set, creates) in [
            (&mut self.written, true),
            (&mut self.made, true),
            (&mut self.linked, true),
            (&mut self.modes, false),
        ] {
            let under: Vec<Vec<u8>> = set
                .iter()
                .filter(|path| within(path, &from))
                .cloned()
                .collect();
            for path in under {
                set.remove(&path);
                carried |= creates && path == from;
                let mut placed = to.clone();
                placed.extend_from_slice(&path[from.len()..]);
                set.insert(placed);
            }
        }
        self.removed.remove(&to);
        if !carried {
            self.moved.push((from, to));
        }
    }
}

fn within(path: &[u8], dir: &[u8]) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

#[derive(Debug)]
pub struct Ran {
    pub ended: Ended,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub fuel: u64,
    pub operations: u64,
    pub missing: Vec<Vec<u8>>,
    pub changes: Changes,
}

#[derive(Debug)]
pub enum Step {
    Done(Box<Ran>),
    Blocked,
    Yield,
    Idle,
}

pub struct Script {
    pub source: Vec<u8>,
    pub name: Vec<u8>,
    pub args: Vec<Vec<u8>>,
    pub options: Vec<Vec<u8>>,
    pub stdin: Option<Bytes>,
}

pub struct Config {
    pub fs: Rc<dyn FileSystem>,
    pub commands: Rc<dyn Commands>,
    pub machine: Rc<dyn Machine>,
    pub identity: Identity,
    pub limits: Limits,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    pub cwd: Vec<u8>,
    pub without: Vec<Vec<u8>>,
    pub strict: bool,
}

pub struct Shell {
    engine: psh_engine::Shell,
    vfs: Rc<Vfs>,
    stdin: Rc<Source>,
    stdout: Rc<Capture>,
    stderr: Rc<Capture>,
    spent: u64,
    cancelled: bool,
    network: Option<Network>,
    credentials: Option<Rc<dyn Credentials>>,
}

impl Shell {
    pub fn new(config: Config) -> Self {
        Self::build(config, None, utilities())
    }

    pub fn with_answers(config: Config, answers: Answers) -> Self {
        Self::build(config, Some(answers), utilities())
    }

    pub fn without_git(config: Config, answers: Option<Answers>) -> Self {
        Self::build(config, answers, utilities_without_git())
    }

    fn build(config: Config, answers: Option<Answers>, utilities: &'static [UtilEntry]) -> Self {
        let mut without = config.without;
        if let Some(answers) = &answers {
            let unanswered = utilities
                .iter()
                .flat_map(|utility| utility.names)
                .filter(|name| !answers.runs(name))
                .map(|name| name.as_bytes().to_vec());
            without.extend(unanswered);
        }
        let vfs = Rc::new(Vfs {
            fs: RefCell::new(config.fs),
            commands: config.commands,
            machine: config.machine,
            identity: config.identity,
            limits: config.limits,
            strict: config.strict,
            operations: Cell::new(0),
            writes: Cell::new(0),
            changes: RefCell::new(Changes::default()),
            missing: RefCell::new(Vec::new()),
            refused: Cell::new(None),
            answers,
            unanswered: RefCell::new(None),
            control: OnceCell::new(),
            memory: OnceCell::new(),
            spawned: Cell::new(0),
            without: without.clone(),
            children: Cell::new(0),
            left: Cell::new(0),
            slice: Cell::new(0),
            utilities,
            timers: RefCell::new(None),
            skipped: Cell::new(std::time::Duration::ZERO),
        });
        let stdin = Rc::new(Source::new(vfs.clone()));
        let stdout = Rc::new(Capture::new(config.limits.output));
        let stderr = Rc::new(Capture::new(config.limits.output));
        let mut engine = ShellConfig::new(Rc::new(Host(vfs.clone())));
        engine.env = config.env;
        engine.cwd = config.cwd;
        engine.stdin = Some(stdin.clone() as Rc<dyn HostFile>);
        engine.stdout = Some(stdout.clone() as Rc<dyn HostFile>);
        engine.stderr = Some(stderr.clone() as Rc<dyn HostFile>);
        engine.max_depth = config.limits.depth;
        engine.max_memory = config.limits.memory;
        engine.utilities = UtilPolicy {
            entries: utilities,
            sandbox: true,
            off_names: without,
            unconfigured: vfs.answers.is_some(),
            ..UtilPolicy::default()
        };
        let engine = psh_engine::Shell::new(engine);
        let _ = vfs.control.set(engine.control());
        let _ = vfs.memory.set(engine.memory());
        Self {
            engine,
            vfs,
            stdin,
            stdout,
            stderr,
            spent: 0,
            cancelled: false,
            network: None,
            credentials: None,
        }
    }

    pub fn set_fetch(&mut self, fetch: Rc<dyn Fetch>) {
        self.network = Some(Network {
            fetch,
            limit: self.vfs.limits.file,
            credentials: self.credentials.clone(),
        });
    }

    pub fn set_credentials(&mut self, credentials: Rc<dyn Credentials>) {
        if let Some(network) = &mut self.network {
            network.credentials = Some(credentials.clone());
        }
        self.credentials = Some(credentials);
    }

    pub fn start(&mut self, script: Script) {
        self.stdin.set(script.stdin);
        self.spent = self.engine.spent();
        self.cancelled = false;
        self.vfs.operations.set(0);
        self.vfs.children.set(0);
        self.vfs.refused.set(None);
        self.vfs.unanswered.take();
        self.vfs.missing.borrow_mut().clear();
        self.vfs.changes.take();
        self.stdout.take();
        self.stderr.take();
        let admitted = self
            .vfs
            .answers
            .as_ref()
            .map_or(Ok(()), |answers| answers::admit(&script.source, answers));
        let source = match admitted {
            Ok(()) => script.source,
            Err(what) => {
                self.vfs.unanswered.replace(Some(what));
                Vec::new()
            }
        };
        self.engine.start(psh_engine::Script {
            source,
            arg0: script.name,
            args: script.args,
            dash_c: true,
            options: script.options,
            stdin: false,
        });
    }

    pub fn renew(&mut self) {
        self.engine.renew();
    }

    pub fn set_waker(&self, waker: Waker) {
        self.engine.set_waker(waker);
    }

    pub fn cancel(&mut self) {
        self.cancelled = true;
        self.engine.control().cancel();
    }

    pub fn step(&mut self, budget: u32) -> Step {
        let left = self.vfs.limits.fuel.saturating_sub(self.fuel());
        let slice = u32::try_from(left).map_or(budget, |left| left.min(budget));
        if slice == 0 && budget != 0 {
            self.vfs.refuse(Limit::Fuel);
        }
        self.vfs.left.set(left);
        self.vfs.slice.set(budget);
        let _stepping = Stepping::with(self.network.clone());
        match self.engine.step(slice) {
            psh_engine::Step::Done(status) => {
                if self.engine.control().exceeded() {
                    self.vfs.refuse(Limit::Memory);
                }
                Step::Done(Box::new(self.ran(status)))
            }
            psh_engine::Step::Blocked => Step::Blocked,
            psh_engine::Step::Yield => Step::Yield,
            psh_engine::Step::Idle => Step::Idle,
        }
    }

    pub fn run(&mut self, script: Script, budget: u32) -> Run<'_> {
        self.start(script);
        Run {
            shell: self,
            budget,
        }
    }

    fn fuel(&self) -> u64 {
        self.engine.spent() - self.spent + self.vfs.children.get()
    }

    fn ran(&mut self, status: i32) -> Ran {
        let (stdout, cut_out) = self.stdout.take();
        let (stderr, cut_err) = self.stderr.take();
        let ended = match (self.vfs.unanswered.take(), self.vfs.refused.take()) {
            (Some(what), _) => Ended::Unanswered(what),
            (None, Some(limit)) => Ended::Refused(limit),
            (None, None) if self.cancelled => Ended::Cancelled,
            (None, None) => Ended::Exited(self.engine.killed_by().map_or(status, |sig| -sig)),
        };
        Ran {
            ended,
            stdout,
            stderr,
            truncated: cut_out || cut_err,
            fuel: self.fuel(),
            operations: self.vfs.operations.get(),
            missing: self.vfs.missing.take(),
            changes: self.vfs.changes.take(),
        }
    }
}

pub struct Run<'a> {
    shell: &'a mut Shell,
    budget: u32,
}

impl Future for Run<'_> {
    type Output = Ran;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Ran> {
        let run = self.get_mut();
        run.shell.set_waker(cx.waker().clone());
        match run.shell.step(run.budget) {
            Step::Done(ran) => Poll::Ready(*ran),
            Step::Blocked => Poll::Pending,
            Step::Yield => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Step::Idle => panic!("a finished run was polled again"),
        }
    }
}
