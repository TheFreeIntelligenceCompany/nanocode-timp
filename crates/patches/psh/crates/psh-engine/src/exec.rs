//! The interpreter: lists, pipelines, commands, redirections, externals.
//!
//! Written as async functions over the AST (D1050); every `.await` is a point where the
//! vproc can wait without blocking the thread. Recursion goes through boxed futures.

use std::future::poll_fn;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

use psh_syntax::{
    AndOr, AndOrOp, AssignValue, CaseTerminator, CmdId, Command, CommandKind, ListId, Pipeline,
    RedirFd, RedirOp, RedirTarget, Redirect, SimpleCommand,
};

use crate::builtins;
use crate::builtins::trap::{self, TrapKey};
use crate::expand::{self, Ctx};
use crate::fd::{Fd, FdObj, Pump};
use crate::host::{ChildFd, OpenOptions, SpawnSpec, error_text};
use crate::now::Now;
use crate::options::{SetOpt, Shopt};
use crate::pipe;
use crate::sched::{Join, LocalBoxFuture, held, safepoint};
use crate::state::{Code, Frame, Func, R, Unwind, Vp, is_name};

pub(crate) const DEFAULT_PATH: &[u8] = b"/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub(crate) fn run_list<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    id: ListId,
) -> LocalBoxFuture<'a, R> {
    let sched = vp.core.sched.clone();
    held(&sched, move |lease| async move {
        let _lease = lease;
        let list = code.ast.list(id);
        let mut status = vp.status;
        for (i, item) in list.items.iter().enumerate() {
            let p = &item.first;
            // A signal that came during the last item is taken before this one starts,
            // also when it is a pipeline or a job (bash dies at once on a fatal one).
            if (vp.top && vp.sigs.peek(&vp.core) != 0) || vp.own_sigs.get() != 0 {
                trap::take_signals(vp).await?;
            }
            status = if item.background {
                background(vp, code, id, i).await?
            } else if item.rest.is_empty()
                && p.stages.len() == 1
                && !p.negated()
                && p.time.is_none()
            {
                // The common case, without the and-or and pipeline frames: less stack
                // per nesting level (D1050).
                let id = p.stages[0].cmd;
                if let Some(now) = crate::now::command(vp, code, id, true) {
                    match now {
                        Now::Done(r) => r?,
                        Now::Later(f) => f.await?,
                    }
                } else {
                    run_command(vp, code, id).await?
                }
            } else {
                andor(vp, code, item).await?
            };
            vp.status = status;
        }
        Ok(status)
    })
}

fn background<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    list: ListId,
    item: usize,
) -> LocalBoxFuture<'a, R> {
    Box::pin(run_background(vp, code, list, item))
}

fn andor<'a>(vp: &'a mut Vp, code: &'a Rc<Code>, ao: &'a AndOr) -> LocalBoxFuture<'a, R> {
    Box::pin(run_andor(vp, code, ao))
}

/// `cmd &`: a job, run as a detached subshell task (D1900).
async fn run_background(vp: &mut Vp, code: &Rc<Code>, list: ListId, item: usize) -> R {
    let mut sub = enter(vp).await?;
    sub.loops = 0;
    let code = code.clone();
    let ao = &code.ast.list(list).items[item];
    let text = code.ast.text(ao.span).trim_end();
    let text = text
        .strip_suffix('&')
        .unwrap_or(text)
        .trim_end()
        .to_string();
    // One simple command: the job is its program (bash runs it as the job's process).
    let direct = ao.rest.is_empty()
        && ao.first.stages.len() == 1
        && !ao.first.negated()
        && ao.first.time.is_none()
        && matches!(
            code.ast.cmd(ao.first.stages[0].cmd).kind,
            CommandKind::Simple(_)
        );
    // A shell that is its own process forks for a job that is no program, as bash
    // does: the copy is the job's process, with a pid, and outlives the shell (D1900).
    let forks = sub.fds.all_files() && vp.core.host.forks();
    sub.fork_job = forks && direct;
    sub.bg_simple = direct;
    sub.job_own = direct;
    sub.job_shell = !direct;
    // The job's vproc is the subshell of a job that is one `( … )`, as bash forks once
    // for it: its commands are the job's own, and a signal sent to the job ends them.
    sub.stage_subshell = ao.rest.is_empty()
        && ao.first.stages.len() == 1
        && !ao.first.negated()
        && ao.first.time.is_none()
        && matches!(
            code.ast.cmd(ao.first.stages[0].cmd).kind,
            CommandKind::Subshell(_)
        );
    let job = vp
        .jobs
        .borrow_mut()
        .add(text, vp.core.next_job_id(), direct || forks);
    sub.job = Some(job.clone());
    vp.last_bg = Some(job.clone());
    let j = job.clone();
    let parent = vp.top.then(|| vp.sigs.clone());
    let id = vp.core.sched.spawn_task(Box::pin(async move {
        j.begin();
        if forks
            && !direct
            && let Some(status) = fork_job(&mut sub).await
        {
            j.finish(status);
            if let Some(sigs) = &parent {
                sigs.child_ended(&sub.core);
            }
            return;
        }
        let ao = &code.ast.list(list).items[item];
        // The job's own status is not errexit's or the ERR trap's to judge (only the
        // commands inside it are).
        let p = &ao.first;
        let r = if ao.rest.is_empty() && p.stages.len() == 1 && !p.negated() && p.time.is_none() {
            let traps = sub
                .traps
                .map
                .values()
                .any(|t| t.active && !t.action.is_empty());
            if direct {
                let own = Some(std::ptr::from_ref(code.ast.cmd(p.stages[0].cmd)) as usize);
                sub.own_simple = own;
                if !traps {
                    sub.exec_tail = own;
                }
            }
            run_command_unchecked(&mut sub, &code, p.stages[0].cmd).await
        } else {
            Box::pin(run_andor(&mut sub, &code, ao)).await
        };
        let status = r.unwrap_or_else(|u| u.status(sub.status));
        Box::pin(trap::exit_trap(&mut sub, status)).await;
        j.finish(status);
        if let Some(sigs) = &parent {
            sigs.child_ended(&sub.core);
        }
        if sub.core.forked.get().is_some() {
            sub.core.forked.set(Some(Some(status)));
        }
    }));
    job.set_task(id);
    Ok(0)
}

fn run_coproc<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    span: psh_syntax::Span,
    cp: &'a psh_syntax::Coproc,
) -> LocalBoxFuture<'a, R> {
    Box::pin(coproc(vp, code, span, cp))
}

async fn coproc(
    vp: &mut Vp,
    code: &Rc<Code>,
    span: psh_syntax::Span,
    cp: &psh_syntax::Coproc,
) -> R {
    let name = match &cp.name {
        Some(w) => code.ast.text(w.span).to_string(),
        None => "COPROC".to_string(),
    };
    if !is_name(name.as_bytes()) {
        vp.error(&format!("`{name}': not a valid identifier")).await;
        return Ok(1);
    }
    let mut sub = enter(vp).await?;
    sub.loops = 0;
    let (to_r, to_w) = pipe::pipe(&sub.core.sched);
    let (from_r, from_w) = pipe::pipe(&sub.core.sched);
    sub.fds.set(0, Rc::new(FdObj::PipeRead(to_r)));
    sub.fds.set(1, Rc::new(FdObj::PipeWrite(from_w)));
    let mut free = (10..=63).rev().filter(|n| vp.fds.get(*n).is_none());
    let (Some(rfd), Some(wfd)) = (free.next(), free.next()) else {
        vp.error("coproc: cannot open pipe").await;
        return Ok(1);
    };
    vp.fds.set(rfd, Rc::new(FdObj::PipeRead(from_r)));
    vp.fds.set(wfd, Rc::new(FdObj::PipeWrite(to_w)));
    let text = code.ast.text(span).trim_end().to_string();
    let job = vp.jobs.borrow_mut().add(text, vp.core.next_job_id(), false);
    *job.coproc.borrow_mut() = Some(name.clone());
    sub.job = Some(job.clone());
    vp.last_bg = Some(job.clone());
    let code = code.clone();
    let body = cp.body;
    let j = job.clone();
    let parent = vp.top.then(|| vp.sigs.clone());
    let id = vp.core.sched.spawn_task(Box::pin(async move {
        let r = run_command_unchecked(&mut sub, &code, body).await;
        let status = r.unwrap_or_else(|u| u.status(sub.status));
        Box::pin(trap::exit_trap(&mut sub, status)).await;
        j.finish(status);
        if let Some(sigs) = &parent {
            sigs.child_ended(&sub.core);
        }
    }));
    job.set_task(id);
    let var = vp.vars.entry(&name);
    var.value = crate::vars::Value::Indexed(
        [
            (0, rfd.to_string().into_bytes()),
            (1, wfd.to_string().into_bytes()),
        ]
        .into_iter()
        .collect(),
    );
    let pid = job.pid().to_string().into_bytes();
    vp.vars.entry(&format!("{name}_PID")).set(pid);
    Ok(0)
}

/// Forks the shell's process for the background job `vp` runs in (D1900). `Some`: this
/// is still the shell, the job ran in the copy and ended with that status. `None`: this
/// process is to run the job: the copy, where `vp` is the shell now (it takes the
/// signals, ignoring INT and QUIT as a job of bash without job control does, and the
/// parent's tasks are forgotten), or the shell itself when it could not fork.
async fn fork_job(vp: &mut Vp) -> Option<i32> {
    fork_copy(vp, true).await
}

async fn fork_copy(vp: &mut Vp, job: bool) -> Option<i32> {
    let prepared = vp.core.host.prepare_fork()?;
    let forked = {
        let _held = vp.core.sched.shared.hold();
        prepared.fork()
    };
    match forked {
        Err(e) => {
            vp.error(&format!("fork: {}", error_text(&e))).await;
            None
        }
        Ok(crate::host::Forked::Child) => {
            vp.core.sched.forget_others();
            vp.core.forked.set(Some(None));
            vp.top = true;
            vp.sigs = crate::state::Sigs::Shell;
            // A copy catches every signal, as the shell did before (D1900).
            vp.core.trap_wants.set(u64::MAX);
            vp.core.update_catch();
            vp.bashpid = Some(vp.core.host.pid());
            if !job {
                return None;
            }
            let mut traps = (*vp.traps).clone();
            for sig in [crate::host::SIGINT, crate::host::SIGQUIT] {
                traps
                    .map
                    .entry(trap::TrapKey::Signal(sig))
                    .or_insert_with(|| trap::Trap {
                        action: Rc::from(&b""[..]),
                        active: true,
                        held: None,
                    });
            }
            vp.traps = Rc::new(traps);
            None
        }
        Ok(crate::host::Forked::Parent(proc)) => {
            let mut proc = ProcGuard {
                proc: Rc::new(std::cell::RefCell::new(Some(proc))),
                core: vp.core.clone(),
                job: vp.job.clone(),
            };
            if let Some(job) = &vp.job {
                job.started(&proc.proc);
            }
            // The copy has the job's descriptors: a pipe it closes is closed.
            vp.fds = Default::default();
            let job = vp.job.clone();
            let st = poll_fn(|cx| {
                while let Poll::Ready(sig) = proc.poll_stop(cx) {
                    if let Some(j) = &job {
                        j.stop(sig);
                    }
                }
                proc.poll_wait(cx)
            })
            .await;
            if let Some(job) = &vp.job {
                job.ended(match st {
                    crate::host::ExitStatus::Signaled(sig) => Some(sig),
                    crate::host::ExitStatus::Exited(_) => None,
                });
            }
            if let crate::host::ExitStatus::Signaled(sig) = st
                && vp.job.is_none()
            {
                vp.core.fg_signal.set(Some((sig, proc.pid())));
            }
            Some(st.code())
        }
    }
}

/// The command of a background job that is one simple command, expanded (D1900): a
/// program runs as the job's process, also where a utility of psh has its name; a
/// function, a builtin, a shell psh runs itself or a utility without a program runs
/// in a forked copy of the shell, where the host forks.
async fn run_job_argv(vp: &mut Vp, argv: Vec<Vec<u8>>, assigns: Vec<(String, Vec<u8>)>) -> R {
    let name = &argv[0];
    let inside = std::str::from_utf8(name)
        .ok()
        .is_some_and(|n| vp.funcs.contains_key(n))
        || builtins::get(vp, name).is_some();
    if !inside && crate::util::job_is_program(vp, name).await {
        return run_external(vp, argv, assigns).await;
    }
    match fork_job(vp).await {
        Some(status) => Ok(status),
        None if !inside
            && vp.core.forked.get().is_some()
            && crate::util::lookup(vp, name)
                .await
                .is_some_and(crate::util::is_nested_shell) =>
        {
            let opts = ExtOpts {
                shell: true,
                process: true,
                ..Default::default()
            };
            run_external_with(vp, argv, assigns, opts).await
        }
        None => run_argv(vp, argv, assigns).await,
    }
}

async fn run_andor(vp: &mut Vp, code: &Rc<Code>, ao: &AndOr) -> R {
    // Every pipeline but the last runs with errexit suspended (D1281).
    let n = ao.rest.len();
    let saved = vp.no_errexit;
    vp.no_errexit |= n > 0;
    let r = andor_pipeline(vp, code, &ao.first).await;
    vp.no_errexit = saved;
    let mut status = r?;
    for (k, (op, p)) in ao.rest.iter().enumerate() {
        vp.status = status;
        let run = match op {
            AndOrOp::And => status == 0,
            AndOrOp::Or => status != 0,
        };
        if run {
            vp.no_errexit |= k + 1 < n;
            let r = andor_pipeline(vp, code, p).await;
            vp.no_errexit = saved;
            status = r?;
        }
    }
    Ok(status)
}

pub(crate) async fn andor_pipeline(vp: &mut Vp, code: &Rc<Code>, p: &Pipeline) -> R {
    if p.stages.len() == 1
        && !p.negated()
        && p.time.is_none()
        && let Some(now) = crate::now::command(vp, code, p.stages[0].cmd, true)
    {
        return match now {
            Now::Done(r) => r,
            Now::Later(f) => f.await,
        };
    }
    Box::pin(run_pipeline(vp, code, p)).await
}

/// `set -x` for a simple command: its prefix assignments, then its words (D1285).
async fn xtrace_command(vp: &mut Vp, assigns: &[(String, Vec<u8>)], argv: &[Vec<u8>]) {
    for (n, v) in assigns {
        let line = builtins::set::xtrace_assign(n.as_bytes(), b"=", v);
        builtins::set::xtrace(vp, &line).await;
    }
    builtins::set::xtrace(vp, &builtins::set::xtrace_line(argv)).await;
}

/// `PIPESTATUS`: the statuses of the last foreground pipeline's commands.
pub(crate) fn set_pipestatus(vp: &mut Vp, statuses: &[i32]) {
    // After most commands the array has the elements it had: their digits are
    // rewritten where they are (building the array anew was 7% of a loop's samples).
    if let Some(var) = vp.vars.get_mut("PIPESTATUS")
        && let crate::vars::Value::Indexed(map) = &mut var.value
        && map.keys().copied().eq(0..statuses.len() as i64)
    {
        map.rewrite(|map| {
            for (value, status) in map.values_mut().zip(statuses) {
                value.clear();
                let _ = std::io::Write::write_fmt(value, format_args!("{status}"));
            }
        });
        return;
    }
    let map = statuses
        .iter()
        .enumerate()
        .map(|(i, s)| (i as i64, s.to_string().into_bytes()))
        .collect();
    vp.vars.entry("PIPESTATUS").value = crate::vars::Value::Indexed(map);
}

/// errexit and the ERR trap after a command whose failure counts: a simple command
/// (with function calls), a subshell, `((…))`, `[[ … ]]`, a pipeline of several
/// commands (D1281).
pub(crate) async fn check_failure(vp: &mut Vp, status: i32) -> R {
    if status != 0 && !vp.no_errexit {
        if vp.traps.live() {
            // A signal that came while the command ran is taken first: one that kills
            // the shell (`( kill -USR1 $$ )`) leaves no ERR trap to run.
            if (vp.top && vp.sigs.peek(&vp.core) != 0) || vp.own_sigs.get() != 0 {
                trap::take_signals(vp).await?;
            }
            Box::pin(trap::err_trap(vp, status)).await?;
        }
        if vp.opts.get(SetOpt::Errexit) {
            return Err(Unwind::Exit(status));
        }
    }
    Ok(status)
}

/// bash reports a foreground program a signal ended, other than INT and PIPE (D1303):
/// TERM as `DESCRIPTION COMMAND`, the others as `NAME: line N: PID DESCRIPTION COMMAND`.
async fn report_signal_death(vp: &mut Vp, code: &Rc<Code>, cmd: &Command, status: i32) {
    let Some((sig, pid)) = vp.core.fg_signal.take() else {
        return;
    };
    if status != 128 + sig || sig == crate::host::SIGINT || sig == crate::host::SIGPIPE {
        return;
    }
    let text = String::from_utf8_lossy(&command_text(code, cmd)).into_owned();
    let desc = crate::signals::describe(sig);
    if sig == crate::host::SIGTERM || matches!(cmd.kind, CommandKind::Subshell(_)) {
        vp.error_raw(format!("{desc:<27}{text}\n").as_bytes()).await;
    } else {
        vp.error(&format!("{pid:>5} {desc:<27}{text}")).await;
    }
}

/// The DEBUG trap before a command, with `BASH_COMMAND` set to its text (D1283).
async fn debug_trap(vp: &mut Vp, code: &Rc<Code>, cmd: &Command) -> Result<bool, Unwind> {
    if vp.in_debug_trap {
        return Ok(false);
    }
    // Any trap may read it (`trap 'echo "failed: $BASH_COMMAND"' EXIT`), not only DEBUG.
    if vp.in_trap.is_none() {
        let text = command_text(code, cmd);
        vp.vars.entry("BASH_COMMAND").set(text);
    }
    if vp.traps.action(TrapKey::Debug).is_none_or(|a| a.is_empty()) {
        return Ok(false);
    }
    vp.line = code.line(cmd.span.start);
    if !vp.opts.shopt(Shopt::Extdebug) {
        return trap::run_trap(vp, TrapKey::Debug).await.map(|()| false);
    }
    let action = vp.traps.action(TrapKey::Debug).unwrap_or_default();
    let status = vp.status;
    vp.in_debug_trap = true;
    let n = trap::run_action_status(vp, TrapKey::Debug, &action, status).await;
    vp.in_debug_trap = false;
    let n = n?;
    if n == 2 && vp.in_function() {
        return Err(Unwind::Return(status));
    }
    Ok(n != 0)
}

async fn arith_for_debug(vp: &mut Vp, code: &Rc<Code>, w: &psh_syntax::Word) -> Result<(), Unwind> {
    if !vp.traps.live() || vp.in_debug_trap {
        return Ok(());
    }
    if vp.in_trap.is_none() {
        let mut text = b"(( ".to_vec();
        text.extend_from_slice(code.ast.text(w.span).trim().as_bytes());
        text.extend_from_slice(b" ))");
        vp.vars.entry("BASH_COMMAND").set(text);
    }
    trap::run_trap(vp, TrapKey::Debug).await
}

