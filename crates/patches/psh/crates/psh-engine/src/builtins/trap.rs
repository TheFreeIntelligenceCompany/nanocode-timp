//! `trap`, the traps the engine runs (EXIT, ERR, DEBUG, RETURN, signals) and the
//! signal table (D1283).
//!
//! Signal numbers are Linux's on every platform, as the goldens and `kill -l` show
//! them; hosts map them to the platform's own (`host::Signal`).

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::state::{R, Unwind, Vp};

use super::{out, s};

/// The signals by number, without `SIG`; 32 and 33 are not shown by bash.
const NAMES: [&str; 32] = [
    "", "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
    "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];
const RTMIN: i32 = 34;
const RTMAX: i32 = 64;

/// The name of a signal (`SIGHUP`, `SIGRTMIN+3`), or `None` for no signal.
pub(crate) fn signal_name(n: i32) -> Option<String> {
    if (1..32).contains(&n) {
        return Some(format!("SIG{}", NAMES[n as usize]));
    }
    if (RTMIN..=RTMAX).contains(&n) {
        let mid = RTMIN + (RTMAX - RTMIN) / 2;
        return Some(if n == RTMIN {
            "SIGRTMIN".into()
        } else if n == RTMAX {
            "SIGRTMAX".into()
        } else if n <= mid {
            format!("SIGRTMIN+{}", n - RTMIN)
        } else {
            format!("SIGRTMAX-{}", RTMAX - n)
        });
    }
    None
}

/// A signal by name (`INT`, `SIGINT`, `int`) or number.
pub(crate) fn signal_number(spec: &str) -> Option<i32> {
    if let Ok(n) = spec.parse::<i32>() {
        return signal_name(n).map(|_| n);
    }
    let up = spec.to_ascii_uppercase();
    let name = up.strip_prefix("SIG").unwrap_or(&up);
    if let Some(i) = NAMES.iter().position(|n| !n.is_empty() && *n == name) {
        return Some(i as i32);
    }
    (RTMIN..=RTMAX).find(|&n| signal_name(n).is_some_and(|s| s[3..] == *name))
}

/// What a trap is set on, in the order `trap -p` lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TrapKey {
    /// `EXIT` (signal 0).
    Exit,
    Signal(i32),
    Debug,
    Err,
    Return,
}

impl TrapKey {
    fn parse(spec: &[u8]) -> Option<TrapKey> {
        let spec = std::str::from_utf8(spec).ok()?;
        let up = spec.to_ascii_uppercase();
        Some(match up.as_str() {
            "EXIT" | "SIGEXIT" | "0" => TrapKey::Exit,
            "ERR" | "SIGERR" => TrapKey::Err,
            "DEBUG" | "SIGDEBUG" => TrapKey::Debug,
            "RETURN" | "SIGRETURN" => TrapKey::Return,
            _ => TrapKey::Signal(signal_number(spec)?),
        })
    }

    fn name(self) -> String {
        match self {
            TrapKey::Exit => "EXIT".into(),
            TrapKey::Err => "ERR".into(),
            TrapKey::Debug => "DEBUG".into(),
            TrapKey::Return => "RETURN".into(),
            TrapKey::Signal(n) => signal_name(n).unwrap_or_default(),
        }
    }
}

/// A trap: its command text (empty: ignore the signal), and whether it runs here. In a
/// subshell the parent's traps are still listed by `trap` (bash) but do not run, except
/// ignored signals and, with errtrace or functrace, ERR or DEBUG and RETURN.
#[derive(Clone, Debug)]
pub(crate) struct Trap {
    pub action: Rc<[u8]>,
    pub active: bool,
    pub held: Option<Rc<crate::sched::Lease>>,
}

/// A vproc's traps.
#[derive(Clone, Debug, Default)]
pub(crate) struct Traps {
    pub map: BTreeMap<TrapKey, Trap>,
    pub locked: u64,
    /// Traps a function call hid (DEBUG, RETURN, ERR): they do not run in the function
    /// but `trap` still lists them, as bash's are global.
    pub fn_hidden: BTreeMap<TrapKey, Trap>,
}

