use std::{cell::RefCell, io, io::Read, rc::Rc, time::Duration};

use psh_engine::{
    host::{FileKind, OpenOptions},
    util::{
        BlockingOptions, INLINE_INPUT_LIMIT, INLINE_OUTPUT_LIMIT, LocalBoxFuture, Mode, SyncCtx,
        SyncFiles, UtilCtx, UtilEntry,
    },
};

use crate::{Ended, Files, Kind, Limit, Limits, Python, Ran, Remove, Run, Stat, Write};

pub const UTILITY: UtilEntry = UtilEntry {
    names: &["python3", "python"],
    mode: Mode::SandboxOnly,
    destructive: false,
    run: utility,
};

fn utility<'a>(ctx: &'a mut UtilCtx<'_>, argv: &'a [Vec<u8>]) -> LocalBoxFuture<'a, i32> {
    Box::pin(ctx.run_blocking(BlockingOptions { stdin: true }, argv.to_vec(), body))
}

struct Shell(SyncFiles);

impl Files for Shell {
    fn stat(&self, path: &[u8]) -> io::Result<Stat> {
        let meta = self.0.stat(path, true)?;
        Ok(Stat {
            kind: match meta.kind {
                FileKind::Dir => Kind::Dir,
                FileKind::Symlink => Kind::Symlink,
                _ => Kind::File,
            },
            size: meta.size,
            mode: meta.mode,
            mtime_ns: meta.mtime_ns,
        })
    }

    fn read(&self, path: &[u8], limit: u64) -> io::Result<Vec<u8>> {
        self.0.read(path, limit)
    }

    fn write(&self, path: &[u8], data: &[u8], how: Write) -> io::Result<()> {
        let options = OpenOptions {
            write: true,
            create: true,
            truncate: how == Write::Replace,
            append: how == Write::Append,
            create_new: how == Write::New,
            ..OpenOptions::default()
        };
        self.0.write(path, data, options)
    }

    fn list(&self, path: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let entries = self.0.read_dir(path)?;
        Ok(entries.into_iter().map(|entry| entry.name).collect())
    }

    fn mkdir(&self, path: &[u8], mode: u32) -> io::Result<()> {
        self.0.mkdir(path, mode)
    }

    fn remove(&self, path: &[u8], what: Remove) -> io::Result<()> {
        match what {
            Remove::File => self.0.remove_file(path),
            Remove::Dir => self.0.remove_dir(path),
        }
    }

    fn rename(&self, from: &[u8], to: &[u8]) -> io::Result<()> {
        self.0.rename(from, to)
    }
}

fn kept(run: Run, files: SyncFiles) -> io::Result<(Ran, Option<Run>)> {
    thread_local! {
        static HAS_PYTHON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static PYTHON: RefCell<Option<Python>> = const { RefCell::new(None) };
    }
    let mut python = if HAS_PYTHON.get() {
        HAS_PYTHON.set(false);
        PYTHON.with_borrow_mut(Option::take)
    } else {
        None
    };
    let vm = match python.take() {
        Some(vm) => vm,
        None => Python::new()?,
    };
    let limit = run
        .limits
        .memory
        .map_or(INLINE_INPUT_LIMIT as u64, |limit| limit / 2);
    let before = crate::host::held();
    #[cfg(not(target_family = "wasm"))]
    let (ran, blocked) = {
        struct Guard(bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                crate::capi::set_extensions_allowed(self.0);
            }
        }
        let _ = crate::capi::take_extension_blocked();
        let _guard = Guard(crate::capi::set_extensions_allowed(false));
        vm.run_recoverable(run, Rc::new(Shell(files)))
    };
    #[cfg(target_family = "wasm")]
    let (ran, blocked) = (vm.run(run, Rc::new(Shell(files))), None);
    let bloated = matches!(
        (before, crate::host::held()),
        (Some(before), Some(after))
            if after.saturating_sub(before).max(0).cast_unsigned() > limit
    );
    if !bloated && blocked.is_none() && !matches!(ran.ended, Ended::Refused(_) | Ended::Cancelled) {
        let _ = PYTHON.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut()
                && slot.is_none()
            {
                *slot = Some(vm);
                HAS_PYTHON.set(true);
            }
        });
    }
    Ok((ran, blocked))
}