/// A command's text for `BASH_COMMAND`: its source with blanks collapsed (bash prints
/// it from the tree; this is close for the commands agents write).
fn command_text(code: &Rc<Code>, cmd: &Command) -> Vec<u8> {
    if matches!(cmd.kind, CommandKind::Simple(_))
        && let Some(id) = code
            .ast
            .cmd_ids()
            .find(|&id| std::ptr::eq(code.ast.cmd(id), cmd))
    {
        let printed = psh_syntax::print_function_bash(&code.ast, id);
        return printed.into_bytes();
    }
    let text = code.ast.text(cmd.span);
    let text = match &cmd.kind {
        // The header only: `for i in 1 2`, `case x in `.
        CommandKind::For(_) => text.split([';', '\n']).next().unwrap_or(text).trim_end(),
        CommandKind::Case(_) => text
            .find(" in")
            .and_then(|i| text.get(..i + 4))
            .unwrap_or(text),
        _ => text,
    };
    let mut out = Vec::with_capacity(text.len());
    let mut blank = false;
    for b in text.bytes() {
        if b == b' ' || b == b'\t' {
            if !blank {
                out.push(b' ');
            }
            blank = true;
        } else {
            out.push(b);
            blank = false;
        }
    }
    out
}

async fn run_pipeline(vp: &mut Vp, code: &Rc<Code>, p: &Pipeline) -> R {
    let Some(time) = p.time else {
        return run_untimed(vp, code, p).await;
    };
    // `time`: bash reports after the pipeline, also when the shell exits inside it,
    // and not when a function returns from inside it.
    let start = crate::timing::start(vp);
    let subshell = matches!(p.stages.as_slice(), [stage]
        if matches!(code.ast.cmd(stage.cmd).kind, CommandKind::Subshell(_)));
    if subshell {
        vp.time_subshell = Some(time.posix);
    }
    let r = Box::pin(run_untimed(vp, code, p)).await;
    let subshell_ran = subshell && vp.time_subshell.take().is_none();
    if !subshell_ran && !matches!(r, Err(Unwind::Return(_))) {
        crate::timing::report(vp, time.posix, start).await;
    }
    r
}

async fn run_untimed(vp: &mut Vp, code: &Rc<Code>, p: &Pipeline) -> R {
    // `!` suspends errexit for the whole pipeline (D1281).
    let saved = vp.no_errexit;
    vp.no_errexit |= p.negated();
    let r = run_pipeline_stages(vp, code, p).await;
    vp.no_errexit = saved;
    let status = r?;
    Ok(if p.negated() {
        i32::from(status == 0)
    } else {
        status
    })
}

async fn run_pipeline_stages(vp: &mut Vp, code: &Rc<Code>, p: &Pipeline) -> R {
    if p.stages.is_empty() {
        return Ok(0);
    }
    if p.stages.len() == 1 {
        return run_command(vp, code, p.stages[0].cmd).await;
    }
    let n = p.stages.len();
    // `shopt -s lastpipe`: the last command runs in this shell (no job control here).
    let lastpipe = vp.opts.shopt(Shopt::Lastpipe);
    let mut joins: Vec<Join<i32>> = Vec::with_capacity(n);
    // The stages start first to last, as bash forks them, and each expands its words
    // and opens its own redirections before the gate; its command runs once every
    // stage got that far (`pass_gate`), however long an open takes. So a later
    // stage's `> out` is there for `ls` (`ls | cat > out`), while `echo *`
    // expanded before it, and `tee out` in `ls | tee out | comm - f > out` writes
    // after the last stage truncated `out`.
    let gate = Rc::new(StageGate {
        arrived: std::cell::RefCell::new(vec![false; n]),
        passed: std::cell::RefCell::new(vec![false; n]),
        waiters: Default::default(),
    });
    let mut ready: Vec<Vp> = Vec::with_capacity(n);
    let start = |ready: &mut Vec<Vp>, joins: &mut Vec<Join<i32>>| {
        let first = joins.len();
        for (k, sub) in ready.drain(..).enumerate() {
            let cmd = p.stages[first + k].cmd;
            joins.push(spawn_sub(sub, code.clone(), Body::Stage(cmd)));
        }
    };
    let mut next_in: Option<Fd> = None;
    // The pipe the next stage reads, watched at its gate.
    let mut next_watch: Option<pipe::Watch> = None;
    let mut last_here = None;
    for (i, stage) in p.stages.iter().enumerate() {
        if i + 1 == n && lastpipe {
            start(&mut ready, &mut joins);
            let saved = vp.fds.clone();
            if let Some(r) = next_in.take() {
                vp.fds.set(0, r);
            }
            vp.stage_gate = Some(GateTicket::new(
                &gate,
                i,
                next_watch.take().into_iter().collect(),
            ));
            let r = run_command_unchecked(vp, code, stage.cmd).await;
            vp.stage_gate = None;
            restore_fds(vp, saved);
            last_here = Some(r);
            break;
        }
        let cmd = code.ast.cmd(stage.cmd);
        // bash runs a simple stage's DEBUG trap before it forks, also under functrace
        // (where the stage's copy would run it again: it skips that one).
        let functrace = vp.opts.get(SetOpt::Functrace);
        let parent_debug = vp.traps.live()
            && !vp.opts.shopt(Shopt::Extdebug)
            && match cmd.kind {
                CommandKind::Simple(_) => true,
                CommandKind::Arith(_) | CommandKind::Cond(_) | CommandKind::Case(_) => !functrace,
                _ => false,
            };
        if parent_debug {
            debug_trap(vp, code, cmd).await?;
        }
        let mut sub = enter(vp).await?;
        if parent_debug && functrace {
            sub.debug_skip = Some(std::ptr::from_ref(cmd) as usize);
        }
        sub.jobs = Rc::new(std::cell::RefCell::new(vp.jobs.borrow().for_stage()));
        sub.stage_subshell = matches!(code.ast.cmd(stage.cmd).kind, CommandKind::Subshell(_));
        if !matches!(code.ast.cmd(stage.cmd).kind, CommandKind::Simple(_)) {
            sub.loops = 0;
        }
        if let Some(r) = next_in.take() {
            sub.fds.set(0, r);
        }
        let mut pipes: Vec<pipe::Watch> = next_watch.take().into_iter().collect();
        if i + 1 < n {
            let (r, w) = pipe::pipe(&sub.core.sched);
            pipes.push(w.watch());
            next_watch = Some(r.watch());
            let w: Fd = Rc::new(FdObj::PipeWrite(w));
            sub.fds.set(1, w.clone());
            if stage.pipe_stderr {
                sub.fds.set(2, w);
            }
            next_in = Some(Rc::new(FdObj::PipeRead(r)));
        }
        sub.stage_gate = Some(GateTicket::new(&gate, i, pipes));
        ready.push(sub);
    }
    start(&mut ready, &mut joins);
    let mut statuses = Vec::with_capacity(n);
    for j in joins {
        match crate::signals::or_signal(vp, crate::signals::Gives::Fatal, j).await {
            Ok(s) => statuses.push(s),
            // The shell ends at its next safepoint; the stages run on as tasks (D1903).
            Err(sig) => return Ok(128 + sig),
        }
    }
    notice_done_jobs(vp);
    if let Some(r) = last_here {
        statuses.push(r?);
    }
    let last = statuses.last().copied().unwrap_or(0);
    if let Some(stage) = p.stages.last() {
        vp.line = code.line(code.ast.cmd(stage.cmd).span.start);
    }
    // `set -o pipefail`: the last command that failed decides.
    let status = if vp.opts.get(SetOpt::Pipefail) {
        statuses
            .iter()
            .rev()
            .copied()
            .find(|&s| s != 0)
            .unwrap_or(0)
    } else {
        last
    };
    set_pipestatus(vp, &statuses);
    if last != 0
        && p.stages
            .last()
            .is_some_and(|s| matches!(code.ast.cmd(s.cmd).kind, CommandKind::Subshell(_)))
    {
        check_failure(vp, last).await?;
    }
    check_failure(vp, status).await
}

/// The start gate of a pipeline's stages: which have reached it and which went on
/// past it, and the stages waiting there.
pub(crate) struct StageGate {
    arrived: std::cell::RefCell<Vec<bool>>,
    passed: std::cell::RefCell<Vec<bool>>,
    waiters: std::cell::RefCell<Vec<std::task::Waker>>,
}

impl StageGate {
    fn wake_all(&self) {
        for w in self.waiters.borrow_mut().drain(..) {
            w.wake();
        }
    }

    fn register(&self, cx: &std::task::Context<'_>) {
        let mut waiters = self.waiters.borrow_mut();
        if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
            waiters.push(cx.waker().clone());
        }
    }
}

/// A stage's place at its pipeline's [`StageGate`]: it arrives once, when its command
/// is about to run or when the stage ends before that. It watches the pipes between
/// the stage and its neighbours.
pub(crate) struct GateTicket {
    gate: Rc<StageGate>,
    index: usize,
    pipes: Vec<pipe::Watch>,
}

impl GateTicket {
    fn new(gate: &Rc<StageGate>, index: usize, pipes: Vec<pipe::Watch>) -> Rc<GateTicket> {
        Rc::new(GateTicket {
            gate: gate.clone(),
            index,
            pipes,
        })
    }

    fn arrive(&self) {
        if !std::mem::replace(&mut self.gate.arrived.borrow_mut()[self.index], true) {
            self.gate.wake_all();
        }
    }

    fn pass(&self) {
        self.arrive();
        if !std::mem::replace(&mut self.gate.passed.borrow_mut()[self.index], true) {
            self.gate.wake_all();
        }
    }

    /// Whether every stage of the pipeline reached the gate.
    fn open(&self) -> bool {
        self.gate.arrived.borrow().iter().all(|a| *a)
    }
}

impl Drop for GateTicket {
    fn drop(&mut self) {
        self.pass();
    }
}

/// A pipeline stage's command waits here, after its words and redirections, until
/// every stage got that far, as bash's stage processes have all started and opened
/// their files by the time the first one's program runs. However long a stage takes
/// to get there (a redirection's file opens on a host thread), the others wait; one
/// goes on early only when the stage at the other end of one of its pipes waits on it
/// before its own gate (`echo x | echo "$(cat)"`), which would otherwise never come.
pub(crate) async fn pass_gate(vp: &mut Vp) {
    let Some(ticket) = vp.stage_gate.take() else {
        return;
    };
    ticket.arrive();
    let mut yielded = false;
    let ticket_ref = &ticket;
    std::future::poll_fn(move |cx| {
        let ticket = ticket_ref;
        // Every stage yields once, so the stages' commands start in pipeline order
        // even when the last one to reach the gate opens it.
        if !std::mem::replace(&mut yielded, true) {
            cx.waker().wake_by_ref();
            return std::task::Poll::Pending;
        }
        if ticket.open() {
            return std::task::Poll::Ready(());
        }
        // Every watch registers, so a neighbour that starts waiting wakes this one.
        let mut waited_on = false;
        for w in &ticket.pipes {
            waited_on |= w.poll_waited_on(cx);
        }
        if waited_on {
            return std::task::Poll::Ready(());
        }
        ticket.gate.register(cx);
        std::task::Poll::Pending
    })
    .await;
    ticket.pass();
}

/// Clones the state for a subshell, or fails past the nesting limit (D1050).
pub(crate) async fn enter(vp: &mut Vp) -> Result<Vp, Unwind> {
    // The subshell shares the variables as they are now instead of copying them.
    vp.vars.settle();
    enter_shared(vp).await
}

/// [`enter`] for a caller that cannot change the vproc: the subshell copies what the
/// vproc changed since it last made one.
pub(crate) async fn enter_shared(vp: &Vp) -> Result<Vp, Unwind> {
    if vp.depth >= vp.core.max_depth {
        vp.error(&format!(
            "maximum nesting level exceeded ({})",
            vp.core.max_depth
        ))
        .await;
        return Err(Unwind::Abort(2));
    }
    Ok(vp.subshell())
}

pub(crate) enum Body {
    List(ListId),
    /// A pipeline stage: its own status is the pipeline's to judge, not errexit's.
    Stage(CmdId),
    Timed(ListId, bool, crate::timing::Start),
}

/// Runs a subshell as its own task; the handle yields its exit status.
pub(crate) fn spawn_sub(sub: Vp, code: Rc<Code>, body: Body) -> Join<i32> {
    let sched = sub.core.sched.clone();
    sched.spawn(async move {
        let mut sub = sub;
        let r = match body {
            Body::List(l) => run_list(&mut sub, &code, l).await,
            Body::Timed(l, posix, start) => {
                let r = run_list(&mut sub, &code, l).await;
                if !matches!(r, Err(Unwind::Return(_))) {
                    crate::timing::report(&mut sub, posix, start).await;
                }
                r
            }
            Body::Stage(c) => {
                let cmd = code.ast.cmd(c);
                // bash runs an `if`, loop or `case` stage without the subshell's exit
                // processing: an EXIT trap set there fires only on `exit`.
                if matches!(
                    cmd.kind,
                    CommandKind::If(_)
                        | CommandKind::While(_)
                        | CommandKind::For(_)
                        | CommandKind::Select(_)
                        | CommandKind::ArithFor(_)
                        | CommandKind::Case(_)
                ) {
                    let r = run_command_unchecked(&mut sub, &code, c).await;
                    let last = sub.status;
                    return match r {
                        Ok(s) => s,
                        Err(u @ Unwind::Exit(_)) => {
                            let status = u.status(last);
                            Box::pin(trap::exit_trap(&mut sub, status)).await
                        }
                        Err(u) => u.status(last),
                    };
                }
                // bash does not exec while a trap could still run in the subshell.
                let traps = sub
                    .traps
                    .map
                    .values()
                    .any(|t| t.active && !t.action.is_empty());
                if matches!(cmd.kind, CommandKind::Simple(_)) {
                    sub.stage_simple = true;
                    sub.own_simple = Some(std::ptr::from_ref(cmd) as usize);
                    if !traps {
                        sub.exec_tail = sub.own_simple;
                    }
                }
                run_command_unchecked(&mut sub, &code, c).await
            }
        };
        let last = sub.status;
        let status = r.unwrap_or_else(|u| u.status(last));
        Box::pin(trap::exit_trap(&mut sub, status)).await
    })
}

pub(crate) fn run_command<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    id: CmdId,
) -> LocalBoxFuture<'a, R> {
    run_command_with(vp, code, id, true)
}

/// A command whose status errexit does not look at (a pipeline stage).
fn run_command_unchecked<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    id: CmdId,
) -> LocalBoxFuture<'a, R> {
    run_command_with(vp, code, id, false)
}

fn run_command_with<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    id: CmdId,
    check: bool,
) -> LocalBoxFuture<'a, R> {
    // Keep this body lean: its poll frame is on the stack once per nesting level
    // (D1059). Traps and errexit go through the boxed helpers below.
    let sched = vp.core.sched.clone();
    held(&sched, move |lease| async move {
        let _lease = lease;
        safepoint(&vp.core.sched).await;
        // A job sent a signal that ends processes ends here (D1900).
        if let Some(sig) = vp.job.as_ref().and_then(|j| j.killed()) {
            return Err(Unwind::Exit(128 + sig));
        }
        let cmd = code.ast.cmd(id);
        let skip = match before_command(vp, code, cmd) {
            Some(f) => f.await?,
            None => false,
        };
        if skip {
            return Ok(vp.status);
        }
        let mark = vp.subst_fds.len();
        let last_args = vp.last_args.len();
        if matches!(cmd.kind, CommandKind::Simple(_)) {
            vp.core.fg_signal.set(None);
        }
        let result = match &cmd.kind {
            CommandKind::Simple(s) => run_simple(vp, code, cmd, s).await,
            CommandKind::Coproc(cp) => {
                vp.line = code.line(cmd.span.start);
                run_coproc(vp, code, cmd.span, cp).await
            }
            _ if cmd.redirects.is_empty() && vp.stage_gate.is_none() => {
                run_compound(vp, code, cmd).await
            }
            _ => Box::pin(with_redirects(vp, code, cmd)).await,
        };
        // Process substitutions of this command are closed when it completes.
        if vp.subst_fds.len() > mark {
            for n in vp.subst_fds.split_off(mark) {
                vp.fds.close(n);
            }
        }
        if vp.last_args.len() > last_args {
            let done = vp.last_args[last_args..]
                .iter()
                .map(|a| size_of::<Vec<u8>>() + crate::sched::heap(a.capacity()))
                .fold(0, usize::saturating_add);
            vp.last_held.set(vp.last_held.bytes() - done);
            let last = vp.last_args.swap_remove(last_args);
            vp.last_args.truncate(last_args);
            if !set_underscore(vp, last) {
                let f: LocalBoxFuture<'_, ()> = Box::pin(vp.error("_: readonly variable"));
                f.await;
            }
        }
        let status = result?;
        match after_command(vp, code, cmd, status, check) {
            Some(f) => f.await,
            None => Ok(status),
        }
    })
}

/// `$_` after a command: its last word, not exported (bash), unless `_` is readonly.
pub(crate) fn set_underscore(vp: &mut Vp, last: Vec<u8>) -> bool {
    vp.cmd_name = None;
    let var = vp.vars.entry("_");
    if var.readonly {
        return false;
    }
    var.set(last);
    var.exported = false;
    true
}

/// Before a command: pending signals, the DEBUG trap (D1283, D1284).
fn before_command<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    cmd: &'a Command,
) -> Option<LocalBoxFuture<'a, Result<bool, Unwind>>> {
    let signals = (vp.top && vp.sigs.peek(&vp.core) != 0) || vp.own_sigs.get() != 0;
    let skip = vp.debug_skip.is_some_and(|p| p == std::ptr::from_ref(cmd) as usize);
    if skip {
        vp.debug_skip = None;
    }
    let debug = !skip
        && vp.traps.live()
        && matches!(
            cmd.kind,
            CommandKind::Simple(_)
                | CommandKind::Arith(_)
                | CommandKind::Cond(_)
                | CommandKind::Case(_)
        );
    if !signals && !debug {
        return None;
    }
    Some(Box::pin(async move {
        if signals {
            trap::take_signals(vp).await?;
        }
        if debug {
            return debug_trap(vp, code, cmd).await;
        }
        Ok(false)
    }))
}

/// After a command: `PIPESTATUS`, then errexit and the ERR trap. Compound commands
/// other than these fail only through a command inside them, which errexit has seen
/// already (D1281).
fn after_command<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    cmd: &'a Command,
    status: i32,
    check: bool,
) -> Option<LocalBoxFuture<'a, R>> {
    if !matches!(
        cmd.kind,
        CommandKind::Simple(_)
            | CommandKind::Subshell(_)
            | CommandKind::Arith(_)
            | CommandKind::Cond(_)
    ) {
        return None;
    }
    set_pipestatus(vp, &[status]);
    // A program a signal ended is reported first (D1303); through this boxed helper, so
    // the per-level frame of `run_command_with` stays small (D1059).
    if check
        && !vp.in_subst
        && matches!(cmd.kind, CommandKind::Simple(_) | CommandKind::Subshell(_))
        && vp
            .core
            .fg_signal
            .get()
            .is_some_and(|(sig, _)| status == 128 + sig)
    {
        return Some(Box::pin(async move {
            report_signal_death(vp, code, cmd, status).await;
            match after_errexit(vp, code, cmd, status, check) {
                Some(f) => f.await,
                None => Ok(status),
            }
        }));
    }
    after_errexit(vp, code, cmd, status, check)
}