impl Traps {
    /// Whether any trap runs something or hooks commands: a signal that is only ignored
    /// (`trap '' SIG`, or ignored when the shell started, as SIGXFSZ is under any Python
    /// parent) runs nothing, so it keeps the fast paths (compiled loops, `now`) on.
    pub(crate) fn live(&self) -> bool {
        self.map
            .iter()
            .any(|(k, t)| !(matches!(k, TrapKey::Signal(_)) && t.action.is_empty()))
    }

    pub(crate) fn ignored_at_start(sigs: &[i32]) -> Traps {
        let mut t = Traps::default();
        for &sig in sigs.iter().filter(|s| (1..64).contains(*s)) {
            t.locked |= 1u64 << sig;
            t.map.insert(
                TrapKey::Signal(sig),
                Trap {
                    action: Rc::from(&b""[..]),
                    active: true,
                    held: None,
                },
            );
        }
        t
    }

    /// The trap `trap -p` shows for `key`: a hidden one counts when it ignores (bash
    /// lists `trap '' RETURN` in a function, not `trap 'echo r' RETURN`).
    fn listed(&self, key: TrapKey) -> Option<&Trap> {
        self.map
            .get(&key)
            .or_else(|| self.fn_hidden.get(&key).filter(|t| t.action.is_empty()))
    }

    /// The keys `trap` lists, in order.
    fn listed_keys(&self) -> Vec<TrapKey> {
        let mut keys: Vec<TrapKey> = self.map.keys().copied().collect();
        keys.extend(self.fn_hidden.keys().copied().filter(|k| self.listed(*k).is_some()));
        keys.sort();
        keys.dedup();
        keys
    }

    /// The action that runs for `key` here, if any.
    pub(crate) fn action(&self, key: TrapKey) -> Option<Rc<[u8]>> {
        self.map
            .get(&key)
            .filter(|t| t.active)
            .map(|t| t.action.clone())
    }

    /// The traps of a subshell (D1283).
    pub(crate) fn for_subshell(self: &Rc<Traps>, errtrace: bool, functrace: bool) -> Rc<Traps> {
        let keep = |k: TrapKey, t: &Trap| {
            t.action.is_empty()
                || (errtrace && k == TrapKey::Err)
                || (functrace && matches!(k, TrapKey::Debug | TrapKey::Return))
        };
        if self.map.iter().all(|(k, t)| !t.active || keep(*k, t)) {
            return self.clone();
        }
        let mut t = (**self).clone();
        for (k, trap) in t.map.iter_mut() {
            trap.active &= keep(*k, trap);
        }
        Rc::new(t)
    }
}

async fn run_text(vp: &mut Vp, key: TrapKey, action: &[u8]) -> R {
    let (tag, line_base) = match key {
        TrapKey::Exit => ("exit trap", 0),
        TrapKey::Signal(_) => ("trap", 0),
        TrapKey::Debug => ("debug trap", vp.line.saturating_sub(1)),
        TrapKey::Err => ("error trap", vp.line.saturating_sub(1)),
        TrapKey::Return => ("return trap", vp.line.saturating_sub(1)),
    };
    super::eval::run_text(vp, action, line_base, super::eval::Origin::Trap(tag)).await
}

/// Runs a trap action in this vproc with `$?` set to `status`, and restores `$?`
/// after it (D1283). `exit` in the action ends the shell as usual.
pub(crate) async fn run_action(
    vp: &mut Vp,
    key: TrapKey,
    action: &[u8],
    status: i32,
) -> Result<(), Unwind> {
    let saved_in = vp.in_trap;
    let saved_line = vp.line;
    let pipestatus = vp.vars.get("PIPESTATUS").cloned();
    vp.in_trap = Some(status);
    vp.status = status;
    vp.xtrace_level += 1;
    let r = run_text(vp, key, action).await;
    vp.xtrace_level -= 1;
    vp.in_trap = saved_in;
    vp.line = saved_line;
    vp.status = status;
    if let Some(v) = pipestatus {
        vp.vars.insert("PIPESTATUS", v);
    }
    match r {
        Ok(_) | Err(Unwind::Abort(_)) => Ok(()),
        Err(u) => Err(u),
    }
}