#[cfg(target_family = "wasm")]
fn execute(run: Run, files: SyncFiles) -> io::Result<Ran> {
    Ok(kept(run, files)?.0)
}

#[cfg(not(target_family = "wasm"))]
fn execute(run: Run, files: SyncFiles) -> io::Result<Ran> {
    use nanocode_sync::Slot;
    use psh_engine::host::NativePathFn;
    use std::sync::{LazyLock, mpsc};

    struct Job {
        run: Run,
        native: NativePathFn,
        reply: mpsc::Sender<io::Result<(Ran, Option<Run>)>>,
    }

    static IDLE: LazyLock<Slot<mpsc::Sender<Job>>> = LazyLock::new(Slot::default);

    let shell = Shell(files);
    if crate::native::wanted(&run, &shell) {
        return crate::native::run(run, &shell);
    }
    let Shell(files) = shell;
    let Some(native) = files.native() else {
        return Ok(kept(run, files)?.0);
    };
    let jobs = match IDLE.take() {
        Some(jobs) => jobs,
        None => {
            let (jobs, queue) = mpsc::channel::<Job>();
            let owner = move || {
                for job in queue {
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        kept(job.run, SyncFiles::on(job.native))
                    }));
                    let _ = job.reply.send(match res {
                        Ok(ran) => ran,
                        Err(_) => Err(io::Error::other("the interpreter thread panicked")),
                    });
                }
            };
            std::thread::Builder::new()
                .name("python3".to_owned())
                .stack_size(16 * 1024 * 1024)
                .spawn(owner)?;
            jobs
        }
    };
    let ended = || io::Error::other("the thread that keeps the interpreter ended");
    let (reply, ran) = mpsc::channel();
    let job = Job { run, native, reply };
    jobs.send(job).map_err(|_| ended())?;
    let ran = ran.recv().map_err(|_| ended())?;
    drop(IDLE.put(jobs));
    match ran {
        Ok((_, Some(backup))) => crate::native::run(backup, &Shell(SyncFiles::on(native))),
        Ok((ran, None)) => Ok(ran),
        Err(error) => Err(error),
    }
}

const fn limits() -> Limits {
    Limits {
        output: INLINE_OUTPUT_LIMIT as u64,
        file: INLINE_INPUT_LIMIT as u64,
        sleep: Duration::MAX,
        steps: u64::MAX,
        time: Duration::MAX,
        memory: None,
        depth: usize::MAX,
    }
}

fn ending(ended: Ended, name: &str, say: &mut dyn FnMut(&[u8])) -> i32 {
    match ended {
        Ended::Exited(code) => code,
        Ended::Needs(missing) => {
            for missing in missing {
                say(format!("{missing}\n").as_bytes());
            }
            127
        }
        Ended::Refused(limit) => {
            let why = match limit {
                Limit::Output => "it printed more than this shell keeps",
                Limit::Sleep => "it cannot wait in this shell",
                Limit::Steps => "it ran more steps than this shell allows",
                Limit::Time => "it ran longer than this shell allows",
                Limit::Memory => "it held more memory than this shell allows",
            };
            say(format!("{name}: {why}\n").as_bytes());
            126
        }
        Ended::Cancelled => 128 + psh_engine::host::SIGTERM,
    }
}