/// errexit and the ERR trap after a command (D1281).
pub(crate) fn after_errexit<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    cmd: &'a Command,
    status: i32,
    check: bool,
) -> Option<LocalBoxFuture<'a, R>> {
    if status == 0 {
        return None;
    }
    let err_trap_new = std::mem::take(&mut vp.err_trap_new);
    if !check || vp.no_errexit {
        return None;
    }
    if err_trap_new {
        return vp.opts.get(SetOpt::Errexit).then(|| {
            Box::pin(std::future::ready(Err(Unwind::Exit(status)))) as LocalBoxFuture<'a, R>
        });
    }
    // `$LINENO` in the ERR trap: this command's line, not the last line a function it
    // called ran; `$BASH_COMMAND` its text.
    vp.line = code.line(cmd.span.start);
    if vp.traps.action(TrapKey::Err).is_some() {
        let text = command_text(code, cmd);
        vp.vars.entry("BASH_COMMAND").set(text);
    }
    Some(Box::pin(check_failure(vp, status)))
}

/// Runs a compound command with its redirections applied, then restores the
/// descriptors. A failed redirection is status 1 and the body does not run.
async fn with_redirects(vp: &mut Vp, code: &Rc<Code>, cmd: &Command) -> R {
    let saved = if cmd.redirects.is_empty() {
        None
    } else {
        let saved = vp.fds.clone();
        let line = std::mem::replace(&mut vp.line, code.line(cmd.redirects[0].span.start));
        match Box::pin(apply_redirects(vp, code, &cmd.redirects)).await {
            Ok(true) => {}
            Ok(false) => {
                restore_fds(vp, saved);
                vp.line = line;
                // The compound command failed itself: errexit and ERR see it (D1281).
                set_pipestatus(vp, &[1]);
                return check_failure(vp, 1).await;
            }
            Err(u) => {
                restore_fds(vp, saved);
                return Err(u);
            }
        }
        Some(saved)
    };
    if vp.stage_gate.is_some() {
        Box::pin(pass_gate(vp)).await;
    }
    let r = run_compound(vp, code, cmd).await;
    if let Some(saved) = saved {
        restore_fds(vp, saved);
    }
    r
}

/// Dispatches a compound command to its own boxed future: a plain function, so it adds
/// no frame of its own to the stack (D1050).
fn run_compound<'a>(vp: &'a mut Vp, code: &'a Rc<Code>, cmd: &'a Command) -> LocalBoxFuture<'a, R> {
    let sched = vp.core.sched.clone();
    match &cmd.kind {
        CommandKind::Brace(list) => run_list(vp, code, *list),
        CommandKind::Subshell(list) => held(&sched, move |lease| async move {
            let _lease = lease;
            run_subshell(vp, code, *list).await
        }),
        CommandKind::If(c) => held(&sched, move |lease| async move {
            let _lease = lease;
            run_if(vp, code, c).await
        }),
        CommandKind::While(w) => held(&sched, move |lease| async move {
            let _lease = lease;
            vp.loops += 1;
            let r = match crate::flat::compiled(code, cmd) {
                Some(prog) => crate::flat::run(vp, code, &prog).await,
                None => run_while(vp, code, w).await,
            };
            vp.loops -= 1;
            r
        }),
        CommandKind::For(f) => held(&sched, move |lease| async move {
            let _lease = lease;
            run_for(vp, code, cmd, f).await
        }),
        CommandKind::Select(f) => held(&sched, move |lease| async move {
            let _lease = lease;
            run_select(vp, code, cmd, f).await
        }),
        CommandKind::ArithFor(f) => held(&sched, move |lease| async move {
            let _lease = lease;
            vp.line = code.line(cmd.span.start);
            vp.loops += 1;
            let r = match crate::flat::compiled(code, cmd) {
                Some(prog) => crate::flat::run(vp, code, &prog).await,
                None => run_arith_for(vp, code, f).await,
            };
            vp.loops -= 1;
            r
        }),
        CommandKind::Case(c) => held(&sched, move |lease| async move {
            let _lease = lease;
            run_case(vp, code, cmd, c).await
        }),
        CommandKind::Cond(e) => held(&sched, move |lease| async move {
            let _lease = lease;
            crate::cond::run(vp, code, cmd, e).await
        }),
        CommandKind::Arith(w) => held(&sched, move |lease| async move {
            let _lease = lease;
            vp.line = code.line(cmd.span.end.saturating_sub(1));
            match arith_command(vp, code, w, "((: ", false).await? {
                Some(v) => Ok(i32::from(v == 0)),
                None => Ok(1),
            }
        }),
        CommandKind::Function(f) => Box::pin(define_function(vp, code, cmd, f)),
        _ => Box::pin(std::future::ready(Ok(0))),
    }
}

async fn run_subshell(vp: &mut Vp, code: &Rc<Code>, list: ListId) -> R {
    // A pipeline stage that is this subshell: the stage's vproc is it already.
    if std::mem::take(&mut vp.stage_subshell) {
        return run_list(vp, code, list).await;
    }
    let timed = vp
        .time_subshell
        .take()
        .map(|posix| (posix, crate::timing::start(vp)));
    let mut sub = enter(vp).await?;
    sub.loops = 0;
    let own_pid = vp.core.host.forks()
        && sub.fds.all_files()
        && code.ast.text(code.ast.list(list).span).contains("BASHPID");
    let join = if own_pid {
        let code = code.clone();
        vp.core.sched.spawn(async move {
            let mut sub = sub;
            if let Some(status) = fork_copy(&mut sub, false).await {
                return status;
            }
            let r = run_list(&mut sub, &code, list).await;
            if let Some((posix, start)) = timed
                && !matches!(r, Err(Unwind::Return(_)))
            {
                crate::timing::report(&mut sub, posix, start).await;
            }
            let last = sub.status;
            let status = r.unwrap_or_else(|u| u.status(last));
            let status = Box::pin(trap::exit_trap(&mut sub, status)).await;
            if sub.core.forked.get().is_some() {
                sub.core.forked.set(Some(Some(status)));
            }
            status
        })
    } else {
        let body = match timed {
            Some((posix, start)) => Body::Timed(list, posix, start),
            None => Body::List(list),
        };
        spawn_sub(sub, code.clone(), body)
    };
    // A bash subshell is a process: it runs on when the shell dies of a signal (D1903).
    let status = match crate::signals::or_signal(vp, crate::signals::Gives::Fatal, join).await {
        Ok(s) => s,
        Err(sig) => return Ok(128 + sig),
    };
    if vp.top {
        vp.sigs.child_ended(&vp.core);
    }
    notice_done_jobs(vp);
    Ok(status)
}

/// A non-interactive bash without `set -m` drops the background jobs that have finished
/// from its table each time it waits for a foreground child (a program, pipeline,
/// subshell or substitution): `jobs` no longer lists them and `%1` no longer names
/// one, while `wait PID` still answers their status.
pub(crate) fn notice_done_jobs(vp: &Vp) {
    if !vp.opts.interactive && !vp.opts.get(SetOpt::Monitor) {
        vp.jobs.borrow_mut().drop_done();
    }
}

async fn run_if(vp: &mut Vp, code: &Rc<Code>, c: &psh_syntax::IfCommand) -> R {
    for br in &c.branches {
        if run_condition(vp, code, br.cond).await? == 0 {
            return run_list(vp, code, br.body).await;
        }
    }
    match c.else_body {
        Some(e) => run_list(vp, code, e).await,
        None => Ok(0),
    }
}

/// The condition of `if`, `while` or `until`: errexit is suspended (D1281).
async fn run_condition(vp: &mut Vp, code: &Rc<Code>, list: ListId) -> R {
    let saved = vp.no_errexit;
    vp.no_errexit = true;
    let r = run_list(vp, code, list).await;
    vp.no_errexit = saved;
    r
}

async fn define_function(
    vp: &mut Vp,
    code: &Rc<Code>,
    cmd: &Command,
    f: &psh_syntax::FunctionDef,
) -> R {
    vp.line = code.line(cmd.span.start);
    let Some(name) = psh_syntax::literal_text(&code.ast, &f.name) else {
        vp.line = code.line(cmd.span.end.saturating_sub(1));
        vp.error(&format!(
            "`{}': not a valid identifier",
            code.ast.text(f.name.span)
        ))
        .await;
        return Ok(1);
    };
    if builtins::is_special(vp, name.as_bytes()) {
        vp.line = code.line(cmd.span.end.saturating_sub(1));
        vp.error(&format!("`{name}': is a special builtin")).await;
        return Err(Unwind::Exit(2));
    }
    if vp.readonly_funcs.contains(&name) {
        vp.error(&format!("{name}: readonly function")).await;
        return Ok(1);
    }
    // Its file, which its messages and `BASH_SOURCE` name: outside any function or
    // sourced file, the script's own, else bash's `environment` for `-c` and
    // `main` for a script read from stdin.
    let source = match (vp.calls.is_empty(), vp.opts.dash_c, vp.opts.stdin) {
        (true, true, _) => "environment".to_string(),
        (true, false, true) => "main".to_string(),
        _ => vp.msg_name(),
    };
    Rc::make_mut(&mut vp.funcs).insert(
        name,
        Rc::new(Func {
            code: code.clone(),
            body: f.body,
            // Definitions are rare: finding the command's id by address is fine.
            def: code
                .ast
                .cmd_ids()
                .find(|&id| std::ptr::eq(code.ast.cmd(id), cmd))
                .unwrap_or(f.body),
            source,
        }),
    );
    Ok(0)
}

/// What a loop does with an unwind from its body: `Some(r)` ends the loop with `r`.
pub(crate) fn loop_unwind(u: Unwind, status: i32) -> Option<R> {
    match u {
        Unwind::Break(n) if n > 1 => Some(Err(Unwind::Break(n - 1))),
        Unwind::Break(_) => Some(Ok(status)),
        Unwind::Continue(n) if n > 1 => Some(Err(Unwind::Continue(n - 1))),
        Unwind::Continue(_) => None,
        other => Some(Err(other)),
    }
}

async fn run_while(vp: &mut Vp, code: &Rc<Code>, w: &psh_syntax::WhileCommand) -> R {
    let mut status = 0;
    loop {
        safepoint(&vp.core.sched).await;
        let c = match run_condition(vp, code, w.cond).await {
            Ok(c) => c,
            // `continue` (or `break`) in the condition ends the loop, as in bash.
            Err(Unwind::Continue(1)) => return Ok(status),
            Err(u) => match loop_unwind(u, status) {
                Some(r) => return r,
                None => continue,
            },
        };
        if (c == 0) == w.until {
            return Ok(status);
        }
        match run_list(vp, code, w.body).await {
            Ok(s) => status = s,
            Err(u) => {
                if let Some(r) = loop_unwind(u, vp.status) {
                    return r;
                }
                status = vp.status;
            }
        }
    }
}

async fn run_for(vp: &mut Vp, code: &Rc<Code>, cmd: &Command, f: &psh_syntax::ForCommand) -> R {
    vp.line = code.line(cmd.span.start);
    let Some(name) = psh_syntax::literal_text(&code.ast, &f.var).filter(|n| is_name(n.as_bytes()))
    else {
        vp.error(&format!(
            "`{}': not a valid identifier",
            code.ast.text(f.var.span)
        ))
        .await;
        return Ok(1);
    };
    if let Some(words) = &f.words
        && let Some(range) = expand::lazy_seq(code, words)
        && let Some(prog) = crate::flat::compiled(code, cmd)
    {
        vp.loops += 1;
        let r = crate::flat::run_for_range(vp, code, &prog, &name, range).await;
        vp.loops -= 1;
        return r;
    }
    let items: Vec<Vec<u8>> = match &f.words {
        Some(words) => Box::pin(expand::expand_words(vp, code, words))
            .await?
            .out
            .into_iter()
            .map(|f| f.text)
            .collect(),
        None => vp.args.clone(),
    };
    vp.loops += 1;
    let r = match crate::flat::compiled(code, cmd) {
        Some(prog) => crate::flat::run_for(vp, code, &prog, &name, items).await,
        None => run_for_items(vp, code, &name, items, f.body, cmd).await,
    };
    vp.loops -= 1;
    r
}

/// What run_for_items does for each word before the assignment: the DEBUG trap (true:
/// skip the word) and set -x (for compiled loops, flat).
pub(crate) async fn for_hooks(vp: &mut Vp, code: &Rc<Code>, cmd: &Command) -> Result<bool, Unwind> {
    if vp.traps.live() && Box::pin(debug_trap(vp, code, cmd)).await? {
        return Ok(true);
    }
    if vp.opts.get(SetOpt::Xtrace) {
        builtins::set::xtrace(vp, &command_text(code, cmd)).await;
    }
    Ok(false)
}

async fn run_for_items(
    vp: &mut Vp,
    code: &Rc<Code>,
    name: &str,
    items: Vec<Vec<u8>>,
    body: ListId,
    cmd: &Command,
) -> R {
    let mut status = 0;
    for item in items {
        safepoint(&vp.core.sched).await;
        // The DEBUG trap and `set -x` see the loop header on every iteration.
        if vp.traps.live() && Box::pin(debug_trap(vp, code, cmd)).await? {
            continue;
        }
        if vp.opts.get(SetOpt::Xtrace) {
            builtins::set::xtrace(vp, &command_text(code, cmd)).await;
        }
        if vp.vars.get(name).is_some_and(|v| v.nameref) {
            // A nameref loop variable refers to each item in turn.
            vp.vars.entry(name).set(item);
        } else if let Err(msg) = vp.assign(name, item) {
            vp.error(&msg).await;
            return Ok(1);
        }
        match run_list(vp, code, body).await {
            Ok(s) => status = s,
            Err(u) => {
                if let Some(r) = loop_unwind(u, vp.status) {
                    return r;
                }
                status = vp.status;
            }
        }
    }
    Ok(status)
}

/// `select name [in words]; do body; done`, as bash runs it: the words as a numbered
/// menu and the prompt (`PS3`) on stderr, a line read into `REPLY`, the word of that
/// number (or nothing) in `name`, the body, and again until `break` or the end of
/// the input (status 1).
async fn run_select(vp: &mut Vp, code: &Rc<Code>, cmd: &Command, f: &psh_syntax::ForCommand) -> R {
    vp.line = code.line(cmd.span.start);
    let Some(name) = psh_syntax::literal_text(&code.ast, &f.var).filter(|n| is_name(n.as_bytes()))
    else {
        vp.error(&format!(
            "`{}': not a valid identifier",
            code.ast.text(f.var.span)
        ))
        .await;
        return Ok(1);
    };
    let items: Vec<Vec<u8>> = match &f.words {
        Some(words) => Box::pin(expand::expand_words(vp, code, words))
            .await?
            .out
            .into_iter()
            .map(|f| f.text)
            .collect(),
        None => vp.args.clone(),
    };
    if items.is_empty() {
        return Ok(0);
    }
    vp.loops += 1;
    let r = run_select_items(vp, code, &name, &items, f.body).await;
    vp.loops -= 1;
    r
}

async fn run_select_items(
    vp: &mut Vp,
    code: &Rc<Code>,
    name: &str,
    items: &[Vec<u8>],
    body: ListId,
) -> R {
    let mut menu = true;
    loop {
        safepoint(&vp.core.sched).await;
        let choice = loop {
            if menu {
                vp.error_raw(&select_menu(vp, items)).await;
            }
            let prompt = vp.vars.value("PS3").unwrap_or(b"#? ").to_vec();
            vp.error_raw(&prompt).await;
            if builtins::read::reply(vp).await? != 0 {
                // The input ended: bash ends the line of the prompt, on stdout.
                builtins::out(vp, "select", b"\n").await?;
                return Ok(1);
            }
            let reply = vp.vars.value("REPLY").unwrap_or_default();
            // An empty answer shows the menu again.
            if reply.is_empty() {
                menu = true;
                continue;
            }
            let number = std::str::from_utf8(reply)
                .ok()
                .and_then(|r| r.trim().parse::<usize>().ok());
            break match number {
                Some(n) if (1..=items.len()).contains(&n) => items[n - 1].clone(),
                _ => Vec::new(),
            };
        };
        if let Err(msg) = vp.assign(name, choice) {
            vp.error(&msg).await;
            return Ok(1);
        }
        if let Err(u) = run_list(vp, code, body).await
            && let Some(r) = loop_unwind(u, vp.status)
        {
            return r;
        }
        // As ksh: the menu is shown again only after an empty REPLY.
        menu = vp.vars.value("REPLY").is_none_or(<[u8]>::is_empty);
    }
}

/// `select`'s menu as bash lays it out (print_select_list): numbered words in as many
/// columns as fit in `COLUMNS` (80 without it), filled column by column; one column
/// when one row would hold them all.
fn select_menu(vp: &Vp, items: &[Vec<u8>]) -> Vec<u8> {
    let digits = |n: usize| n.to_string().len();
    let width = |item: &[u8]| match vp.utf8() {
        true => String::from_utf8_lossy(item).chars().count(),
        false => item.len(),
    };
    let columns = vp
        .vars
        .value("COLUMNS")
        .and_then(|c| std::str::from_utf8(c).ok()?.trim().parse::<usize>().ok())
        .filter(|c| *c > 0)
        .unwrap_or(80);
    let len = items.len();
    // The number, `) `, the word and two blanks.
    let widest = items.iter().map(|i| width(i)).max().unwrap_or(0) + digits(len) + 4;
    let cols = (columns / widest).max(1);
    let rows = len.div_ceil(cols);
    let cols = len.div_ceil(rows);
    let rows = if rows == 1 { cols } else { rows };
    let mut out = Vec::new();
    for row in 0..rows {
        let (mut at, mut pos) = (row, 0);
        loop {
            let number = if pos == 0 { digits(rows) } else { digits(len) };
            out.extend_from_slice(format!("{:>number$}) ", at + 1).as_bytes());
            out.extend_from_slice(&items[at]);
            let mut from = pos + number + 2 + width(&items[at]);
            at += rows;
            if at >= len {
                break;
            }
            // bash's indent: tabs to the next stop of eight while one fits.
            let to = pos + widest;
            while from < to {
                if to / 8 > from / 8 {
                    out.push(b'\t');
                    from += 8 - from % 8;
                } else {
                    out.push(b' ');
                    from += 1;
                }
            }
            pos += widest;
        }
        out.push(b'\n');
    }
    out
}