pub(crate) async fn run_action_status(vp: &mut Vp, key: TrapKey, action: &[u8], status: i32) -> R {
    let saved_in = vp.in_trap;
    let saved_line = vp.line;
    vp.in_trap = Some(status);
    vp.status = status;
    vp.xtrace_level += 1;
    let r = run_text(vp, key, action).await;
    vp.xtrace_level -= 1;
    let last = vp.status;
    vp.in_trap = saved_in;
    vp.line = saved_line;
    vp.status = status;
    match r {
        Ok(_) | Err(Unwind::Abort(_)) => Ok(last),
        Err(Unwind::Return(n)) => Ok(n),
        Err(u) => Err(u),
    }
}

/// The EXIT trap, when the (sub)shell ends with `status`: runs once; `exit N` inside it
/// gives the shell's status.
pub(crate) async fn exit_trap(vp: &mut Vp, status: i32) -> i32 {
    let Some(action) = vp.traps.action(TrapKey::Exit) else {
        return status;
    };
    Rc::make_mut(&mut vp.traps).map.remove(&TrapKey::Exit);
    match run_action(vp, TrapKey::Exit, &action, status).await {
        Err(Unwind::Exit(n)) => n,
        _ => status,
    }
}

/// Makes an EXIT trap inherited from the parent run when this subshell ends: a forked
/// simple command whose own expansion failed dies with the trap bash's child still holds.
pub(crate) fn arm_inherited_exit(vp: &mut Vp) {
    let inherited = vp.parent_exit
        && vp
            .traps
            .map
            .get(&TrapKey::Exit)
            .is_some_and(|t| !t.active && !t.action.is_empty());
    if inherited && let Some(t) = Rc::make_mut(&mut vp.traps).map.get_mut(&TrapKey::Exit) {
        t.active = true;
    }
}

/// The ERR trap after a failed command (the caller checked errexit's exemptions).
pub(crate) async fn err_trap(vp: &mut Vp, status: i32) -> Result<(), Unwind> {
    if vp.in_err_trap {
        return Ok(());
    }
    match vp.traps.action(TrapKey::Err) {
        Some(action) if !action.is_empty() => {
            vp.in_err_trap = true;
            let r = run_action(vp, TrapKey::Err, &action, status).await;
            vp.in_err_trap = false;
            r
        }
        _ => Ok(()),
    }
}

/// Runs the action of `key` if one is set: DEBUG unless DEBUG's action is running,
/// RETURN unless a trap is running.
pub(crate) async fn run_trap(vp: &mut Vp, key: TrapKey) -> Result<(), Unwind> {
    let debug = key == TrapKey::Debug;
    if (debug && vp.in_debug_trap) || (!debug && vp.in_trap.is_some()) {
        return Ok(());
    }
    match vp.traps.action(key) {
        Some(action) if !action.is_empty() => {
            let st = vp.status;
            vp.in_debug_trap |= debug;
            let r = run_action(vp, key, &action, st).await;
            if debug {
                vp.in_debug_trap = false;
            }
            r
        }
        _ => Ok(()),
    }
}

/// Traps a function call does not see (D1283): DEBUG and RETURN unless functrace, ERR
/// unless errtrace. Hidden on entry, restored on return unless the function set its own.
pub(crate) type Hidden = Vec<(TrapKey, Trap)>;

pub(crate) fn enter_function(vp: &mut Vp, traced: bool) -> Option<Hidden> {
    if vp.traps.map.is_empty() {
        return None;
    }
    let functrace = traced || vp.opts.get(crate::options::SetOpt::Functrace);
    let errtrace = vp.opts.get(crate::options::SetOpt::Errtrace);
    let hide = |k: &TrapKey| match k {
        TrapKey::Debug | TrapKey::Return => !functrace,
        TrapKey::Err => !errtrace,
        _ => false,
    };
    if !vp.traps.map.keys().any(hide) {
        return None;
    }
    let traps = Rc::make_mut(&mut vp.traps);
    let keys: Vec<TrapKey> = traps.map.keys().copied().filter(hide).collect();
    let mut hidden = Vec::new();
    for k in keys {
        if let Some(t) = traps.map.remove(&k) {
            traps.fn_hidden.insert(k, t.clone());
            hidden.push((k, t));
        }
    }
    Some(hidden)
}