/// `python3` as a program of its own (nanocode-python): the arguments after the
/// program's name, stdin, the working directory and the environment are the process's,
/// files are the machine's, and the exit status is the one the utility returns.
#[cfg(not(target_family = "wasm"))]
#[must_use]
pub fn serve() -> i32 {
    use std::{ffi::OsString, io::Write as _, sync::Arc};

    let mut args = std::env::args_os();
    let name = args.next().map_or_else(
        || "python3".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut stderr = io::stderr().lock();
    let Ok(argv) = args
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    else {
        let _ = writeln!(stderr, "{name}: an argument is not UTF-8");
        return 2;
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => posix_path(cwd.into_os_string()),
        Err(error) => {
            let _ = writeln!(stderr, "{name}: cannot start: {error}");
            return 1;
        }
    };
    let run = Run {
        argv,
        stdio: crate::Stdio::Process,
        cwd,
        env: std::env::vars_os()
            .map(|(key, value)| (key.into_encoded_bytes(), value.into_encoded_bytes()))
            .collect(),
        limits: limits(),
        stop: Arc::new(|| false),
    };
    let python = match Python::new() {
        Ok(python) => python,
        Err(error) => {
            let _ = writeln!(stderr, "{name}: cannot start: {error}");
            return 1;
        }
    };
    let machine = SyncFiles::on(machine_path);
    let ran = python.run(run, Rc::new(Shell(machine)));
    std::mem::forget(python);
    let mut stdout = io::stdout().lock();
    for (fd, bytes) in ran.segments() {
        if fd == 2 {
            let _ = stderr.write_all(bytes);
        } else {
            let _ = stdout.write_all(bytes).and_then(|()| stdout.flush());
        }
    }
    ending(ran.ended, &name, &mut |text| drop(stderr.write_all(text)))
}

#[cfg(unix)]
fn machine_path(path: &[u8]) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

#[cfg(unix)]
fn posix_path(path: std::ffi::OsString) -> Vec<u8> {
    path.into_encoded_bytes()
}

#[cfg(windows)]
fn machine_path(path: &[u8]) -> io::Result<std::path::PathBuf> {
    let path = std::str::from_utf8(path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let drive = path.strip_prefix('/').filter(
        |rest| matches!(rest.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic()),
    );
    Ok(std::path::PathBuf::from(drive.unwrap_or(path)))
}

#[cfg(windows)]
fn posix_path(path: std::ffi::OsString) -> Vec<u8> {
    let mut path = path.into_encoded_bytes();
    for byte in &mut path {
        if *byte == b'\\' {
            *byte = b'/';
        }
    }
    if !path.starts_with(b"/") {
        path.insert(0, b'/');
    }
    path
}

fn body(ctx: &mut SyncCtx, argv: Vec<Vec<u8>>) -> i32 {
    ctx.no_replay();
    let name = argv.first().map_or_else(
        || "python3".to_owned(),
        |name| String::from_utf8_lossy(name).into_owned(),
    );
    let argv: Result<Vec<String>, _> = argv.into_iter().skip(1).map(String::from_utf8).collect();
    let Ok(argv) = argv else {
        ctx.error("an argument is not UTF-8");
        return 2;
    };
    let mut stdin = Vec::new();
    if ctx.stdin_readable()
        && let Err(error) = ctx
            .stdin()
            .take(INLINE_INPUT_LIMIT as u64)
            .read_to_end(&mut stdin)
    {
        ctx.error(&format!("read error: {error}"));
        return 1;
    }
    let run = Run {
        argv,
        stdio: crate::Stdio::Held(stdin),
        cwd: ctx.cwd().to_vec(),
        env: ctx.env().to_vec(),
        limits: limits(),
        stop: ctx.canceller(),
    };
    let ran = match execute(run, ctx.files()) {
        Ok(ran) => ran,
        Err(error) => {
            ctx.error(&format!("cannot start: {error}"));
            return 1;
        }
    };
    for (fd, bytes) in ran.segments() {
        if fd == 2 {
            ctx.error_raw(bytes);
        } else {
            let _ = ctx.write(bytes);
        }
    }
    ending(ran.ended, &name, &mut |text| ctx.error_raw(text))
}