async fn run_arith_for(vp: &mut Vp, code: &Rc<Code>, f: &psh_syntax::ArithForCommand) -> R {
    arith_for_debug(vp, code, &f.init).await?;
    if arith_command(vp, code, &f.init, "((: ", true)
        .await?
        .is_none()
    {
        return Ok(1);
    }
    let mut status = 0;
    // `$LINENO` in the condition and step is the header's line on every round.
    let line = vp.line;
    loop {
        safepoint(&vp.core.sched).await;
        vp.line = line;
        arith_for_debug(vp, code, &f.cond).await?;
        vp.line = line;
        let cond = match crate::now::arith_word(vp, code, &f.cond) {
            Some(Ok(v)) if vp.arith_notes.is_empty() => Some(v),
            Some(Ok(v)) => {
                crate::arith::notes(vp).await;
                Some(v)
            }
            Some(Err(msg)) => arith_error(vp, msg, "((: ").await?,
            None => arith_command(vp, code, &f.cond, "((: ", true).await?,
        };
        match cond {
            None => return Ok(1),
            // An empty condition is true.
            Some(0)
                if !code
                    .ast
                    .bytes(f.cond.span)
                    .iter()
                    .all(u8::is_ascii_whitespace) =>
            {
                return Ok(status);
            }
            Some(_) => {}
        }
        match run_list(vp, code, f.body).await {
            Ok(s) => status = s,
            Err(u) => {
                if let Some(r) = loop_unwind(u, vp.status) {
                    return r;
                }
                status = vp.status;
            }
        }
        vp.line = line;
        arith_for_debug(vp, code, &f.step).await?;
        vp.line = line;
        let step = match crate::now::arith_word(vp, code, &f.step) {
            Some(Ok(v)) if vp.arith_notes.is_empty() => Some(v),
            Some(Ok(v)) => {
                crate::arith::notes(vp).await;
                Some(v)
            }
            Some(Err(msg)) => arith_error(vp, msg, "((: ").await?,
            None => arith_command(vp, code, &f.step, "((: ", true).await?,
        };
        if step.is_none() {
            return Ok(1);
        }
    }
}

/// A clause of `for ((…))` the way `run_arith_for` evaluates it, for compiled loops
/// (`flat`): the DEBUG trap, then the clause; an error gives `None`.
pub(crate) async fn arith_clause(
    vp: &mut Vp,
    code: &Rc<Code>,
    w: &psh_syntax::Word,
) -> Result<Option<i64>, Unwind> {
    let line = vp.line;
    arith_for_debug(vp, code, w).await?;
    vp.line = line;
    match crate::now::arith_word(vp, code, w) {
        Some(Ok(v)) => {
            if !vp.arith_notes.is_empty() {
                crate::arith::notes(vp).await;
            }
            Ok(Some(v))
        }
        Some(Err(msg)) => arith_error(vp, msg, "((: ").await,
        None => arith_command(vp, code, w, "((: ", true).await,
    }
}

/// Item `i` of a list, as `run_list` runs it (for compiled loops, `flat`).
pub(crate) fn run_item<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    id: ListId,
    i: usize,
) -> LocalBoxFuture<'a, R> {
    Box::pin(async move {
        let item = &code.ast.list(id).items[i];
        let p = &item.first;
        if item.background {
            background(vp, code, id, i).await
        } else if item.rest.is_empty() && p.stages.len() == 1 && !p.negated() && p.time.is_none() {
            let cmd = p.stages[0].cmd;
            if let Some(now) = crate::now::command(vp, code, cmd, true) {
                match now {
                    Now::Done(r) => r,
                    Now::Later(f) => f.await,
                }
            } else {
                run_command(vp, code, cmd).await
            }
        } else {
            andor(vp, code, item).await
        }
    })
}

/// Expands and evaluates an arithmetic word for a command (`((…))`, `for ((…))`):
/// errors print `PREFIX…` and give `None` (status 1), not an exit.
async fn arith_command(
    vp: &mut Vp,
    code: &Rc<Code>,
    w: &psh_syntax::Word,
    prefix: &str,
    clause: bool,
) -> Result<Option<i64>, Unwind> {
    let lit = crate::arith::literal(code, w);
    let expanded;
    let text: &[u8] = match &lit {
        Some(lit) => &lit.text,
        None => {
            expanded = Box::pin(expand::expand_single(vp, code, w, Ctx::Arith))
                .await?
                .0;
            &expanded
        }
    };
    if vp.opts.get(SetOpt::Xtrace) {
        // `(( x ))`: the text as written between the parentheses; a clause of
        // `for ((…))` without the blanks before it (bash keeps those after it), and
        // an empty one as `1`.
        let t: &[u8] = match clause {
            true if text.trim_ascii().is_empty() => b"1",
            true => text.trim_ascii_start(),
            false => text,
        };
        let mut line = b"(( ".to_vec();
        line.extend_from_slice(t);
        line.extend_from_slice(b" ))");
        builtins::set::xtrace(vp, &line).await;
    }
    let value = crate::arith::expanding!(vp, |vp| match &lit {
        Some(lit) => crate::arith::eval_literal(vp, lit),
        None => crate::arith::eval(vp, text),
    })?;
    crate::arith::notes(vp).await;
    match value {
        Ok(v) => Ok(Some(v)),
        Err(msg) => arith_error(vp, msg, prefix).await,
    }
}

pub(crate) async fn arith_error(
    vp: &mut Vp,
    msg: String,
    prefix: &str,
) -> Result<Option<i64>, Unwind> {
    if vp.arith_unbound {
        vp.error(&msg).await;
        return Err(Unwind::Exit(expand::expansion_exit_status(vp)));
    }
    crate::arith::notes(vp).await;
    let prefix =
        match msg.ends_with(": readonly variable") || msg.ends_with(": bad array subscript") {
            true => "",
            false => prefix,
        };
    vp.error(&format!("{prefix}{msg}")).await;
    Ok(None)
}

async fn run_case(vp: &mut Vp, code: &Rc<Code>, cmd: &Command, c: &psh_syntax::CaseCommand) -> R {
    vp.line = code.line(cmd.span.start);
    let (word, _) = Box::pin(expand::expand_single(vp, code, &c.word, Ctx::Word)).await?;
    if vp.opts.get(SetOpt::Xtrace) {
        let text = command_text(code, cmd);
        builtins::set::xtrace(vp, text.trim_ascii_end()).await;
    }
    let text = crate::pattern::unit_vec(&word, vp.utf8());
    let mut status = 0;
    let mut i = 0;
    let mut fall = false;
    while i < c.items.len() {
        let item = &c.items[i];
        let mut hit = fall;
        if !hit {
            for p in &item.patterns {
                let pat = Box::pin(expand::expand_pattern(vp, code, p)).await?;
                if crate::pattern::Pattern::with(
                    &pat,
                    vp.match_opts(vp.opts.shopt(Shopt::Nocasematch)),
                )
                .matches_units(&text)
                {
                    hit = true;
                    break;
                }
            }
        }
        fall = false;
        if hit {
            status = match item.body {
                Some(b) => run_list(vp, code, b).await?,
                None => 0,
            };
            match item.terminator {
                CaseTerminator::Break => return Ok(status),
                CaseTerminator::FallThrough => fall = true,
                CaseTerminator::Continue => {}
            }
        }
        i += 1;
    }
    Ok(status)
}

/// Calls a function: new positional parameters and a frame for its locals.
pub(crate) async fn call_function(
    vp: &mut Vp,
    f: Rc<Func>,
    argv: Vec<Vec<u8>>,
    assigns: Vec<(String, Vec<u8>)>,
) -> R {
    if vp.depth >= vp.core.max_depth {
        vp.error(&format!(
            "{}: maximum function nesting level exceeded ({})",
            String::from_utf8_lossy(&argv[0]),
            vp.core.max_depth
        ))
        .await;
        return Err(Unwind::Abort(1));
    }
    let argv0 = argv[0].clone();
    let mut args: Vec<Vec<u8>> = argv.into_iter().skip(1).collect();
    let call = crate::state::args_bytes(args.len(), &args)
        .saturating_add(size_of::<Frame>() + size_of::<crate::state::Call>())
        .saturating_add(crate::sched::heap(argv0.len()).saturating_mul(2))
        .saturating_add(crate::sched::heap(f.source.len()));
    let Some(args_held) = crate::sched::Lease::of(
        &vp.core.sched,
        crate::state::args_bytes(args.capacity(), &args).saturating_add(call),
    ) else {
        crate::sched::checkpoint(&vp.core.sched).await;
        return Err(Unwind::Abort(1));
    };
    args_held.set(args_held.bytes() - call);
    let args_held = std::mem::replace(&mut vp.args_held, args_held);
    std::mem::swap(&mut vp.args, &mut args);
    let loops = std::mem::take(&mut vp.loops);
    vp.depth += 1;
    // Assignments in front of a function call last for the call, like locals.
    let mut frame = Frame {
        bytes: call,
        ..Frame::default()
    };
    for (n, _) in &assigns {
        if !frame.saved.iter().any(|(s, _)| s == n) {
            frame.saved.push((n.clone(), vp.vars.get(n).cloned()));
            frame.temps.push(n.clone());
        }
    }
    vp.push_frame(frame);
    vp.calls.push(crate::state::Call {
        func: String::from_utf8_lossy(&argv0).into_owned(),
        source: f.source.clone(),
        line: vp.line,
        sourced: false,
        args: vp.args.clone(),
    });
    vp.cmd_name = Some(crate::state::CmdName::Function);
    for (n, v) in assigns {
        let var = vp.vars.entry(&n);
        var.set(v);
        var.exported = true;
        vp.assigned_dynamic(&n);
    }
    let traced = vp
        .traced_funcs
        .iter()
        .any(|n| n.as_bytes() == argv0.as_slice());
    let err_before = vp.traps.live() && vp.traps.action(TrapKey::Err).is_some();
    let hidden = trap::enter_function(vp, traced);
    // The DEBUG trap on entry and the RETURN trap see the line the function was
    // defined on as LINENO (bash).
    let def_line = f.code.line(f.code.ast.cmd(f.def).span.start);
    let entered = match vp.traps.action(TrapKey::Debug) {
        Some(a) if !a.is_empty() && !vp.in_debug_trap => {
            let line = vp.line;
            vp.line = def_line;
            let st = vp.status;
            vp.in_debug_trap = true;
            let r = trap::run_action_status(vp, TrapKey::Debug, &a, st).await;
            vp.in_debug_trap = false;
            vp.line = line;
            r.map(|_| ())
        }
        _ => Ok(()),
    };
    let mut r = match entered {
        Ok(()) => run_command(vp, &f.code, f.body).await,
        Err(u) => Err(u),
    };
    if vp.traps.live() {
        vp.line = def_line;
    }
    if let Some(t) = function_return(vp, &r, hidden)
        && let Err(u) = t.await
    {
        r = Err(u);
    }
    // `exit` leaves the call in place: the EXIT trap sees the function's FUNCNAME,
    // locals and positional parameters (bash does not unwind them).
    if matches!(r, Err(Unwind::Exit(_))) {
        return r;
    }
    vp.calls.pop();
    if let Some(frame) = vp.pop_frame() {
        if let Some(getopts) = frame.getopts {
            vp.getopts = getopts;
        }
        if let Some(set) = frame.options {
            let eof = vp.opts.get(SetOpt::Ignoreeof);
            vp.opts.restore_set_bits(set);
            crate::options::sync(vp);
            if vp.opts.get(SetOpt::Ignoreeof) != eof {
                builtins::set::ignoreeof_var(vp, !eof);
            }
        }
        for (n, old) in frame.saved.into_iter().rev() {
            match old {
                Some(v) => vp.vars.insert(&n, v),
                None => {
                    vp.vars.remove(&n);
                }
            }
        }
    }
    vp.depth -= 1;
    vp.loops = loops;
    vp.args = args;
    vp.args_held = args_held;
    let r = match r {
        Err(Unwind::Return(s)) => Ok(s),
        Err(Unwind::Break(_) | Unwind::Continue(_)) => Ok(vp.status),
        r => r,
    };
    if !err_before && matches!(r, Ok(s) if s != 0) && vp.traps.action(TrapKey::Err).is_some() {
        vp.err_trap_new = true;
    }
    r
}

/// The RETURN trap after a function body (it sees the function's status in `$?`), and
/// the traps the call hid come back (D1283).
fn function_return<'a>(
    vp: &'a mut Vp,
    r: &R,
    hidden: Option<trap::Hidden>,
) -> Option<LocalBoxFuture<'a, Result<(), Unwind>>> {
    if !vp.traps.live() && hidden.is_none() {
        return None;
    }
    if let Ok(s) = *r {
        vp.status = s;
    }
    Some(Box::pin(trap::leave_function(vp, hidden)))
}

/// Expands a simple command: `Done` when there is nothing to run (assignments and
/// redirections only, or an error), else the words and the assignments for the command.
/// The assignments of a simple command, after its words: assigned at once without a
/// command, else collected in `assigns`, their temporary values recorded in `temps`.
#[allow(clippy::too_many_arguments)]
async fn prefix_assigns(
    vp: &mut Vp,
    code: &Rc<Code>,
    s: &SimpleCommand,
    argv: &[Vec<u8>],
    assigns: &mut Vec<(String, Vec<u8>)>,
    temps: &mut Vec<(String, Option<crate::vars::Var>)>,
    subst_status: &mut Option<i32>,
) -> Result<(), Unwind> {
    for a in &s.assigns {
        let name = code.ast.text(a.name);
        let r = match (&a.index, &a.value) {
            (None, AssignValue::Array(lit)) if argv.is_empty() => {
                let (items, st, _held) =
                    Box::pin(expand::expand_array_items(vp, code, lit)).await?;
                *subst_status = st.or(*subst_status);
                if let Some(msg) = vp.drop_nameref(&vp.resolve(name)) {
                    vp.error(&msg).await;
                }
                if vp.opts.get(SetOpt::Xtrace) {
                    let quote = builtins::set::xtrace_word;
                    let line = compound_trace(name.as_bytes(), a.append, &items, quote);
                    builtins::set::xtrace(vp, &line).await;
                }
                vp.assign_array(name, items, a.append)
            }
            (None, value) => {
                let (v, st) = match value {
                    AssignValue::Scalar(w) => Box::pin(expand::assign_value(vp, code, w)).await?,
                    AssignValue::Array(lit) => {
                        let (items, st) = Box::pin(expand::expand_array_lit(vp, code, lit)).await?;
                        (compound_text(&items), st)
                    }
                };
                *subst_status = st.or(*subst_status);
                if argv.is_empty() {
                    if vp.opts.get(SetOpt::Xtrace) {
                        let op: &[u8] = if a.append { b"+=" } else { b"=" };
                        let line = builtins::set::xtrace_assign(name.as_bytes(), op, &v);
                        builtins::set::xtrace(vp, &line).await;
                    }
                    // An arithmetic error assigning to an integer variable ends the
                    // shell (bash jumps to the top level, which exits a script).
                    let integer = {
                        let target = vp.resolve(name);
                        vp.vars.get(&target).is_some_and(|v| v.integer && !v.readonly)
                    };
                    // Assigned at once: later assignments see earlier ones (`a=1 b=$a`).
                    let r = vp.assign_with(name, v, a.append);
                    if integer && let Err(msg) = &r {
                        crate::arith::notes(vp).await;
                        vp.error(msg).await;
                        return Err(Unwind::Exit(1));
                    }
                    if r.is_ok() && name == "BASH_XTRACEFD" {
                        builtins::set::check_xtracefd(vp).await;
                    }
                    r
                } else {
                    // The value with the variable's attributes (`-i` adds on `+=`); it
                    // is set for the command's duration only.
                    let target = vp.resolve(name).into_owned();
                    if vp.vars.get(&target).is_some_and(|v| v.readonly) {
                        vp.error(&format!("{target}: readonly variable")).await;
                        if vp.opts.get(SetOpt::Posix) {
                            if builtins::is_special(vp, &argv[0]) {
                                return Err(Unwind::Exit(1));
                            }
                            return Err(Unwind::Abort(1));
                        }
                        continue;
                    }
                    vp.prepare_value_unchecked(&target, v, a.append).map(|v| {
                        temps.push((target.clone(), vp.vars.get(&target).cloned()));
                        vp.vars.entry(&target).set(v.clone());
                        assigns.push((target, v));
                    })
                }
            }
            (Some(idx), _) if !argv.is_empty() => {
                vp.error(&format!(
                    "`{name}[{}]': not a valid identifier",
                    code.ast.text(idx.span)
                ))
                .await;
                continue;
            }
            (Some(idx), AssignValue::Scalar(_)) if idx.span.start == idx.span.end => {
                Err(format!("{name}[]: bad array subscript"))
            }
            (Some(idx), AssignValue::Scalar(w)) => {
                let ctx = expand::subscript_ctx(vp, name);
                let (sub, st1) = Box::pin(expand::expand_single(vp, code, idx, ctx)).await?;
                if ctx == Ctx::Word && sub.is_empty() {
                    let msg = format!("{name}[{}]: bad array subscript", code.ast.text(idx.span));
                    vp.error(&msg).await;
                    return Err(Unwind::Abort(1));
                }
                let (v, st2) = Box::pin(expand::assign_value(vp, code, w)).await?;
                *subst_status = st2.or(st1).or(*subst_status);
                if argv.is_empty() && vp.opts.get(SetOpt::Xtrace) {
                    let op: &[u8] = if a.append { b"+=" } else { b"=" };
                    let lhs = code
                        .ast
                        .text(psh_syntax::Span::new(a.name.start, idx.span.end + 1));
                    let line = builtins::set::xtrace_assign(lhs.as_bytes(), op, &v);
                    builtins::set::xtrace(vp, &line).await;
                }
                crate::arith::expanding!(vp, |vp| vp.assign_elem(name, &sub, v.clone(), a.append))?
            }
            (Some(idx), AssignValue::Array(_)) => Err(format!(
                "{name}[{}]: cannot assign list to array member",
                code.ast.text(idx.span)
            )),
        };
        crate::arith::notes(vp).await;
        if let Err(msg) = r {
            vp.error(&msg).await;
            if std::mem::take(&mut vp.sub_fatal) {
                return Err(vp.subscript_unwind());
            }
            if (vp.opts.get(SetOpt::Posix) || vp.opts.get(SetOpt::Errexit))
                && argv.first().is_none_or(|n| builtins::is_special(vp, n))
            {
                return Err(Unwind::Exit(1));
            }
            return Err(Unwind::Abort(1));
        }
    }
    Ok(())
}

fn compound_trace(
    name: &[u8],
    append: bool,
    items: &[crate::arrays::ArrayItem],
    quote: impl Fn(&[u8]) -> Vec<u8>,
) -> Vec<u8> {
    let mut line = name.to_vec();
    line.extend_from_slice(if append { b"+=(" } else { b"=(" });
    for (n, item) in items.iter().enumerate() {
        if n > 0 {
            line.push(b' ');
        }
        if let Some(k) = &item.key {
            line.push(b'[');
            line.extend_from_slice(&quote(k));
            line.extend_from_slice(if item.append { b"]+=" } else { b"]=" });
        }
        line.extend_from_slice(&quote(&item.value));
    }
    line.push(b')');
    line
}

fn compound_text(items: &[crate::arrays::ArrayItem]) -> Vec<u8> {
    let mut out = vec![b'('];
    for (n, item) in items.iter().enumerate() {
        if n > 0 {
            out.push(b' ');
        }
        if let Some(k) = &item.key {
            out.push(b'[');
            out.extend_from_slice(k);
            out.extend_from_slice(if item.append { b"]+=" } else { b"]=" });
        }
        out.extend_from_slice(&item.value);
    }
    out.push(b')');
    out
}