/// After a function body: the RETURN trap the function sees, then the hidden traps come
/// back where the function did not set its own.
pub(crate) async fn leave_function(vp: &mut Vp, hidden: Option<Hidden>) -> Result<(), Unwind> {
    let r = run_trap(vp, TrapKey::Return).await;
    if let Some(hidden) = hidden {
        let traps = Rc::make_mut(&mut vp.traps);
        // A trap the function set itself replaced the hidden one; a reset did not.
        for (k, _) in hidden {
            if let Some(t) = traps.fn_hidden.remove(&k) {
                traps.map.entry(k).or_insert(t);
            }
        }
    }
    r
}

/// Signals the shell takes by default: they end it (with the EXIT trap) as `128+n`.
pub(crate) fn terminates(sig: i32) -> bool {
    !matches!(sig, 17 | 18 | 19 | 20 | 21 | 22 | 23 | 28)
}

/// Recomputes the signals the shell's traps need caught (`Core::update_catch`): the
/// trapped and ignored ones; every one for an EXIT trap (it runs when a signal ends the
/// shell), an interactive shell (it ignores or handles them) or a forked copy (it
/// ignores INT and QUIT, D1900). Only the shell's own vproc takes the process's
/// signals.
pub(crate) fn update_wants(vp: &Vp) {
    if !vp.top || !matches!(vp.sigs, crate::state::Sigs::Shell) {
        return;
    }
    let all = vp.opts.interactive || vp.core.forked.get().is_some();
    let mut wants = 0u64;
    for (k, t) in &vp.traps.map {
        if !t.active {
            continue;
        }
        match k {
            TrapKey::Signal(n) if (1..64).contains(n) => wants |= 1u64 << n,
            TrapKey::Exit => wants = u64::MAX,
            _ => {}
        }
    }
    vp.core.trap_wants.set(if all { u64::MAX } else { wants });
    vp.core.update_catch();
}

/// Whether the shell itself ignores `sig` when no trap is set: an interactive shell
/// ignores SIGTERM, as bash does, so `kill $$` does not end it.
pub(crate) fn shell_ignores(sig: i32, interactive: bool) -> bool {
    interactive && sig == crate::host::SIGTERM
}

/// Delivers pending signals to the shell (D1284): at a safepoint of the vproc that is
/// the shell itself. A trap runs its action; an ignored signal does nothing; otherwise
/// the default action ends the shell with `128+n` after the EXIT trap.
pub(crate) async fn take_signals(vp: &mut Vp) -> Result<(), Unwind> {
    if vp.in_trap.is_some() && !vp.signal_trap {
        return Ok(());
    }
    let shell = if vp.top { vp.sigs.take(&vp.core) } else { 0 };
    let pending = shell | vp.own_sigs.take();
    if pending == 0 {
        return Ok(());
    }
    if vp
        .traps
        .action(TrapKey::Signal(crate::host::SIGCHLD))
        .is_none_or(|a| a.is_empty())
    {
        vp.sigs.take_children(&vp.core);
    }
    for sig in 1..64 {
        if pending & (1u64 << sig) == 0 {
            continue;
        }
        match vp.traps.action(TrapKey::Signal(sig)) {
            Some(action) if action.is_empty() => {}
            Some(_) if sig == crate::host::SIGCHLD && vp.in_trap.is_some() => {
                vp.sigs.raise(&vp.core, sig);
            }
            Some(action) => {
                let runs = if sig == crate::host::SIGCHLD {
                    vp.sigs.take_children(&vp.core).max(1)
                } else {
                    1
                };
                if vp.depth >= vp.core.max_depth {
                    vp.error(&format!(
                        "trap: {}: maximum nesting level exceeded ({})",
                        signal_name(sig).unwrap_or_default(),
                        vp.core.max_depth
                    ))
                    .await;
                    continue;
                }
                let saved = std::mem::replace(&mut vp.signal_trap, true);
                vp.depth += 1;
                let mut r = Ok(());
                for _ in 0..runs {
                    let st = vp.status;
                    r = run_action(vp, TrapKey::Signal(sig), &action, st).await;
                    if r.is_ok() {
                        r = Box::pin(take_signals(vp)).await;
                    }
                    if r.is_err() {
                        break;
                    }
                }
                vp.depth -= 1;
                vp.signal_trap = saved;
                r?;
            }
            None if crate::signals::stops(sig)
                && let crate::state::Sigs::Nested(n) = &vp.sigs =>
            {
                n.clone().stop_until_cont(sig).await;
            }
            None if terminates(sig)
                && !shell_ignores(sig, vp.opts.interactive)
                && (sig != crate::host::SIGQUIT || vp.core.forked.get().is_some()) =>
            {
                vp.sigs.died_of(&vp.core, sig);
                return Err(Unwind::Exit(128 + sig));
            }
            None => {}
        }
    }
    Ok(())
}

