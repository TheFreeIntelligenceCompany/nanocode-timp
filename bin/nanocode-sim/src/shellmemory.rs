use std::{
    cell::Cell,
    future::Future,
    io::{self, Write},
    pin::Pin,
    process::ExitCode,
    rc::Rc,
    time::Duration,
};

use nanocode_shell::{
    Call, Child, Commands, Config, DEFAULT_DEPTH, Ended, HostInfo, Identity, Limit, Limits,
    Machine, MemFs, Script, Shell, Step,
};

const LIMIT: u64 = 64 << 20;
const SLICE: u32 = 10_000;

struct Clock(Cell<u64>);

impl Machine for Clock {
    fn now(&self) -> Duration {
        let ticks = self.0.get() + 1;
        self.0.set(ticks);
        Duration::from_millis(ticks)
    }

    fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()>>> {
        Box::pin(std::future::ready(()))
    }

    fn random(&self, bytes: &mut [u8]) {
        bytes.fill(4);
    }
}

struct Spawn {
    own: bool,
}

impl Commands for Spawn {
    fn has(&self, name: &[u8]) -> bool {
        name == b"spawn"
    }

    fn run(&self, call: Call) -> Pin<Box<dyn Future<Output = i32>>> {
        let source = call.argv.get(1).cloned().unwrap_or_default();
        let status = if self.own {
            match run(&mut shell(self.own), source).ended {
                Ended::Exited(status) => status,
                _ => 126,
            }
        } else {
            let child = Child {
                argv: vec![b"sh".to_vec(), b"-c".to_vec(), source],
                env: call.env,
                cwd: call.cwd,
                stdin: Vec::new().into(),
                merged: false,
            };
            call.shell.run(child).map_or(126, |exited| exited.status)
        };
        Box::pin(std::future::ready(status))
    }
}

fn shell(own: bool) -> Shell {
    let clock = Rc::new(Clock(Cell::new(0)));
    Shell::new(Config {
        fs: Rc::new(MemFs::new(clock.clone())),
        commands: Rc::new(Spawn { own }),
        machine: clock,
        identity: Identity {
            info: HostInfo::default(),
            pid: 1,
            user: b"user".to_vec(),
            group: b"user".to_vec(),
            home: b"/".to_vec(),
        },
        limits: Limits {
            fuel: u64::MAX,
            output: 1 << 20,
            file: u64::MAX,
            operations: u64::MAX,
            depth: DEFAULT_DEPTH,
            memory: LIMIT,
        },
        env: Vec::new(),
        cwd: b"/".to_vec(),
        without: Vec::new(),
        strict: false,
    })
}

fn run(shell: &mut Shell, source: Vec<u8>) -> nanocode_shell::Ran {
    shell.start(Script {
        source,
        name: b"sh".to_vec(),
        args: Vec::new(),
        options: Vec::new(),
        stdin: None,
    });
    loop {
        match shell.step(SLICE) {
            Step::Done(ran) => return *ran,
            Step::Idle => panic!("a run went idle with nothing to wait for"),
            Step::Blocked | Step::Yield => {}
        }
    }
}

fn hold(parent: u64, child: u64) -> Vec<u8> {
    format!("unset x; x=$(printf '%{parent}s' a); spawn 'y=$(printf \"%{child}s\" b)'").into_bytes()
}

fn check(own: bool) -> Result<(), String> {
    let mut shell = shell(own);
    let ran = run(&mut shell, hold(LIMIT / 4, LIMIT / 8));
    if ran.ended != Ended::Exited(0) {
        return Err(format!(
            "a parent and child within the limit ended {:?}",
            ran.ended
        ));
    }
    let ran = run(&mut shell, hold(LIMIT / 4, LIMIT * 5 / 16));
    if ran.ended != Ended::Refused(Limit::Memory) {
        return Err(format!(
            "a parent and child holding more than the limit together ended {:?}",
            ran.ended
        ));
    }
    let ran = run(&mut shell, hold(LIMIT / 4, 0));
    if ran.ended != Ended::Exited(0) {
        return Err(format!("the run after a refusal ended {:?}", ran.ended));
    }
    Ok(())
}

pub fn run_scenario(args: &[String]) -> ExitCode {
    let own = args
        .windows(2)
        .any(|pair| pair == ["--mutation", "own_budget"]);
    match (check(own), own) {
        (Ok(()), false) => {
            let _ = writeln!(
                io::stdout(),
                "RESULT scenario=shell_memory passed=1 failed=0"
            );
            ExitCode::SUCCESS
        }
        (Err(_), true) => {
            let _ = writeln!(io::stdout(), "MUTATION own_budget caught by 1 seeds");
            ExitCode::SUCCESS
        }
        (Ok(()), true) => {
            let _ = writeln!(
                io::stderr(),
                "FAIL shell_memory: a child with its own budget went unnoticed"
            );
            ExitCode::FAILURE
        }
        (Err(error), false) => {
            let _ = writeln!(io::stderr(), "FAIL shell_memory: {error}");
            ExitCode::FAILURE
        }
    }
}