pub(crate) fn simple_line(code: &Code, cmd: &Command, s: &SimpleCommand) -> u32 {
    // Bash stamps a simple command with its line number when it reduces the first
    // element, which is once the next token has been read: the line where the second
    // element's first token ends (`nosuch 'a<newline>b'` is line 2, while
    // `echo $LINENO 'a<newline>b'` is line 1).
    // A redirection's first token is its operator.
    let mut elems: Vec<(psh_syntax::Span, bool)> = s
        .assigns
        .iter()
        .map(|a| (a.span, false))
        .chain(s.words.iter().map(|w| (w.span, false)))
        .chain(cmd.redirects.iter().map(|r| (r.span, true)))
        .collect();
    elems.sort_by_key(|(sp, _)| sp.start);
    // A token ends after the line continuations that follow it, which reading it
    // consumed (`recho $(echo a)\<newline>   foo` is line 2).
    let end_line = |end: u32| {
        let src = code.ast.source_bytes();
        let mut e = end as usize;
        while src.get(e..e + 2) == Some(b"\\\n") {
            e += 2;
        }
        // The span may hold them already.
        let held = e >= 2 && src.get(e - 2..e) == Some(b"\\\n");
        match e > end as usize || held {
            true => code.line(e as u32),
            false => code.line(end - 1),
        }
    };
    match (elems.first(), elems.get(1)) {
        (_, Some((sp, true))) => code.line(sp.start),
        (_, Some((sp, false))) if sp.end > sp.start => end_line(sp.end),
        (Some((sp, _)), _) if sp.end > sp.start => code.line(sp.end - 1),
        _ => code.line(cmd.span.start),
    }
}

/// `set -k`: every argument shaped like an assignment (`name=value`, the name
/// unquoted) is an assignment in the command's environment, not an argument. None when
/// no argument is one.
fn keyword_assigns(code: &Code, s: &SimpleCommand) -> Option<SimpleCommand> {
    let assign = |w: &psh_syntax::Word| {
        let first = w.parts.first()?;
        if !matches!(first.kind, psh_syntax::Part::Lit) {
            return None;
        }
        let text = code.ast.text(first.span);
        let eq = text.find('=')?;
        let (name, append) = match text[..eq].strip_suffix('+') {
            Some(n) => (n, true),
            None => (&text[..eq], false),
        };
        if !is_name(name.as_bytes()) {
            return None;
        }
        let at = first.span.start;
        let value_start = at + eq as u32 + 1;
        let mut parts = w.parts.clone();
        if value_start == first.span.end {
            parts.remove(0);
        } else {
            parts[0].span = psh_syntax::Span::new(value_start, first.span.end);
        }
        Some(psh_syntax::Assign {
            span: w.span,
            name: psh_syntax::Span::new(at, at + name.len() as u32),
            index: None,
            append,
            value: AssignValue::Scalar(psh_syntax::Word {
                span: psh_syntax::Span::new(value_start, w.span.end),
                parts,
            }),
        })
    };
    let (head, rest) = s.words.split_first()?;
    if !rest.iter().any(|w| assign(w).is_some()) {
        return None;
    }
    let mut out = SimpleCommand {
        assigns: s.assigns.clone(),
        words: vec![head.clone()],
    };
    for w in rest {
        match assign(w) {
            Some(a) => out.assigns.push(a),
            None => out.words.push(w.clone()),
        }
    }
    Some(out)
}

async fn prepare_simple(
    vp: &mut Vp,
    code: &Rc<Code>,
    cmd: &Command,
    s: &SimpleCommand,
) -> Result<Prepared, Unwind> {
    vp.line = simple_line(code, cmd, s);
    let keyword;
    let s = if vp.opts.get(SetOpt::Keyword)
        && let Some(k) = keyword_assigns(code, s)
    {
        keyword = k;
        &keyword
    } else {
        s
    };
    let via = if vp.opts.get(SetOpt::Posix) {
        s.words
            .iter()
            .take_while(|w| {
                psh_syntax::literal_text(&code.ast, w).as_deref() == Some("command")
                    && !vp.funcs.contains_key("command")
            })
            .count()
            .min(s.words.len().saturating_sub(1))
    } else {
        0
    };
    let decl = s
        .words
        .get(via)
        .filter(|w| matches!(w.parts.as_slice(), [p] if matches!(p.kind, psh_syntax::Part::Lit)))
        .and_then(|w| psh_syntax::literal_text(&code.ast, w))
        // A function of that name shadows the builtin.
        .filter(|t| !vp.funcs.contains_key(t.as_str()))
        .filter(|t| !vp.disabled.iter().any(|d| d.as_slice() == t.as_bytes()))
        .and_then(|t| builtins::declare::Which::from_name(t.as_bytes()));
    let mut decl_args = None;
    let (argv, mut subst_status, held) = if decl.is_some() {
        let (name, args, st) =
            Box::pin(expand::expand_decl_args(vp, code, &s.words[via..])).await?;
        decl_args = Some(args);
        (vec![name], st, crate::sched::Lease::new(&vp.core.sched))
    } else {
        let fields = Box::pin(expand::expand_words(vp, code, &s.words)).await?;
        let st = fields.subst_status;
        let (argv, held) = fields.texts();
        (argv, st, held)
    };

    // Assignments, expanded after the words.
    let mut assigns: Vec<(String, Vec<u8>)> = Vec::with_capacity(s.assigns.len());
    // In front of a command, each value is visible to the later ones while they expand
    // (`A=1 B=$A cmd`, bash); the old values come back before the command runs.
    let mut temps: Vec<(String, Option<crate::vars::Var>)> = Vec::new();
    let r = Box::pin(prefix_assigns(
        vp,
        code,
        s,
        &argv,
        &mut assigns,
        &mut temps,
        &mut subst_status,
    ))
    .await;
    for (name, old) in temps.into_iter().rev() {
        match old {
            Some(v) => vp.vars.insert(&name, v),
            None => {
                vp.vars.remove(&name);
            }
        }
    }
    r?;
    // `set -a`: what the command assigned is exported (D1280).
    if argv.is_empty() && vp.opts.get(SetOpt::Allexport) {
        for a in &s.assigns {
            let name = vp.resolve(code.ast.text(a.name)).into_owned();
            let var = vp.vars.entry(&name);
            var.exported |= !var.is_array();
        }
    }

    // `$_` becomes the last word once the command completes (an assignment-only
    // command clears it); `run_command_with` applies it.
    let last = match (&decl_args, argv.len()) {
        (Some(args), _) => match args.last() {
            Some(builtins::declare::DeclArg::Word(w)) => w.clone(),
            Some(builtins::declare::DeclArg::Assign { name, value, .. }) => {
                let mut v = name.clone();
                v.push(b'=');
                v.extend_from_slice(value);
                v
            }
            Some(builtins::declare::DeclArg::Array { name, .. }) => name.clone(),
            None => argv[0].clone(),
        },
        (None, 0) => Vec::new(),
        (None, _) => argv[argv.len() - 1].clone(),
    };
    vp.last_held.set(
        vp.last_held
            .bytes()
            .saturating_add(size_of::<Vec<u8>>() + crate::sched::heap(last.capacity())),
    );
    vp.last_args.push(last);
    if argv.is_empty() {
        let status = subst_status.unwrap_or(0);
        if cmd.redirects.is_empty() {
            return Ok(Prepared::Done(status));
        }
        let saved = vp.fds.clone();
        let ok = Box::pin(apply_redirects(vp, code, &cmd.redirects)).await;
        restore_fds(vp, saved);
        return Ok(Prepared::Done(if ok? { status } else { 1 }));
    }
    if let (Some(which), Some(args)) = (decl, decl_args) {
        return Ok(Prepared::Decl(which, args, assigns, via > 0));
    }
    Ok(Prepared::Run(argv, assigns, held))
}

enum Prepared {
    Done(i32),
    Run(Vec<Vec<u8>>, Vec<(String, Vec<u8>)>, crate::sched::Lease),
    /// A declaration builtin with its arguments (D1262).
    Decl(
        builtins::declare::Which,
        Vec<builtins::declare::DeclArg>,
        Vec<(String, Vec<u8>)>,
        bool,
    ),
}

fn run_simple<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    cmd: &'a Command,
    s: &'a SimpleCommand,
) -> LocalBoxFuture<'a, R> {
    let sched = vp.core.sched.clone();
    held(&sched, move |lease| async move {
        let _lease = lease;
        // Only the stage's own command is the vproc's last act, not what it runs or a
        // trap that runs before it (D1902).
        let tail = vp.exec_tail == Some(std::ptr::from_ref(cmd) as usize);
        if tail {
            vp.exec_tail = None;
        }
        vp.line = simple_line(code, cmd, s);
        let prepared = Box::pin(prepare_simple(vp, code, cmd, s)).await;
        if prepared.is_err() && vp.own_simple == Some(std::ptr::from_ref(cmd) as usize) {
            trap::arm_inherited_exit(vp);
        }
        let (argv, assigns, _held) = match prepared? {
            Prepared::Done(status) => return Ok(status),
            Prepared::Run(argv, assigns, held) => {
                if vp.opts.get(SetOpt::Xtrace) {
                    Box::pin(xtrace_command(vp, &assigns, &argv)).await;
                }
                (argv, assigns, held)
            }
            Prepared::Decl(which, args, assigns, via) => {
                if vp.opts.get(SetOpt::Xtrace) {
                    let mut words = vec![code.ast.text(s.words[0].span).as_bytes().to_vec()];
                    for a in &args {
                        match a {
                            builtins::declare::DeclArg::Word(w) => words.push(w.clone()),
                            builtins::declare::DeclArg::Assign {
                                name,
                                index,
                                append,
                                value,
                            } => {
                                let mut word = name.clone();
                                if let Some(i) = index {
                                    word.push(b'[');
                                    word.extend_from_slice(i);
                                    word.push(b']');
                                }
                                word.extend_from_slice(if *append { b"+=" } else { b"=" });
                                word.extend_from_slice(value);
                                words.push(word);
                            }
                            builtins::declare::DeclArg::Array {
                                name,
                                append,
                                items,
                            } => {
                                let utf8 = vp.utf8();
                                let quote = |v: &[u8]| expand::quote(v, utf8);
                                let line = compound_trace(name, *append, items, quote);
                                builtins::set::xtrace(vp, &line).await;
                                words.push(name.clone());
                            }
                        }
                    }
                    Box::pin(xtrace_command(vp, &assigns, &words)).await;
                }
                // Assignments in front of a declaration builtin last for it only.
                let old: Vec<_> = assigns
                    .iter()
                    .map(|(n, _)| (n.clone(), vp.vars.get(n).cloned()))
                    .collect();
                // `v=x export v`: bash exports the temporary binding and copies it to the
                // shell's own variable, so it outlives the command.
                // So does any declaration that makes it exported or readonly
                // (`v=x readonly v=y`, `v=x declare -r v`).
                let attr = matches!(which.name(), "export" | "readonly")
                    || args.iter().any(|a| {
                        matches!(a, builtins::declare::DeclArg::Word(w)
                            if w.first() == Some(&b'-')
                                && w[1..].iter().any(|c| matches!(c, b'x' | b'r')))
                    });
                let promoted: Vec<String> = if attr {
                    args.iter()
                        .filter_map(|a| {
                            let w = match a {
                                builtins::declare::DeclArg::Word(w) => w,
                                builtins::declare::DeclArg::Assign {
                                    name, index: None, ..
                                } => name,
                                _ => return None,
                            };
                            old.iter().find(|(n, _)| n.as_bytes() == w.as_slice())
                        })
                        .map(|(n, _)| n.clone())
                        .collect()
                } else {
                    Vec::new()
                };
                for (n, v) in assigns {
                    vp.set_var(&n, v);
                    vp.vars.entry(&n).exported = true;
                }
                vp.decl_temps = old
                    .iter()
                    .map(|(n, v)| (n.clone(), v.clone(), false))
                    .collect();
                let saved = vp.fds.clone();
                vp.bad_assign = false;
                let r = if cmd.redirects.is_empty()
                    || Box::pin(apply_redirects(vp, code, &cmd.redirects)).await?
                {
                    if vp.stage_gate.is_some() {
                        Box::pin(pass_gate(vp)).await;
                    }
                    Box::pin(builtins::declare::run(vp, which, args)).await
                } else if !via && builtins::is_special(vp, which.name().as_bytes()) {
                    restore_fds(vp, saved.clone());
                    Err(Unwind::Exit(1))
                } else {
                    Ok(1)
                };
                let special = !via && builtins::is_special(vp, which.name().as_bytes());
                let bad = vp.bad_assign;
                let r = if via {
                    vp.bad_assign = false;
                    r
                } else {
                    builtins::special_outcome(vp, which.name().as_bytes(), r)
                };
                restore_fds(vp, saved);
                let localized: Vec<String> = std::mem::take(&mut vp.decl_temps)
                    .into_iter()
                    .filter_map(|(n, _, local)| local.then_some(n))
                    .collect();
                for (n, v) in old {
                    match v {
                        _ if special || promoted.contains(&n) || localized.contains(&n) => {}
                        Some(v) => vp.vars.insert(&n, v),
                        None => {
                            vp.vars.remove(&n);
                        }
                    }
                }
                return match r {
                    Ok(1) if tail && bad => Ok(builtins::declare::EX_BADASSIGN & 0xff),
                    r => r,
                };
            }
        };
        if vp.top && vp.job.is_none() && vp.opts.get(SetOpt::Monitor) {
            vp.fg_text = Some(String::from_utf8_lossy(&command_text(code, cmd)).into_owned());
        }
        if cmd.redirects.is_empty() {
            if vp.stage_gate.is_some() {
                Box::pin(pass_gate(vp)).await;
            }
            vp.exec_now = tail;
            return run_argv(vp, argv, assigns).await;
        }

        let name = String::from_utf8_lossy(&argv[0]).into_owned();
        // The `exec` builtin keeps its redirections, with or without a command.
        if name == "exec"
            && (argv.len() == 1
                || builtins::is_special(vp, b"exec")
                || !vp.funcs.contains_key("exec"))
        {
            let ok = Box::pin(apply_redirects(vp, code, &cmd.redirects)).await;
            if vp.stage_gate.is_some() {
                Box::pin(pass_gate(vp)).await;
            }
            // Nothing is restored, so nothing to apply again.
            vp.var_fds.clear();
            return match ok? {
                true if argv.len() == 1 => Ok(0),
                true => run_argv(vp, argv, assigns).await,
                false if builtins::is_special(vp, b"exec") => Err(Unwind::Exit(1)),
                false => Ok(1),
            };
        }

        let saved = vp.fds.clone();
        // Bash performs an external command's redirections in the child it forks, so
        // what expanding them sets (`$((n++))` in a here-document, `${x:=f}`, `{fd}>`)
        // does not reach the shell.
        let forks = forks_for(vp, &argv);
        let vars = forks.then(|| vp.vars.clone());
        let applied = Box::pin(apply_redirects(vp, code, &cmd.redirects)).await;
        if let Some(vars) = vars {
            vp.vars = vars;
            vp.var_fds.clear();
        }
        match applied {
            Ok(true) => {}
            Ok(false) => {
                restore_fds(vp, saved);
                if builtins::is_special(vp, &argv[0]) {
                    return Err(Unwind::Exit(1));
                }
                return Ok(1);
            }
            // An expansion error there ends only that child (`cat <<< ${x?}` is 127).
            Err(Unwind::Abort(status) | Unwind::Exit(status)) if forks => {
                restore_fds(vp, saved);
                return Ok(status);
            }
            Err(u) => {
                restore_fds(vp, saved);
                return Err(u);
            }
        }
        if vp.stage_gate.is_some() {
            Box::pin(pass_gate(vp)).await;
        }
        if tail {
            // The vproc ends with this command: nothing to restore, and the saved
            // table must not keep the external's pipe ends open.
            drop(saved);
            vp.exec_now = true;
            return run_argv(vp, argv, assigns).await;
        }
        let r = run_argv(vp, argv, assigns).await;
        restore_fds(vp, saved);
        r
    })
}

/// Whether bash forks to run `argv`: it is neither a function nor a builtin, also
/// behind `command` (`command cat`), and including a name that is not found.
fn forks_for(vp: &Vp, argv: &[Vec<u8>]) -> bool {
    let mut i = 0;
    while argv.get(i).is_some_and(|a| a == b"command")
        && !vp.funcs.contains_key("command")
        && builtins::get(vp, b"command").is_some()
    {
        i += 1;
        while argv.get(i).is_some_and(|a| a == b"-p" || a == b"--") {
            i += 1;
        }
        if argv.get(i).is_some_and(|a| a.starts_with(b"-")) {
            return false;
        }
    }
    let Some(name) = argv.get(i) else {
        return false;
    };
    if i == 0 && name.starts_with(b"%") {
        return false;
    }
    let function = i == 0
        && std::str::from_utf8(name)
            .ok()
            .is_some_and(|n| vp.funcs.contains_key(n));
    !function && !builtins::is_special(vp, name) && builtins::get(vp, name).is_none()
}

/// Runs an expanded command: a builtin or an external.
fn run_argv(
    vp: &mut Vp,
    argv: Vec<Vec<u8>>,
    assigns: Vec<(String, Vec<u8>)>,
) -> LocalBoxFuture<'_, R> {
    // A command word that starts with `%` is a job: bash resumes it with `fg`, or
    // `bg` when run with `&`, ahead of functions and the PATH.
    let bg = std::mem::take(&mut vp.bg_simple);
    let stage = std::mem::take(&mut vp.stage_simple);
    if argv[0].starts_with(b"%") && !stage {
        vp.fork_job = false;
        let resume = if bg {
            "bg"
        } else {
            "fg"
        };
        let mut argv = argv;
        argv.insert(0, resume.as_bytes().to_vec());
        vp.exec_now = false;
        let sched = vp.core.sched.clone();
        return held(&sched, move |lease| async move {
            lease.set(lease.bytes() + crate::state::args_bytes(argv.capacity(), &argv));
            run_builtin(vp, argv, assigns).await
        });
    }
    if std::mem::take(&mut vp.fork_job) {
        return Box::pin(run_job_argv(vp, argv, assigns));
    }
    let name = &argv[0];
    if builtins::is_special(vp, name) {
        vp.exec_now = false;
        let sched = vp.core.sched.clone();
        return held(&sched, move |lease| async move {
            lease.set(lease.bytes() + crate::state::args_bytes(argv.capacity(), &argv));
            run_builtin(vp, argv, assigns).await
        });
    }
    // Functions come first, even before special builtins (bash outside POSIX mode).
    if let Some(f) = std::str::from_utf8(name)
        .ok()
        .and_then(|n| vp.funcs.get(n))
        .cloned()
    {
        vp.exec_now = false;
        let sched = vp.core.sched.clone();
        return held(&sched, move |lease| async move {
            let _lease = lease;
            call_function(vp, f, argv, assigns).await
        });
    }
    if builtins::get(vp, name).is_some() {
        vp.exec_now = false;
        let sched = vp.core.sched.clone();
        return held(&sched, move |lease| async move {
            lease.set(lease.bytes() + crate::state::args_bytes(argv.capacity(), &argv));
            run_builtin(vp, argv, assigns).await
        });
    }
    // Utilities after builtins, before PATH (D1080). They run in-process: never as the
    // shell's exec tail.
    Box::pin(async move {
        let _held = crate::sched::Lease::new(&vp.core.sched);
        _held.set(crate::state::args_bytes(argv.capacity(), &argv));
        match crate::util::lookup(vp, &argv[0]).await {
            Some(e) if !reads_own_process(vp, &argv).await => {
                vp.exec_now = false;
                // Bash forks for it: while the child starts, the pipe's reader takes
                // what earlier commands wrote and may exit, so the utility's first
                // write meets the closed pipe (`{ echo 1; cat f; echo 3; cat f; } |
                // head -3` is 141). After it, the shell waits for its exit while the
                // reader takes what it wrote.
                hand_off_stdout(vp);
                let r = crate::util::run(vp, e, argv, assigns).await;
                hand_off_stdout(vp);
                // bash waited for its child: the finished jobs leave the table.
                notice_done_jobs(vp);
                r
            }
            _ => run_external(vp, argv, assigns).await,
        }
    })
}