const USAGE: &str = "trap: usage: trap [-Plp] [[action] signal_spec ...]";

pub(crate) async fn trap(vp: &mut Vp, args: &[Vec<u8>]) -> R {
    let mut i = 1;
    let (mut list, mut print, mut print_action) = (false, false, false);
    while let Some(a) = args.get(i) {
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() < 2 || a[0] != b'-' {
            break;
        }
        // `trap -1 …`? A negative number is not an option; bash takes `-` alone as reset.
        for &c in &a[1..] {
            match c {
                b'l' => list = true,
                b'p' => print = true,
                b'P' => print_action = true,
                _ => {
                    vp.error(&format!("trap: -{}: invalid option", c as char))
                        .await;
                    vp.error_raw(format!("{USAGE}\n").as_bytes()).await;
                    return Ok(2);
                }
            }
        }
        i += 1;
    }
    let rest = &args[i..];
    if list {
        return out(vp, "trap", &signal_list()).await;
    }
    if print_action {
        if rest.is_empty() {
            vp.error("trap: -P requires at least one signal name").await;
            return Ok(2);
        }
        let mut buf = Vec::new();
        let mut status = 0;
        for spec in rest {
            match TrapKey::parse(spec) {
                Some(k) => {
                    if let Some(t) = vp.traps.listed(k) {
                        buf.extend_from_slice(&t.action);
                        buf.push(b'\n');
                    }
                }
                None => {
                    status = invalid_spec(vp, spec).await;
                }
            }
        }
        let st = out(vp, "trap", &buf).await?;
        return Ok(if st != 0 { st } else { status });
    }
    if rest.is_empty() || print {
        // A compound background job ignores INT (bash's async subshell): listing traps
        // in the job's own shell records it as ignored from the start, so `trap` shows
        // it there and in subshells it starts after, and the job's programs keep it
        // ignored. A subshell inside the job lists nothing before that.
        let int = TrapKey::Signal(crate::host::SIGINT);
        if vp.job.is_some()
            && vp.job_shell
            && !vp.opts.get(crate::options::SetOpt::Monitor)
            && !vp.traps.map.contains_key(&int)
        {
            Rc::make_mut(&mut vp.traps).map.insert(
                int,
                Trap {
                    action: Rc::from(&b""[..]),
                    active: true,
                    held: None,
                },
            );
        }
        let mut buf = Vec::new();
        let mut status = 0;
        let keys: Vec<TrapKey> = if rest.is_empty() {
            vp.traps.listed_keys()
        } else {
            let mut keys = Vec::new();
            for spec in rest {
                match TrapKey::parse(spec) {
                    Some(k) => keys.push(k),
                    None => status = invalid_spec(vp, spec).await,
                }
            }
            keys
        };
        for k in keys {
            if let Some(t) = vp.traps.listed(k) {
                buf.extend_from_slice(b"trap -- ");
                buf.extend_from_slice(&single_quote(&t.action));
                buf.push(b' ');
                buf.extend_from_slice(k.name().as_bytes());
                buf.push(b'\n');
            }
        }
        let st = out(vp, "trap", &buf).await?;
        return Ok(if st != 0 { st } else { status });
    }
    // `trap SIG…` with a first operand that is a signal number resets; `trap - SIG…`
    // resets; otherwise the first operand is the action.
    let (action, specs): (Option<&[u8]>, &[Vec<u8>]) = if rest[0] == b"-" {
        (None, &rest[1..])
    } else if rest.len() == 1 {
        // A lone signal spec resets it (`trap EXIT`, `trap 2`).
        if TrapKey::parse(&rest[0]).is_some() {
            (None, rest)
        } else {
            vp.error_raw(format!("{USAGE}\n").as_bytes()).await;
            return Ok(2);
        }
    } else if std::str::from_utf8(&rest[0])
        .ok()
        .is_some_and(|s| s.parse::<u32>().is_ok())
    {
        (None, rest)
    } else {
        (Some(&rest[0]), &rest[1..])
    };
    let set = match action {
        Some(a) => Some(share(vp, a).await?),
        None => None,
    };
    let mut status = 0;
    let traps = Rc::make_mut(&mut vp.traps);
    // The first change in a subshell: the parent's traps that do not run here go.
    traps.map.retain(|_, t| t.active);
    let mut bad = Vec::new();
    for spec in specs {
        match TrapKey::parse(spec) {
            Some(TrapKey::Signal(n)) if traps.locked & (1u64 << n) != 0 => {}
            Some(k) => match &set {
                Some((a, held)) => {
                    traps.fn_hidden.remove(&k);
                    traps.map.insert(
                        k,
                        Trap {
                            action: a.clone(),
                            active: true,
                            held: held.clone(),
                        },
                    );
                }
                None => {
                    traps.map.remove(&k);
                }
            },
            None => bad.push(spec.clone()),
        }
    }
    if vp.top {
        let on = vp
            .traps
            .action(TrapKey::Signal(crate::host::SIGCHLD))
            .is_some_and(|a| !a.is_empty());
        vp.sigs.set_chld_trap(&vp.core, on);
    }
    update_wants(vp);
    for spec in bad {
        status = invalid_spec(vp, &spec).await;
    }
    Ok(status)
}