/// See [`crate::pipe::PipeWriter::hand_off`].
fn hand_off_stdout(vp: &Vp) {
    if let Some(out) = vp.fd(1)
        && let FdObj::PipeWrite(w) = &*out
    {
        w.hand_off();
    }
}

async fn reads_own_process(vp: &Vp, argv: &[Vec<u8>]) -> bool {
    argv[1..]
        .iter()
        .any(|a| a.starts_with(b"/proc/self/") || a.starts_with(b"/proc/thread-self/"))
        && crate::builtins::hash::search(vp, &argv[0], None)
            .await
            .is_some()
}

pub(crate) async fn run_builtin(
    vp: &mut Vp,
    argv: Vec<Vec<u8>>,
    assigns: Vec<(String, Vec<u8>)>,
) -> R {
    let name = argv[0].clone();
    if let Some(b) = builtins::get(vp, &name) {
        // Assignments in front of a builtin, special or not (bash outside POSIX mode),
        // last for the builtin only and are exported to what it runs (`x=1 eval cmd`).
        let mut saved: Vec<(String, Option<crate::state::Var>)> = assigns
            .iter()
            .map(|(n, _)| (n.clone(), vp.vars.get(n).cloned()))
            .collect();
        let scoped = !saved.is_empty()
            && matches!(
                name.as_slice(),
                b"eval" | b"source" | b"." | b"unset" | b"mapfile" | b"readarray"
            );
        if scoped {
            let temps = saved.iter().map(|(n, _)| n.clone()).collect();
            vp.push_frame(Frame {
                builtin: true,
                saved: std::mem::take(&mut saved),
                temps,
                ..Frame::default()
            });
        }
        for (n, v) in assigns {
            let var = vp.vars.entry(&n);
            var.set(v);
            var.exported = true;
            vp.assigned_dynamic(&n);
        }
        vp.bad_assign = false;
        vp.decl_temps.clear();
        let r = builtins::call(vp, b, &argv).await;
        if scoped && let Some(frame) = vp.pop_frame() {
            saved = frame.saved;
        }
        let keep = builtins::is_special(vp, &name);
        for (n, old) in saved {
            match old {
                _ if keep => {}
                Some(var) => vp.vars.insert(&n, var),
                None => {
                    vp.vars.remove(&n);
                }
            }
        }
        return builtins::special_outcome(vp, &name, r);
    }
    Ok(0)
}

pub(crate) async fn run_external(
    vp: &mut Vp,
    argv: Vec<Vec<u8>>,
    assigns: Vec<(String, Vec<u8>)>,
) -> R {
    run_external_with(vp, argv, assigns, ExtOpts::default()).await
}

/// How `exec` and `command` change running an external.
#[derive(Default)]
pub(crate) struct ExtOpts {
    /// `argv[0]` for the program instead of the name (`exec -a`).
    pub arg0: Option<Vec<u8>>,
    /// Only the assignments in front of the command as environment (`exec -c`).
    pub clear_env: bool,
    /// Search this instead of `PATH` (`command -p`).
    pub path: Option<Vec<u8>>,
    /// `exec`: the child does not get `_` set to its path; a shell psh runs keeps the
    /// caller's `$$`.
    pub exec: bool,
    /// `bash`/`sh` run in psh: a virtual process instead of a program (D1411).
    pub shell: bool,
    pub process: bool,
    pub cleared: bool,
    pub real: bool,
}

/// Starts an external command and waits for it, pumping its pipes to engine objects.
pub(crate) async fn run_external_with(
    vp: &mut Vp,
    mut argv: Vec<Vec<u8>>,
    assigns: Vec<(String, Vec<u8>)>,
    opts: ExtOpts,
) -> R {
    if argv.is_empty() {
        return Ok(0);
    }
    let name = argv[0].clone();
    let mut shown = String::from_utf8_lossy(&name).into_owned();
    if vp.opts.restricted && !opts.shell && name.contains(&b'/') {
        vp.error(&format!(
            "{shown}: restricted: cannot specify `/' in command names"
        ))
        .await;
        return Ok(1);
    }
    let program = if opts.shell || name.contains(&b'/') {
        name.clone()
    } else {
        // `PATH=… cmd`: the command is looked up in that PATH, past the hash table and
        // without remembering what it finds (bash).
        let temp_path = assigns.iter().find(|(n, _)| n == "PATH").map(|(_, v)| v);
        let found = match temp_path {
            Some(p) if opts.path.is_none() => builtins::hash::search(vp, &name, Some(p)).await,
            _ => builtins::hash::find(vp, &name, opts.path.as_deref(), true).await,
        };
        match found {
            Some(p) => p,
            None => {
                vp.host().not_found(&name);
                if builtins::set::needs_ansi(&name, vp.utf8()) {
                    shown = String::from_utf8_lossy(&builtins::set::ansi_c_quote(&name, vp.utf8()))
                        .into_owned();
                }
                vp.error(&format!("{shown}: command not found")).await;
                return Ok(127);
            }
        }
    };
    // A sandbox's /bin/echo or /usr/bin/printf: the builtin stands in for the program.
    if !opts.shell
        && !opts.exec
        && let Some(base) = crate::util::sandbox_program(vp, &name).await
        && builtins::hash::PROGRAM_BUILTINS.contains(&base)
        && let Some(b) = builtins::get(vp, base)
    {
        argv[0] = base.to_vec();
        return builtins::call(vp, b, &argv).await;
    }
    let program = match opts.exec && !opts.shell {
        true => vp.abs_path(program.strip_prefix(b"./").unwrap_or(&program)),
        false => program,
    };
    if let Some(a) = opts.arg0 {
        argv[0] = a;
    }
    let env = if opts.clear_env {
        let mut env: Vec<(Vec<u8>, Vec<u8>)> = assigns
            .iter()
            .map(|(n, v)| (n.as_bytes().to_vec(), v.clone()))
            .collect();
        env.sort();
        env
    } else {
        // A child gets `_` as the path of what it runs, as bash passes it (not
        // through `exec`).
        let mut extra = assigns.clone();
        if !opts.exec && !opts.cleared {
            extra.retain(|(n, _)| n != "_");
            extra.push(("_".to_string(), program.clone()));
        }
        vp.env(&extra)
    };
    // `trap '' SIG` passes on to children (D1284); background jobs also ignore INT and
    // QUIT, as bash's do without job control, and substitutions what `subst_ignores` says.
    let monitor = vp.opts.get(SetOpt::Monitor);
    let sig_ignore: Vec<i32> = (1..64)
        .filter(|&sig| {
            vp.signal_trap_ignored(sig)
                || vp.ignores & (1u64 << sig) != 0
                || (vp.job.is_some()
                    && vp.job_own
                    // bash's job forks again for a function's own programs.
                    && !vp.in_function()
                    && !monitor
                    && (sig == crate::host::SIGINT || sig == crate::host::SIGQUIT))
        })
        .collect();
    let forked = vp.core.forked.get().is_some();
    let stop_text = (vp.top
        && vp.job.is_none()
        && !forked
        && matches!(vp.sigs, crate::state::Sigs::Shell)
        && vp.opts.get(SetOpt::Monitor))
    .then(|| {
        if let Some(text) = vp.fg_text.take() {
            return text;
        }
        argv.iter()
            .map(|a| {
                let plain = !a.is_empty()
                    && a.iter()
                        .all(|&b| b.is_ascii_alphanumeric() || b"%+,-./:=@_".contains(&b));
                match plain {
                    true => String::from_utf8_lossy(a).into_owned(),
                    false => String::from_utf8_lossy(&crate::expand::quote(a, true)).into_owned(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    });
    let spawned = if opts.shell {
        crate::util::start_nested(vp, argv, &assigns, sig_ignore, opts.exec, opts.process).await?
    } else {
        match spawn_program(vp, program, argv, env, sig_ignore, &name).await {
            Ok(s) => s,
            Err(r) => return r,
        }
    };
    let mut proc = ProcGuard {
        proc: Rc::new(std::cell::RefCell::new(Some(spawned.proc))),
        core: vp.core.clone(),
        job: vp.job.clone(),
    };
    if let Some(job) = &vp.job {
        job.started(&proc.proc);
    }
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for (n, theirs) in spawned.pipes {
        let Some(ours) = vp.fd(n) else { continue };
        let theirs: Fd = Rc::new(FdObj::File(theirs));
        match &*ours {
            FdObj::PipeRead(_) => inputs.push(Pump::new(ours.clone(), theirs)),
            FdObj::File(_) if n == 0 => inputs.push(Pump::new(ours.clone(), theirs)),
            _ => outputs.push(Pump::new(theirs, ours.clone())),
        }
    }
    // A pipe that held bytes when the external got its OS read end: they go into the
    // OS pipe while the external runs (pipe.rs).
    let feeds: Vec<crate::pipe::Feed> = vp
        .fds
        .iter()
        .filter_map(|(_, fd)| match &**fd {
            FdObj::PipeRead(r) => r.feed(),
            _ => None,
        })
        .collect();
    // The vproc's last act: the external has its descriptors now (bash execs it), so
    // the vproc lets go of them; a pipe the external closes is closed (D1902).
    if std::mem::take(&mut vp.exec_now) {
        vp.fds = Default::default();
    }
    let mut wait = ExtWait {
        feeds,
        inputs,
        outputs,
        status: None,
    };
    let job = vp.job.clone();
    let nested = match &vp.sigs {
        crate::state::Sigs::Nested(n) if vp.top && vp.job.is_none() => Some(n.clone()),
        _ => None,
    };
    let waited = poll_fn(|cx| {
        loop {
            if nested.as_ref().is_some_and(|n| n.take_cont())
                && let Some(p) = proc.proc.borrow_mut().as_mut()
            {
                p.signal(crate::host::SIGCONT);
            }
            if opts.real
                && let Some(n) = &nested
            {
                let pending = n.take_for(cx.waker());
                if let Some(p) = proc.proc.borrow_mut().as_mut() {
                    for sig in (1..64).filter(|s| pending & (1u64 << s) != 0) {
                        p.signal(sig);
                    }
                }
            }
            match wait.poll(&mut proc, cx) {
                Poll::Ready(Waited::Stopped(sig)) => match &job {
                    Some(j) => j.stop(sig),
                    None if stop_text.is_some() => return Poll::Ready(Waited::Stopped(sig)),
                    None if let Some(n) = &nested => n.stopped(sig),
                    None if forked => {
                        let host = vp.host();
                        if let Ok(me) = i32::try_from(host.pid()) {
                            let _ = host.kill(me, crate::host::SIGSTOP);
                        }
                        if let Some(p) = proc.proc.borrow_mut().as_mut() {
                            p.signal(crate::host::SIGCONT);
                        }
                    }
                    None => {}
                },
                r => return r,
            }
        }
    });
    // A signal that ends the shell ends the wait; the external runs on, as a child of
    // bash does (D1903).
    let waited = if (opts.shell && (opts.exec || opts.process)) || (opts.real && nested.is_some()) {
        waited.await
    } else {
        match crate::signals::or_signal(vp, crate::signals::Gives::Program, waited).await {
            Ok(st) => st,
            Err(sig) => {
                if let Some(p) = proc.proc.borrow_mut().take() {
                    p.release();
                }
                return Ok(128 + sig);
            }
        }
    };
    notice_done_jobs(vp);
    let st = match (waited, stop_text) {
        (Waited::Exited(st), _) => st,
        (Waited::Stopped(sig), Some(text)) => {
            return Ok(stopped_job(vp, proc, wait, text, sig).await);
        }
        (Waited::Stopped(sig), None) => return Ok(128 + sig),
    };
    let int = 1u64 << crate::host::SIGINT;
    if vp.top
        && vp.sigs.peek(&vp.core) & int != 0
        && st != crate::host::ExitStatus::Signaled(crate::host::SIGINT)
        && vp
            .traps
            .action(TrapKey::Signal(crate::host::SIGINT))
            .is_none()
    {
        let pending = vp.sigs.take(&vp.core) & !int;
        for sig in (1..64).filter(|s| pending & (1u64 << s) != 0) {
            vp.sigs.raise(&vp.core, sig);
        }
    }
    // For the report of a signal death (D1303).
    vp.core.fg_signal.set(match st {
        crate::host::ExitStatus::Signaled(sig) if !vp.in_subst && vp.job.is_none() => {
            Some((sig, proc.pid()))
        }
        _ => None,
    });
    if vp.top {
        vp.sigs.child_ended(&vp.core);
    }
    if let Some(job) = &vp.job {
        job.ended(match st {
            crate::host::ExitStatus::Signaled(sig) => Some(sig),
            crate::host::ExitStatus::Exited(_) => None,
        });
    }
    Ok(st.code())
}

struct ExtWait {
    feeds: Vec<crate::pipe::Feed>,
    inputs: Vec<Pump>,
    outputs: Vec<Pump>,
    status: Option<crate::host::ExitStatus>,
}

enum Waited {
    Exited(crate::host::ExitStatus),
    Stopped(crate::host::Signal),
}

impl ExtWait {
    fn poll(&mut self, proc: &mut ProcGuard, cx: &mut std::task::Context<'_>) -> Poll<Waited> {
        if self.status.is_none() {
            for p in &mut self.inputs {
                let _ = p.poll(cx);
            }
            self.inputs.retain(|p| !p.is_done());
            self.feeds.retain(|f| f.poll(cx).is_pending());
        }
        for p in &mut self.outputs {
            let _ = p.poll(cx);
        }
        self.outputs.retain(|p| !p.is_done());
        if self.status.is_none() {
            if let Poll::Ready(sig) = proc.poll_stop(cx) {
                return Poll::Ready(Waited::Stopped(sig));
            }
            if let Poll::Ready(s) = proc.poll_wait(cx) {
                self.status = Some(s);
                // The process is gone: its input pipes close, and a vproc writing to
                // them gets EPIPE instead of waiting forever.
                self.inputs.clear();
                self.feeds.clear();
            }
        }
        match self.status {
            // Output is complete only at EOF of its pipes (pitfall 7).
            Some(s) if self.outputs.is_empty() => Poll::Ready(Waited::Exited(s)),
            _ => Poll::Pending,
        }
    }
}

async fn stopped_job(
    vp: &mut Vp,
    mut proc: ProcGuard,
    mut wait: ExtWait,
    text: String,
    sig: crate::host::Signal,
) -> i32 {
    let job = vp.jobs.borrow_mut().add(text, vp.core.next_job_id(), true);
    job.started(&proc.proc);
    job.stop(sig);
    proc.job = Some(job.clone());
    let core = vp.core.clone();
    let sigs = vp.sigs.clone();
    let j = job.clone();
    let id = vp.core.sched.spawn_task(Box::pin(async move {
        let st = poll_fn(|cx| {
            loop {
                match wait.poll(&mut proc, cx) {
                    Poll::Ready(Waited::Stopped(sig)) => j.stop(sig),
                    Poll::Ready(Waited::Exited(s)) => return Poll::Ready(s),
                    Poll::Pending => return Poll::Pending,
                }
            }
        })
        .await;
        j.ended(match st {
            crate::host::ExitStatus::Signaled(sig) => Some(sig),
            crate::host::ExitStatus::Exited(_) => None,
        });
        j.finish(st.code());
        drop(proc);
        sigs.child_ended(&core);
    }));
    job.set_task(id);
    128 + sig
}

/// Spawns a program through the host, its descriptors made `ChildFd`s. `Err` is the
/// command's result when it does not start: an error status, or a script psh ran
/// itself (D1300).
async fn spawn_program(
    vp: &mut Vp,
    program: Vec<u8>,
    argv: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    sig_ignore: Vec<i32>,
    name: &[u8],
) -> Result<crate::host::Spawned, R> {
    let mut fds = Vec::new();
    let mut has = [false; 3];
    let mut seen: Vec<(u32, &Fd)> = Vec::new();
    for (n, fd) in vp.fds.iter() {
        let child = match &**fd {
            FdObj::File(f) if vp.host().inherits(&**f) => ChildFd::File(f.clone()),
            _ if let Some((m, _)) = seen.iter().find(|(_, o)| Rc::ptr_eq(o, fd)) => {
                ChildFd::Dup(*m)
            }
            // Not a file the host can give to a program: a pump (written, or read as
            // descriptor 0).
            FdObj::File(_) => ChildFd::Pipe { input: n == 0 },
            // An OS pipe passed as it is when possible (D1068), else a pump.
            FdObj::PipeRead(r) => match r.os_end(vp.host()) {
                Some(f) => ChildFd::File(f),
                None => ChildFd::Pipe { input: true },
            },
            FdObj::PipeWrite(w) => match w.os_end(vp.host()) {
                Some(f) => ChildFd::File(f),
                None => ChildFd::Pipe { input: false },
            },
        };
        seen.push((n, fd));
        if (n as usize) < 3 {
            has[n as usize] = true;
        }
        fds.push((n, child));
    }
    for (n, h) in has.iter().enumerate() {
        if !h {
            fds.push((n as u32, ChildFd::Closed));
        }
    }
    // Kept for a script psh runs itself (D1300), which starts from this environment.
    let script_argv = argv.clone();
    let script_env = env.clone();
    let spec = SpawnSpec {
        program,
        argv,
        env,
        cwd: vp.cwd.clone(),
        fds,
        sig_ignore,
        // `nohup` and `setsid` leave the shell's run (D1067), as do disowned jobs.
        detach: matches!(
            name.rsplit(|&b| b == b'/').next(),
            Some(b"nohup" | b"setsid")
        ) || vp.job.as_ref().is_some_and(|j| j.disowned.get()),
        umask: vp.umask,
        rlimits: vp.rlimits.clone(),
        group: vp.opts.get(SetOpt::Monitor),
    };
    let shown = String::from_utf8_lossy(&spec.program).into_owned();
    let program = vp.abs_path(&spec.program);
    match vp.host().spawn(spec) {
        Ok(s) => Ok(s),
        // A path that names no file is not found, as `execve` finds it (127).
        Err(e)
            if crate::host::RunInShell::is(&e)
                && matches!(
                    vp.host().stat(&program, true).await,
                    Err(ref m) if m.kind() == std::io::ErrorKind::NotFound
                ) =>
        {
            vp.error(&format!("{shown}: No such file or directory"))
                .await;
            Err(Ok(127))
        }
        // A file without execute permission is refused as `execve` refuses it.
        Err(e)
            if crate::host::RunInShell::is(&e)
                && matches!(
                    vp.host()
                        .access(&program, crate::host::Access::Execute)
                        .await,
                    Ok(false)
                ) =>
        {
            vp.error(&format!("{shown}: Permission denied")).await;
            Err(Ok(126))
        }
        Err(e) if crate::host::RunInShell::is(&e) => {
            Err(Box::pin(run_in_shell(vp, &program, script_argv, script_env, &shown)).await)
        }
        // Spawning a directory fails with EACCES; bash says what it is.
        Err(_) if matches!(vp.host().stat(&program, true).await, Ok(m) if m.kind == crate::host::FileKind::Dir) =>
        {
            vp.error(&format!("{shown}: Is a directory")).await;
            Err(Ok(126))
        }
        Err(e) => {
            let status = if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            vp.error(&format!("{shown}: {}", error_text(&e))).await;
            Err(Ok(status))
        }
    }
}

/// The interpreter a `#!` line names, by name (`/usr/bin/env python3 -u` gives
/// `python3 -u`, `/usr/bin/python3` gives `python3`), with its arguments.
fn shebang(source: &[u8]) -> Option<Vec<Vec<u8>>> {
    let line = source.strip_prefix(b"#!")?;
    let line = &line[..line.iter().position(|&b| b == b'\n').unwrap_or(line.len())];
    let mut words = line
        .split(u8::is_ascii_whitespace)
        .filter(|w| !w.is_empty())
        .map(<[u8]>::to_vec);
    let first = words.next()?;
    let base = |w: &[u8]| w.rsplit(|&b| b == b'/').next().unwrap_or(w).to_vec();
    let mut out = vec![base(&first)];
    if out[0] == b"env" {
        let mut rest: Vec<Vec<u8>> = words.filter(|w| w.as_slice() != b"-S").collect();
        if rest.is_empty() {
            return None;
        }
        rest[0] = base(&rest[0]);
        out = rest;
    } else {
        out.extend(words);
    }
    Some(out)
}

/// Runs a program file the host cannot start as a psh script (D1300), as bash runs a
/// file `execve` rejects: in a subshell that starts afresh, as if a new shell ran the
/// file (only exported variables, no functions, aliases, traps or options of ours), with
/// `$0` the name as written and `$@` the arguments; the descriptors, cwd and environment
/// (`env`, with the command's prefix assignments) are the command's. A file that looks
/// binary is refused, as bash does.
async fn run_in_shell(
    vp: &mut Vp,
    program: &[u8],
    argv: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    shown: &str,
) -> R {
    let file = match vp.host().open(program, OpenOptions::read()).await {
        Ok(f) => FdObj::File(f),
        Err(e) => {
            vp.error(&format!("{shown}: {}", error_text(&e))).await;
            return Ok(126);
        }
    };
    let mut source = Vec::new();
    if let Err(e) = file.read_to_end(&vp.core.sched, &mut source).await {
        vp.error(&format!("{shown}: {}", error_text(&e))).await;
        return Ok(126);
    }
    drop(file);
    // A `#!` line naming another interpreter (`#!/usr/bin/env python3`) runs the file
    // with that program, found by its name, as the kernel runs it; a shell's own runs here.
    if let Some(mut interp) = shebang(&source) {
        let shell = matches!(interp[0].as_slice(), b"sh" | b"bash" | b"psh");
        if !shell {
            let mut argv = argv.into_iter();
            argv.next();
            interp.push(if shown.contains('/') {
                shown.as_bytes().to_vec()
            } else {
                program.to_vec()
            });
            interp.extend(argv);
            return Box::pin(run_external(vp, interp, Vec::new())).await;
        }
    }
    if crate::invocation::binary_file(&source) {
        vp.error(&format!(
            "{shown}: cannot execute binary file: Exec format error"
        ))
        .await;
        return Ok(126);
    }
    let parent = vp.shell_pid;
    let mut sub = enter(vp).await?;
    start_afresh_from(&mut sub, env);
    // Its parent is the shell that runs it, as for `bash script`.
    if let Some(pid) = parent {
        crate::util::set_ppid(&mut sub, Some(pid.to_string().into_bytes()));
    }
    // `$0` is the path the kernel passes: the name as written when it has a slash,
    // else where the `PATH` search found it (`abs_dirname "$0"` in pyenv, rbenv).
    let mut argv = argv.into_iter();
    let name = argv.next().unwrap_or_default();
    sub.arg0 = if name.contains(&b'/') {
        name
    } else {
        shown.as_bytes().to_vec()
    };
    sub.args = argv.collect();
    sub.args_held
        .set(crate::state::args_bytes(sub.args.capacity(), &sub.args));
    let (status, _) = Box::pin(crate::run_script(sub, crate::Input::Text(source))).await;
    Ok(status)
}

/// Turns a subshell into a shell that starts afresh, as a new `bash` process would
/// (D1300, D1410; also `UtilCtx::spawn_shell`, D1191): its variables are built from
/// the exported ones as [`Shell::new`](crate::Shell::new) builds them from its
/// environment (`SHLVL` one higher, `IFS`, `PPID`, the dynamic ones), with no
/// functions, aliases, traps or options of ours. `$$` stays (a nested `bash` drops
/// it, D1413). Descriptors, cwd, umask and limits stay.
pub(crate) fn start_afresh(sub: &mut Vp) {
    let env = sub.env(&[]);
    start_afresh_from(sub, env);
}

/// [`start_afresh`] from the environment a program would get (`env`): a prefix
/// assignment (`V=x ./script`) is the new shell's, and `env -i` leaves it nothing.
/// Exported functions come from their `BASH_FUNC_name%%` entries in it.
fn start_afresh_from(sub: &mut Vp, mut env: Vec<(Vec<u8>, Vec<u8>)>) {
    let func_key = |k: &[u8]| k.starts_with(b"BASH_FUNC_") && k.ends_with(b"%%");
    let passed: std::collections::HashSet<Vec<u8>> = env
        .iter()
        .filter(|(k, _)| func_key(k))
        .map(|(k, _)| k[10..k.len() - 2].to_vec())
        .collect();
    env.retain(|(k, _)| !func_key(k));
    let (mut vars, foreign) = crate::initial_vars(
        &sub.core.sched.clone(),
        &*sub.core.host.clone(),
        &env,
        &sub.cwd,
    );
    vars.insert(
        "BASH",
        crate::vars::Var::scalar(crate::state::bash_path(&sub.core)),
    );
    sub.vars = vars;
    sub.vars.remove("PS1");
    sub.vars.remove("PS2");
    sub.foreign_env = Rc::new(foreign);
    sub.subshell_level = 0;
    // The functions `export -f` marked are the new shell's, and stay marked.
    let kept: std::collections::HashMap<String, Rc<Func>> = sub
        .funcs
        .iter()
        .filter(|(name, _)| {
            sub.exported_funcs.contains(name) && passed.contains(name.as_bytes())
        })
        .map(|(name, f)| (name.clone(), f.clone()))
        .collect();
    sub.funcs = Rc::new(kept);
    sub.aliases = Default::default();
    sub.expand_aliases = false;
    sub.traps = Default::default();
    sub.opts = crate::options::inherited(&sub.vars);
    crate::options::sync_vars(&mut sub.vars, &sub.opts);
    sub.no_errexit = false;
    sub.in_trap = None;
    sub.xtrace_level = 1;
    sub.frames.clear();
    sub.calls.clear();
    sub.frames_held.set(0);
    sub.loops = 0;
    sub.status = 0;
    sub.last_bg = None;
    sub.last_args.clear();
    sub.last_held.set(0);
    sub.getopts = (0, 0);
    sub.hash = Default::default();
    sub.disabled = Default::default();
    sub.dirstack.clear();
}

/// Owns a running external: dropping it abandons the process (cancel), releases it
/// when the script ended normally and only its background jobs are being dropped, or
/// disowns it when its job was disowned. The process sits in a cell its job shares,
/// so `kill` can signal it.
struct ProcGuard {
    proc: Rc<crate::jobs::ProcCell>,
    core: Rc<crate::state::Core>,
    job: Option<Rc<crate::jobs::Job>>,
}

impl ProcGuard {
    fn pid(&self) -> u32 {
        self.proc
            .borrow()
            .as_ref()
            .and_then(|p| p.pid())
            .unwrap_or(0)
    }

    fn poll_wait(&mut self, cx: &mut std::task::Context<'_>) -> Poll<crate::host::ExitStatus> {
        match self.proc.borrow_mut().as_mut() {
            Some(p) => p.poll_wait(cx),
            None => Poll::Pending,
        }
    }

    fn poll_stop(&mut self, cx: &mut std::task::Context<'_>) -> Poll<crate::host::Signal> {
        match self.proc.borrow_mut().as_mut() {
            Some(p) => p.poll_stop(cx),
            None => Poll::Pending,
        }
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        let Some(p) = self.proc.borrow_mut().take() else {
            return;
        };
        if self.job.as_ref().is_some_and(|j| j.disowned.get()) {
            p.disown();
        } else if self.core.release_on_drop.get()
            || self.core.forked.get().is_some()
            || self.job.as_ref().is_some_and(|j| j.releases())
        {
            p.release();
        }
    }
}

/// The default descriptor of a redirection operator.
fn default_fd(op: RedirOp) -> u32 {
    match op {
        RedirOp::Read
        | RedirOp::ReadWrite
        | RedirOp::DupRead
        | RedirOp::HereString
        | RedirOp::HereDoc
        | RedirOp::HereDocStrip => 0,
        _ => 1,
    }
}

/// Applies redirections in order. `Ok(false)`: one failed (message printed).
pub(crate) async fn apply_redirects(
    vp: &mut Vp,
    code: &Rc<Code>,
    redirects: &[Redirect],
) -> Result<bool, Unwind> {
    for r in redirects {
        if !apply_redirect(vp, code, r).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `/dev/stdin`, `/dev/stdout`, `/dev/stderr` and `/dev/fd/N` refer to the vproc's own
/// descriptors (the process's are not the shell's when it runs embedded).
pub(crate) fn dev_fd(path: &[u8]) -> Option<u32> {
    match path {
        b"/dev/stdin" => Some(0),
        b"/dev/stdout" => Some(1),
        b"/dev/stderr" => Some(2),
        _ => path
            .strip_prefix(b"/dev/fd/")
            .or_else(|| path.strip_prefix(b"/proc/self/fd/"))
            .and_then(|n| std::str::from_utf8(n).ok())
            .and_then(|n| n.parse().ok()),
    }
}

/// Opens the shell's descriptor `n` by its path (`/dev/fd/N`, `/dev/stdin`): a
/// regular file opens again from its start, with `opts`, as Linux does (bash's
/// `read b < /dev/stdin` after a `read` rereads the first line); anything else is
/// the descriptor itself. `None`: `n` is not open.
pub(crate) async fn open_dev_fd(
    vp: &Vp,
    n: u32,
    opts: OpenOptions,
) -> Option<io::Result<crate::fd::Fd>> {
    let obj = vp.fd(n)?;
    if let crate::fd::FdObj::File(file) = &*obj
        && let Some(path) = file.reopen_path()
    {
        return Some(
            vp.host()
                .open(&path, opts)
                .await
                .map(|f| Rc::new(crate::fd::FdObj::File(f))),
        );
    }
    Some(Ok(obj))
}

/// Puts back a command's saved descriptors, keeping what its `{var}>` redirections did.
fn restore_fds(vp: &mut Vp, saved: crate::fd::FdTable) {
    vp.fds = saved;
    for (n, obj) in std::mem::take(&mut vp.var_fds) {
        match obj {
            Some(obj) => vp.fds.set(n, obj),
            None => vp.fds.close(n),
        }
    }
}

async fn apply_redirect(vp: &mut Vp, code: &Rc<Code>, r: &Redirect) -> Result<bool, Unwind> {
    let fd = match r.fd {
        Some(RedirFd::Number(n)) => n,
        Some(RedirFd::Var(span)) => return var_redirect(vp, code, r, span).await,
        None => default_fd(r.op),
    };
    redirect_fd(vp, code, r, fd).await
}

/// `{var}>file`: a new descriptor of 10 or more whose number goes into `var`;
/// `{var}>&-` closes the one `var` holds (D1326).
async fn var_redirect(
    vp: &mut Vp,
    code: &Rc<Code>,
    r: &Redirect,
    span: psh_syntax::Span,
) -> Result<bool, Unwind> {
    let name = code.ast.text(span).to_string();
    let closing = matches!(r.op, RedirOp::DupRead | RedirOp::DupWrite)
        && matches!(&r.target, RedirTarget::Word(w) if code.ast.text(w.span) == "-");
    if closing {
        let value = vp.var(&name).map(<[u8]>::to_vec).unwrap_or_default();
        let n = std::str::from_utf8(&value)
            .ok()
            .and_then(|v| v.parse::<u32>().ok());
        let Some(n) = n.filter(|n| vp.fd(*n).is_some()) else {
            vp.error(&format!(
                "{}: Bad file descriptor",
                String::from_utf8_lossy(&value)
            ))
            .await;
            return Ok(false);
        };
        vp.fds.close(n);
        vp.var_fds.push((n, None));
        return Ok(true);
    }
    let n = (10..).find(|n| vp.fds.get(*n).is_none()).unwrap_or(10);
    if !redirect_fd(vp, code, r, n).await? {
        return Ok(false);
    }
    if let Err(msg) = vp.assign(&name, n.to_string().into_bytes()) {
        vp.fds.close(n);
        vp.error(&msg).await;
        return Ok(false);
    }
    vp.var_fds.push((n, vp.fds.get(n).cloned()));
    Ok(true)
}

async fn redirect_fd(vp: &mut Vp, code: &Rc<Code>, r: &Redirect, fd: u32) -> Result<bool, Unwind> {
    match r.op {
        RedirOp::HereDoc | RedirOp::HereDocStrip => {
            let RedirTarget::HereDoc(id) = &r.target else {
                return Ok(true);
            };
            let doc = code.ast.heredoc(*id);
            let mut body = if doc.quoted {
                literal_body(code, &doc.body)
            } else {
                warn(vp, &doc.warnings, |o| code.line(o)).await;
                if let Some(e) = &doc.error {
                    body_error(vp, code, e, doc.error_subst).await;
                    return Ok(false);
                }
                // An expansion error in the body abandons the command line or ends
                // the shell, unless the command forks, which only fails
                // (`cat <<EOF || …`).
                Box::pin(expand::expand_heredoc(vp, code, &doc.body)).await?
            };
            let Some(_body) =
                crate::sched::Lease::of(&vp.core.sched, crate::sched::heap(body.capacity()))
            else {
                return Err(crate::builtins::eval::refuse(vp).await);
            };
            if !doc.terminated {
                // The input ended before the delimiter: the last line gets its newline,
                // whatever its expansion ends with (`$a` with a value that ends in one).
                let text = code.ast.bytes(doc.body.span);
                if !text.is_empty() && !text.ends_with(b"\n") {
                    body.push(b'\n');
                }
            }
            vp.fds.set(
                fd,
                Rc::new(FdObj::PipeRead(pipe::preloaded(&vp.core.sched, &body))),
            );
            return Ok(true);
        }
        RedirOp::HereString => {
            let RedirTarget::Word(w) = &r.target else {
                return Ok(true);
            };
            let (mut body, _) = Box::pin(expand::expand_single(vp, code, w, Ctx::Word)).await?;
            body.push(b'\n');
            vp.fds.set(
                fd,
                Rc::new(FdObj::PipeRead(pipe::preloaded(&vp.core.sched, &body))),
            );
            return Ok(true);
        }
        _ => {}
    }
    let RedirTarget::Word(word) = &r.target else {
        return Ok(true);
    };
    let Some(target) = Box::pin(expand::expand_target(vp, code, word)).await? else {
        vp.error(&format!("{}: ambiguous redirect", code.ast.text(word.span)))
            .await;
        return Ok(false);
    };
    if vp.opts.restricted
        && matches!(
            r.op,
            RedirOp::Write
                | RedirOp::Clobber
                | RedirOp::Append
                | RedirOp::ReadWrite
                | RedirOp::WriteBoth
                | RedirOp::AppendBoth
        )
    {
        return restricted_output(vp, &target).await;
    }
    match r.op {
        RedirOp::DupRead | RedirOp::DupWrite => {
            if target == b"-" {
                vp.fds.close(fd);
                return Ok(true);
            }
            let (num, close) = match target.strip_suffix(b"-") {
                Some(n) => (n, true),
                None => (&target[..], false),
            };
            if !num.is_empty() && num.iter().all(u8::is_ascii_digit) {
                let src: u32 = match std::str::from_utf8(num).ok().and_then(|s| s.parse().ok()) {
                    Some(n) => n,
                    None => {
                        vp.error(&format!(
                            "{}: Bad file descriptor",
                            String::from_utf8_lossy(num)
                        ))
                        .await;
                        return Ok(false);
                    }
                };
                match vp.fd(src) {
                    Some(obj) => {
                        vp.fds.set(fd, obj);
                        if close && src != fd {
                            vp.fds.close(src);
                        }
                    }
                    // `3>&3` of a closed descriptor changes nothing (bash).
                    None if src == fd => {}
                    None => {
                        // bash names the word as written when it expands to the number
                        // (`$fd: Bad file descriptor`), or the redirected descriptor
                        // when that is given (`5>&$fd`).
                        let text = code.ast.text(word.span);
                        let shown = if !text
                            .bytes()
                            .any(|b| matches!(b, b'$' | b'`' | b'"' | b'\''))
                        {
                            src.to_string()
                        } else if r.fd.is_some() {
                            fd.to_string()
                        } else {
                            text.to_string()
                        };
                        vp.error(&format!("{shown}: Bad file descriptor")).await;
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            if r.op == RedirOp::DupWrite && matches!(r.fd, None | Some(RedirFd::Number(1))) {
                // `>& file` and `1>& file` are `&> file`.
                if vp.opts.restricted {
                    return restricted_output(vp, &target).await;
                }
                let Some(opts) = clobber_check(vp, &target).await else {
                    return Ok(false);
                };
                return open_to(vp, &target, opts, &[1, 2]).await;
            }
            vp.error(&format!(
                "{}: ambiguous redirect",
                String::from_utf8_lossy(&target)
            ))
            .await;
            Ok(false)
        }
        RedirOp::Read => open_to(vp, &target, OpenOptions::read(), &[fd]).await,
        RedirOp::Write => {
            let Some(opts) = clobber_check(vp, &target).await else {
                return Ok(false);
            };
            open_to(vp, &target, opts, &[fd]).await
        }
        RedirOp::Clobber => open_to(vp, &target, OpenOptions::write(), &[fd]).await,
        RedirOp::Append => open_to(vp, &target, OpenOptions::append(), &[fd]).await,
        RedirOp::ReadWrite => open_to(vp, &target, OpenOptions::read_write(), &[fd]).await,
        RedirOp::WriteBoth => {
            let Some(opts) = clobber_check(vp, &target).await else {
                return Ok(false);
            };
            open_to(vp, &target, opts, &[1, 2]).await
        }
        RedirOp::AppendBoth => open_to(vp, &target, OpenOptions::append(), &[1, 2]).await,
        RedirOp::HereString | RedirOp::HereDoc | RedirOp::HereDocStrip => Ok(true),
    }
}

async fn restricted_output(vp: &Vp, target: &[u8]) -> Result<bool, Unwind> {
    vp.error(&format!(
        "{}: restricted: cannot redirect output",
        String::from_utf8_lossy(target)
    ))
    .await;
    Ok(false)
}

async fn open_to(
    vp: &mut Vp,
    target: &[u8],
    opts: OpenOptions,
    fds: &[u32],
) -> Result<bool, Unwind> {
    if let Some(src) = dev_fd(target) {
        return match open_dev_fd(vp, src, opts).await {
            Some(Ok(obj)) => {
                for &n in fds {
                    vp.fds.set(n, obj.clone());
                }
                Ok(true)
            }
            Some(Err(e)) => {
                let text = error_text(&e);
                vp.error(&format!("{}: {text}", String::from_utf8_lossy(target)))
                    .await;
                Ok(false)
            }
            None => {
                vp.error(&format!("{src}: Bad file descriptor")).await;
                Ok(false)
            }
        };
    }
    if target.is_empty() {
        vp.error(": No such file or directory").await;
        return Ok(false);
    }
    if let Some(&(_, Some(soft), _)) = vp
        .rlimits
        .iter()
        .find(|e| e.0 == crate::host::Rlimit::NoFile)
        && (0..).find(|n| vp.fds.get(*n).is_none()).map(u64::from) >= Some(soft)
    {
        vp.error(&format!(
            "{}: Too many open files",
            String::from_utf8_lossy(target)
        ))
        .await;
        return Ok(false);
    }
    let path = vp.abs_path(target);
    let opts = builtins::umask::creation_mode(vp, opts);
    // An open that waits (a FIFO) gives way to a signal that ends the shell (D1306).
    let opened = crate::signals::or_signal(
        vp,
        crate::signals::Gives::Fatal,
        vp.host().open(&path, opts),
    )
    .await;
    let opened = match opened {
        Ok(r) => r,
        // The command fails; the shell takes the signal at its next safepoint.
        Err(_) => return Ok(false),
    };
    match opened {
        Ok(f) => {
            let obj: Fd = Rc::new(FdObj::File(f));
            for &n in fds {
                vp.fds.set(n, obj.clone());
            }
            Ok(true)
        }
        Err(e) => {
            vp.error(&format!(
                "{}: {}",
                String::from_utf8_lossy(target),
                error_text(&e)
            ))
            .await;
            Ok(false)
        }
    }
}

/// `set -o noclobber` (D1280): `>` must not truncate an existing regular file. Returns
/// the options to open with, or `None` after printing the error.
async fn clobber_check(vp: &mut Vp, target: &[u8]) -> Option<OpenOptions> {
    if !vp.opts.get(SetOpt::Noclobber) || dev_fd(target).is_some() || target.is_empty() {
        return Some(OpenOptions::write());
    }
    let path = vp.abs_path(target);
    match vp.host().stat(&path, true).await {
        Ok(m) if m.kind == crate::host::FileKind::File => {
            vp.error(&format!(
                "{}: cannot overwrite existing file",
                String::from_utf8_lossy(target)
            ))
            .await;
            None
        }
        Ok(_) => Some(OpenOptions::write()),
        // Not there: create it, failing if someone else just did.
        Err(_) => Some(OpenOptions {
            create_new: true,
            ..OpenOptions::write()
        }),
    }
}

/// The body of a quoted here-document: its text, without the stripped tabs.
fn literal_body(code: &Code, body: &psh_syntax::Word) -> Vec<u8> {
    let len = body.parts.iter().map(|p| p.span.range().len()).sum();
    let mut out = Vec::with_capacity(len);
    for p in &body.parts {
        out.extend_from_slice(code.ast.bytes(p.span));
    }
    out
}

/// `$(list)`: runs the list in a subshell with stdout into a pipe, reads it to the
/// end, strips trailing newlines. Sets `$?`.
pub(crate) async fn command_subst(
    vp: &mut Vp,
    code: &Rc<Code>,
    list: ListId,
) -> Result<(Vec<u8>, i32), Unwind> {
    // Bash runs the body as text printed again from its parse, starting at the line
    // of the command it is in: its first command counts as that line, wherever the
    // body starts (`x=$(<newline>cmd<newline>)` runs cmd at line 3).
    let start = code.ast.list(list).items.first().map(|i| i.span.start);
    let delta = match start {
        Some(start) if vp.line > 0 => vp.line.wrapping_sub(code.line(start)),
        _ => 0,
    };
    if delta == 0 {
        return subst(vp, code.clone(), list).await;
    }
    let shifted = Rc::new(Code {
        ast: code.ast.clone(),
        lines: code.lines.clone(),
        line_base: code.line_base.wrapping_add(delta),
        arith: Default::default(),
        flat: Default::default(),
        _held: None,
    });
    subst(vp, shifted, list).await
}

/// The trailing newlines a command substitution drops. On a host whose programs end
/// lines with `\r\n` (`Host::strips_crlf`, Windows), a `\r` before each removed newline
/// goes too (D1940).
fn strip_newlines(vp: &Vp, out: &mut Vec<u8>) {
    strip_newlines_with(out, vp.host().strips_crlf());
}

pub(crate) fn strip_newlines_with(out: &mut Vec<u8>, crlf: bool) {
    while out.last() == Some(&b'\n') {
        out.pop();
        if crlf && out.last() == Some(&b'\r') {
            out.pop();
        }
    }
}

/// `$(< file)`: the list is one command with only an input redirection.
fn read_only_redirect(code: &Code, list: ListId) -> Option<&Redirect> {
    let l = code.ast.list(list);
    let [item] = &l.items[..] else { return None };
    if item.background
        || !item.rest.is_empty()
        || item.first.stages.len() != 1
        || item.first.negated()
    {
        return None;
    }
    let cmd = code.ast.cmd(item.first.stages[0].cmd);
    let CommandKind::Simple(s) = &cmd.kind else {
        return None;
    };
    match (&s.words[..], &s.assigns[..], &cmd.redirects[..]) {
        ([], [], [r])
            if r.op == RedirOp::Read && matches!(r.fd, None | Some(RedirFd::Number(0))) =>
        {
            Some(r)
        }
        _ => None,
    }
}

fn single_command(code: &Code, list: ListId) -> Option<CmdId> {
    let l = code.ast.list(list);
    let [item] = &l.items[..] else { return None };
    if item.background
        || !item.rest.is_empty()
        || item.first.stages.len() != 1
        || item.first.negated()
        || item.first.time.is_some()
    {
        return None;
    }
    Some(item.first.stages[0].cmd)
}

async fn subst_now(
    sub: &mut Vp,
    code: &Rc<Code>,
    id: CmdId,
    reader: &FdObj,
    out: &mut Vec<u8>,
    held: &crate::sched::Lease,
) -> Option<i32> {
    let r = match crate::now::command(sub, code, id, true)? {
        Now::Done(r) => r,
        Now::Later(mut f) => {
            let mut buf = [0u8; 8192];
            poll_fn(|cx| {
                while let Poll::Ready(Ok(n)) = reader.poll_read(cx, &mut buf) {
                    if n == 0 || !held.reserve(out, n) {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                f.as_mut().poll(cx)
            })
            .await
        }
    };
    let last = sub.status;
    let status = r.unwrap_or_else(|u| u.status(last));
    Some(Box::pin(trap::exit_trap(sub, status)).await)
}

async fn subst(vp: &mut Vp, code: Rc<Code>, list: ListId) -> Result<(Vec<u8>, i32), Unwind> {
    if let Some(r) = read_only_redirect(&code, list)
        && let RedirTarget::Word(w) = &r.target
    {
        // The file's contents, read by the shell itself (bash's `$(< file)`).
        vp.line = code.line(r.span.start);
        let Some(target) = expand::expand_target(vp, &code, w).await? else {
            vp.error(&format!("{}: ambiguous redirect", code.ast.text(w.span)))
                .await;
            vp.status = 1;
            return Ok((Vec::new(), 1));
        };
        let path = vp.abs_path(&target);
        let mut out = Vec::new();
        let status = match vp
            .host()
            .open(&path, crate::host::OpenOptions::read())
            .await
        {
            Ok(f) => {
                let _ = FdObj::File(f).read_to_end(&vp.core.sched, &mut out).await;
                0
            }
            Err(e) => {
                vp.error(&format!(
                    "{}: {}",
                    String::from_utf8_lossy(&target),
                    error_text(&e)
                ))
                .await;
                1
            }
        };
        vp.status = status;
        if out.contains(&0) {
            vp.error("warning: command substitution: ignored null byte in input")
                .await;
            out.retain(|&b| b != 0);
        }
        strip_newlines(vp, &mut out);
        return Ok((out, status));
    }
    let mut sub = enter(vp).await?;
    // Outside POSIX mode, command substitutions do not inherit errexit unless
    // `inherit_errexit` is set (D1281).
    if !sub.opts.shopt(Shopt::InheritErrexit) && !sub.opts.get(SetOpt::Posix) {
        sub.opts.set(SetOpt::Errexit, false);
    }
    // `set -x` shows one more `+` inside (D1285).
    sub.xtrace_level += 1;
    // Its programs' signal deaths are not reported (D1303).
    sub.in_subst = true;
    sub.ignores |= subst_ignores(vp, false);
    let (r, w) = pipe::pipe(&sub.core.sched);
    sub.fds.set(1, Rc::new(FdObj::PipeWrite(w)));
    let reader = FdObj::PipeRead(r);
    let sched = vp.core.sched.clone();
    let mut out = Vec::new();
    let held = crate::sched::Lease::new(&sched);
    let status = match single_command(&code, list) {
        Some(id) => subst_now(&mut sub, &code, id, &reader, &mut out, &held).await,
        None => None,
    };
    let status = match status {
        Some(status) => {
            drop(sub);
            let _ = reader.read_into(&sched, &mut out, &held).await;
            status
        }
        None => {
            let join = spawn_sub(sub, code, Body::List(list));
            // The substitution's output and status, unless a signal that ends the shell
            // comes first (D1306): the shell then ends at its next safepoint.
            let collected = crate::signals::or_signal(vp, crate::signals::Gives::Fatal, async {
                let _ = reader.read_into(&sched, &mut out, &held).await;
                drop(reader);
                join.await
            })
            .await;
            match collected {
                Ok(s) => s,
                Err(sig) => 128 + sig,
            }
        }
    };
    if vp.top {
        vp.sigs.child_ended(&vp.core);
    }
    notice_done_jobs(vp);
    vp.status = status;
    if out.contains(&0) {
        vp.error("warning: command substitution: ignored null byte in input")
            .await;
        out.retain(|&b| b != 0);
    }
    strip_newlines(vp, &mut out);
    Ok((out, status))
}

/// `${ list; }` and `${| list; }` (bash 5.3, D1327): the list runs in this shell, its
/// stdout read by a task of its own; with `|`, the value is `$REPLY`, local to it.
pub(crate) async fn fun_subst(
    vp: &mut Vp,
    code: &Rc<Code>,
    list: ListId,
    reply: bool,
) -> Result<(Vec<u8>, i32), Unwind> {
    let saved = vp.fds.clone();
    let old_reply = if reply {
        let old = vp.vars.get("REPLY").cloned();
        vp.vars.remove("REPLY");
        Some(old)
    } else {
        None
    };
    let (r, w) = pipe::pipe(&vp.core.sched);
    if !reply {
        vp.fds.set(1, Rc::new(FdObj::PipeWrite(w)));
    } else {
        drop(w);
    }
    let sched = vp.core.sched.clone();
    let reader = vp.core.sched.spawn(async move {
        let reader = FdObj::PipeRead(r);
        let mut out = Vec::new();
        let _ = reader.read_to_end(&sched, &mut out).await;
        out
    });
    let r = run_list(vp, code, list).await;
    restore_fds(vp, saved);
    let mut out = reader.await;
    let value = old_reply.map(|old| {
        let v = vp.var("REPLY").map(<[u8]>::to_vec).unwrap_or_default();
        match old {
            Some(old) => vp.vars.insert("REPLY", old),
            None => {
                vp.vars.remove("REPLY");
            }
        }
        v
    });
    let status = r?;
    vp.status = status;
    match value {
        Some(v) => Ok((v, status)),
        None => {
            out.retain(|&b| b != 0);
            strip_newlines(vp, &mut out);
            Ok((out, status))
        }
    }
}

fn subst_ignores(vp: &Vp, process: bool) -> u64 {
    if vp.opts.get(SetOpt::Monitor) {
        (1..64)
            .filter(|&sig| crate::signals::stops(sig))
            .fold(0, |mask, sig| mask | 1u64 << sig)
    } else if process {
        1u64 << crate::host::SIGINT | 1u64 << crate::host::SIGQUIT
    } else {
        0
    }
}

/// `<(list)` (`output` false) or `>(list)`: the list runs as a vproc on one end of a
/// pipe; the word is `/dev/fd/N` for the other end, a descriptor of this vproc (63 and
/// down, as bash) until the command completes.
pub(crate) async fn process_subst(
    vp: &mut Vp,
    code: &Rc<Code>,
    list: ListId,
    output: bool,
) -> Result<Vec<u8>, Unwind> {
    let mut sub = enter(vp).await?;
    sub.ignores |= subst_ignores(vp, true);
    if sub.traps.map.values().any(|t| !t.active) {
        Rc::make_mut(&mut sub.traps).map.retain(|_, t| t.active);
    }
    let (r, w) = pipe::pipe(&sub.core.sched);
    let (theirs, ours): (Fd, Fd) = if output {
        (Rc::new(FdObj::PipeRead(r)), Rc::new(FdObj::PipeWrite(w)))
    } else {
        (Rc::new(FdObj::PipeWrite(w)), Rc::new(FdObj::PipeRead(r)))
    };
    sub.fds.set(if output { 0 } else { 1 }, theirs);
    let n = (10..=63)
        .rev()
        .find(|n| vp.fds.get(*n).is_none())
        .unwrap_or(63);
    vp.fds.set(n, ours);
    vp.subst_fds.push(n);
    // Detached: it runs while the command reads or writes the other end.
    vp.last_procsub = Some(spawn_sub(sub, code.clone(), Body::List(list)));
    Ok(format!("/dev/fd/{n}").into_bytes())
}

pub(crate) async fn warn(vp: &mut Vp, warnings: &[psh_syntax::Warning], line: impl Fn(u32) -> u32) {
    let saved = vp.line;
    for w in warnings {
        let (at, msg) = match w {
            psh_syntax::Warning::HereDocEof {
                at,
                start,
                delimiter,
                from,
            } => {
                let (l, s) = match from {
                    Some(f) => (line(*at) - line(*f) + 1, line(*start) - line(*f) + 1),
                    None => (line(*at), line(*start)),
                };
                (
                    l,
                    format!(
                        "warning: here-document at line {s} delimited by end-of-file (wanted `{}')",
                        String::from_utf8_lossy(delimiter)
                    ),
                )
            }
            psh_syntax::Warning::Unterminated { at, count } => (
                line(*at),
                format!(
                    "warning: command substitution: {count} unterminated here-document{}",
                    if *count == 1 { "" } else { "s" }
                ),
            ),
        };
        vp.line = at;
        vp.error(&msg).await;
    }
    vp.line = saved;
}

async fn body_error(vp: &Vp, code: &Code, e: &psh_syntax::ParseError, subst: Option<u32>) {
    let Some(subst) = subst else {
        vp.error(&e.message).await;
        return;
    };
    let line = code.line(e.span.start);
    let prefix = format!("{}: command substitution: line {line}: ", vp.msg_name());
    let mut msg = Vec::new();
    for l in e.message.split('\n') {
        msg.extend_from_slice(format!("{prefix}{l}\n").as_bytes());
    }
    if e.message
        .lines()
        .last()
        .is_some_and(|l| l.starts_with("syntax error near"))
    {
        let src = code.ast.source_bytes();
        let at = (e.span.start as usize).min(src.len());
        let from = src[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
            .max(subst as usize);
        let to = src[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(src.len(), |i| at + i);
        msg.extend_from_slice(prefix.as_bytes());
        msg.push(b'`');
        msg.extend_from_slice(&src[from..to]);
        msg.extend_from_slice(b"'\n");
    }
    vp.error_raw(&msg).await;
}

/// `` `text` ``: parsed when it runs, as bash does.
pub(crate) async fn command_subst_text(
    vp: &mut Vp,
    code: &Rc<Code>,
    text: &[u8],
    offset: u32,
) -> Result<(Vec<u8>, i32), Unwind> {
    crate::arith::gate(&vp.core, text);
    let aliases = vp.expand_aliases.then_some(&vp.aliases);
    let budget = crate::builtins::eval::budget(vp);
    match psh_syntax::parse_bytes_within(text, psh_syntax::Options::default(), aliases, budget) {
        Err(e) if e.memory.is_some() => Err(crate::builtins::eval::refuse(vp).await),
        Ok(ast) => {
            let root = ast.root();
            // The line table of the text itself, not of alias texts after it.
            let script = &ast.source_bytes()[..ast.script_len() as usize];
            let h = crate::sched::heap;
            let kept = ast.heap_bytes(h)
                + ast.source_info().heap_bytes(h)
                + crate::builtins::eval::line_bytes(script);
            let Some(kept) = crate::sched::Lease::of(&vp.core.sched, kept) else {
                return Err(crate::builtins::eval::refuse(vp).await);
            };
            let inner = Rc::new(Code {
                lines: Rc::new(psh_syntax::LineIndex::from_bytes(script)),
                ast: Arc::new(ast),
                // bash counts the body's lines from the line of the command it
                // runs in, not from where the backquote opens.
                line_base: vp.line.max(1) - 1,
                arith: Default::default(),
                flat: Default::default(),
                _held: Some((kept, Rc::new(crate::sched::Lease::new(&vp.core.sched)))),
            });
            warn(vp, inner.ast.warnings(), |o| inner.line(o)).await;
            subst(vp, inner, root).await
        }
        Err(e) => {
            // bash: `NAME: command substitution: line N: …`, N counted into the text.
            let start = (e.span.start as usize).min(text.len());
            let nl = text[..start].iter().filter(|&&b| b == b'\n').count() as u32;
            let msg = format!(
                "{}: command substitution: line {}: {}\n",
                vp.msg_name(),
                code.line(offset) + nl,
                e.message
            );
            vp.error_raw(msg.as_bytes()).await;
            vp.status = 2;
            Ok((Vec::new(), 2))
        }
    }
}