async fn share(vp: &Vp, a: &[u8]) -> Result<(Rc<[u8]>, Option<Rc<crate::sched::Lease>>), Unwind> {
    let found = vp
        .traps
        .map
        .values()
        .chain(vp.traps.fn_hidden.values())
        .find(|t| *t.action == *a);
    if let Some(t) = found {
        return Ok((t.action.clone(), t.held.clone()));
    }
    let bytes = crate::sched::heap(a.len() + 2 * size_of::<usize>());
    match crate::sched::Lease::of(&vp.core.sched, bytes) {
        Some(l) => Ok((Rc::from(a), Some(Rc::new(l)))),
        None => Err(super::eval::refuse(vp).await),
    }
}

async fn invalid_spec(vp: &Vp, spec: &[u8]) -> i32 {
    vp.error(&format!("trap: {}: invalid signal specification", s(spec)))
        .await;
    1
}

/// `'…'` with `'\''` for quotes, as `trap -p` prints actions.
fn single_quote(a: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in a {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

/// `trap -l`: ` 1) SIGHUP\t 2) SIGINT…`, five to a line.
fn signal_list() -> Vec<u8> {
    let nums: Vec<i32> = (1..32).chain(RTMIN..=RTMAX).collect();
    let mut buf = Vec::new();
    for (k, n) in nums.iter().enumerate() {
        buf.extend_from_slice(format!("{n:2}) {}", signal_name(*n).unwrap_or_default()).as_bytes());
        buf.push(if (k + 1) % 5 == 0 || k + 1 == nums.len() {
            b'\n'
        } else {
            b'\t'
        });
    }
    buf
}
