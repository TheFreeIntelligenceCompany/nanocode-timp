//! `eval` and `source`/`.`: run text as shell code in the current vproc.

use std::rc::Rc;
use std::sync::Arc;

use psh_syntax::{Budget, LineIndex, Options, Parser};

use crate::exec;
use crate::host::{FileKind, OpenOptions, error_text};
use crate::sched::{Lease, heap};
use crate::state::{Call, Code, R, Unwind, Vp};

use super::s;

/// Where text to run comes from, for messages about its syntax errors.
pub(crate) enum Origin {
    /// `NAME: eval: line N: …`
    Eval,
    /// `FILE: line N: …` (the file being sourced is already the message name).
    File,
    Trap(&'static str),
}

pub(crate) fn budget(vp: &Vp) -> Option<Budget> {
    Some(Budget {
        bytes: usize::try_from(vp.core.sched.headroom()).unwrap_or(usize::MAX),
        heap,
    })
}

pub(crate) async fn refuse(vp: &Vp) -> Unwind {
    let over = usize::try_from(vp.core.sched.headroom()).unwrap_or(usize::MAX);
    drop(Lease::of(&vp.core.sched, over.saturating_add(1)));
    crate::sched::checkpoint(&vp.core.sched).await;
    Unwind::Abort(1)
}

pub(crate) fn line_bytes(text: &[u8]) -> usize {
    heap(LineIndex::count(text) * size_of::<u32>())
}

/// Parses and runs `text` one top-level command line at a time, as the script itself
/// is run: a syntax error stops at that line (status 2) after the lines before it ran.
/// `line_base` is added to line numbers. Returns the status of the last command run (0
/// for none).
pub(crate) async fn run_text(vp: &mut Vp, text: &[u8], line_base: u32, origin: Origin) -> R {
    crate::arith::gate(&vp.core, text);
    let lines_held = line_bytes(text);
    let Some(held) = Lease::of(&vp.core.sched, lines_held.saturating_add(heap(text.len()))) else {
        return Err(refuse(vp).await);
    };
    let lines = Rc::new(LineIndex::from_bytes(text));
    let mut parser = Parser::from_bytes(text, Options::default());
    held.set(lines_held + parser.heap_bytes(heap));
    let held = Rc::new(held);
    let mut status = 0;
    loop {
        // Aliases expand with the table as it is when each line is read, and so do
        // extglob, `set -v` and `set -n`, as for the script itself (D1280).
        parser.set_aliases(vp.expand_aliases.then_some(&vp.aliases));
        parser.set_options(crate::options::parser_options(&vp.opts));
        parser.set_budget(budget(vp));
        let start = parser.offset();
        let Some(chunk) = parser.next_chunk() else {
            break;
        };
        held.set(lines_held + parser.heap_bytes(heap));
        let kept = match &chunk {
            Err(e) if e.memory.is_some() => return Err(refuse(vp).await),
            Err(_) => None,
            Ok(ast) => match Lease::of(&vp.core.sched, parser.chunk_bytes(ast, heap)) {
                Some(lease) => Some(lease),
                None => return Err(refuse(vp).await),
            },
        };
        if vp.opts.get(crate::options::SetOpt::Verbose) {
            let end = parser.offset().min(text.len());
            vp.error_raw(&text[start..end]).await;
        }
        let warnings = match &chunk {
            Ok(ast) => ast.warnings(),
            Err(e) => &e.warnings[..],
        };
        exec::warn(vp, warnings, |o| lines.line(o) + line_base).await;
        match chunk {
            Ok(_) if vp.opts.get(crate::options::SetOpt::Noexec) => {}
            Ok(ast) => {
                let root = ast.root();
                let code = Rc::new(Code {
                    ast: Arc::new(ast),
                    lines: lines.clone(),
                    line_base,
                    arith: Default::default(),
                    flat: Default::default(),
                    _held: kept.map(|lease| (lease, held.clone())),
                });
                status = match exec::run_list(vp, &code, root).await {
                    Err(Unwind::Abort(st)) if vp.top => st,
                    r => r?,
                };
                vp.status = status;
            }
            Err(e) => {
                let line = crate::parse_error_line(&lines, &e, text) + line_base;
                let prefix = match origin {
                    Origin::Eval => format!("{}: eval: line {line}: ", vp.msg_name()),
                    Origin::File => format!("{}: line {line}: ", vp.msg_name()),
                    Origin::Trap(tag) => format!("{}: {tag}: line {line}: ", vp.msg_name()),
                };
                let errexit = vp.opts.get(crate::options::SetOpt::Errexit) && !vp.no_errexit;
                let mut msg = Vec::new();
                let message = match errexit {
                    true => e.message.split('\n').next().unwrap_or_default(),
                    false => &e.message,
                };
                for l in message.split('\n') {
                    msg.extend_from_slice(format!("{prefix}{l}\n").as_bytes());
                }
                if errexit {
                    vp.error_raw(&msg).await;
                    return Err(Unwind::Exit(2));
                }
                if e.message
                    .lines()
                    .last()
                    .is_some_and(|l| l.starts_with("syntax error near"))
                {
                    let n = (line - line_base) as usize;
                    let l = text.split(|&b| b == b'\n').nth(n - 1).unwrap_or(b"");
                    msg.extend_from_slice(prefix.as_bytes());
                    msg.push(b'`');
                    msg.extend_from_slice(l.strip_suffix(b"\r").unwrap_or(l));
                    msg.extend_from_slice(b"'\n");
                }
                vp.error_raw(&msg).await;
                // A syntax error inside `$(…)` in eval text ends the shell with
                // status 127 in bash.
                if e.in_comsub && matches!(origin, Origin::Eval) {
                    return Err(Unwind::Exit(127));
                }
                if e.resume.is_some() && !vp.opts.get(crate::options::SetOpt::Posix) {
                    status = 1;
                    vp.status = status;
                    continue;
                }
                return Ok(2);
            }
        }
    }
    Ok(status)
}

pub(super) async fn eval(vp: &mut Vp, args: &[Vec<u8>]) -> R {
    let mut rest = &args[1..];
    match rest.first() {
        Some(a) if a == b"--" => rest = &rest[1..],
        Some(a) if a.len() > 1 && a[0] == b'-' => {
            vp.error(&format!("eval: {}: invalid option", s(&a[..2])))
                .await;
            vp.error_raw(b"eval: usage: eval [arg ...]\n").await;
            return Ok(2);
        }
        _ => {}
    }
    let len = rest
        .iter()
        .map(|a| a.len() + 1)
        .fold(1, usize::saturating_add);
    let Some(_held) = Lease::of(&vp.core.sched, heap(len)) else {
        return Err(refuse(vp).await);
    };
    // Ends with a newline, as bash's eval text does: an unexpected end of file is
    // reported on the line after the last.
    let mut text = Vec::with_capacity(len);
    for (k, a) in rest.iter().enumerate() {
        if k > 0 {
            text.push(b' ');
        }
        text.extend_from_slice(a);
    }
    // A backslash that ends the text stays a backslash (`eval 'echo x\'`): bash's
    // newline after it does not make a line continuation.
    if !crate::ends_with_backslash(&text) {
        text.push(b'\n');
    }
    let line_base = vp.line.saturating_sub(1);
    // `set -x` shows one more `+` inside eval (D1285).
    vp.xtrace_level += 1;
    vp.cmd_name = Some(crate::state::CmdName::Builtin("eval"));
    let r = run_text(vp, &text, line_base, Origin::Eval).await;
    vp.xtrace_level -= 1;
    r
}

/// `source FILE [ARGS]` and `. FILE [ARGS]`.
pub(super) async fn source(vp: &mut Vp, args: &[Vec<u8>]) -> R {
    let name = s(&args[0]).into_owned();
    let usage = format!("{name}: usage: {name} filename [arguments]\n");
    let mut i = 1;
    let mut search: Option<Vec<u8>> = None;
    while let Some(a) = args.get(i) {
        if a == b"--" {
            i += 1;
            break;
        }
        if a.len() < 2 || a[0] != b'-' {
            break;
        }
        if a == b"-p" {
            let Some(p) = args.get(i + 1) else {
                vp.error(&format!("{name}: -p: option requires an argument"))
                    .await;
                vp.error_raw(usage.as_bytes()).await;
                return Ok(2);
            };
            search = Some(p.clone());
            i += 2;
            continue;
        }
        vp.error(&format!("{name}: {}: invalid option", s(&a[..2])))
            .await;
        vp.error_raw(usage.as_bytes()).await;
        return Ok(2);
    }
    let Some(file) = args.get(i) else {
        vp.error(&format!("{name}: filename argument required"))
            .await;
        vp.error_raw(usage.as_bytes()).await;
        return Ok(2);
    };
    if vp.opts.restricted && file.contains(&b'/') {
        vp.error(&format!("{name}: {}: restricted", s(file))).await;
        return Ok(1);
    }
    let path = match find_file(vp, file, search.as_deref()).await {
        Some(p) => p,
        None => {
            vp.error(&format!("{}: No such file or directory", s(file)))
                .await;
            vp.bad_assign = true;
            return Ok(1);
        }
    };
    let text = match read_file(vp, &path).await {
        Ok(t) => t,
        Err(None) => {
            vp.error(&format!("{name}: {}: is a directory", s(file)))
                .await;
            vp.bad_assign = true;
            return Ok(1);
        }
        Err(Some(msg)) => {
            vp.error(&format!("{}: {msg}", s(file))).await;
            vp.bad_assign = true;
            return Ok(1);
        }
    };

    let Some(_held) = Lease::of(&vp.core.sched, heap(text.capacity())) else {
        return Err(refuse(vp).await);
    };
    let new_args = (args.len() > i + 1).then(|| args[i + 1..].to_vec());
    let saved_args = match new_args {
        Some(a) => {
            let held = crate::sched::Lease::new(&vp.core.sched);
            held.set(crate::state::args_bytes(a.capacity(), &a));
            Some((
                std::mem::replace(&mut vp.args, a),
                std::mem::replace(&mut vp.args_held, held),
            ))
        }
        None => None,
    };
    let _call = crate::sched::Lease::new(&vp.core.sched);
    _call.set(
        crate::state::args_bytes(args.len() - i, &args[i..])
            .saturating_add(size_of::<Call>())
            .saturating_add(crate::sched::heap(file.len())),
    );
    let line = vp.line;
    vp.calls.push(Call {
        func: "source".into(),
        source: s(file).into_owned(),
        line,
        sourced: true,
        // `BASH_ARGV` records `source`'s own arguments: the file and what follows.
        args: args[i..].to_vec(),
    });
    vp.cmd_name = Some(crate::state::CmdName::Builtin(match args[0].as_slice() {
        b"." => ".",
        _ => "source",
    }));
    // Without functrace a sourced file runs without the DEBUG trap, which comes back
    // after it unless the file set its own (bash).
    let functrace = vp.opts.get(crate::options::SetOpt::Functrace);
    let debug = match functrace {
        true => None,
        false => vp
            .traps
            .map
            .get(&super::trap::TrapKey::Debug)
            .filter(|t| t.active && !t.action.is_empty())
            .cloned(),
    };
    if debug.is_some() {
        Rc::make_mut(&mut vp.traps)
            .map
            .remove(&super::trap::TrapKey::Debug);
    }
    vp.xtrace_level += 1;
    let r = Box::pin(run_text(vp, &text, 0, Origin::File)).await;
    vp.xtrace_level -= 1;
    vp.calls.pop();
    vp.line = line;
    if let Some((a, held)) = saved_args {
        vp.args = a;
        vp.args_held = held;
    }
    // After `return`, the RETURN trap's `$?` is the status before it, as in a function.
    let returned = matches!(r, Err(Unwind::Return(_)));
    let r = match r {
        Err(Unwind::Return(st)) => Ok(st),
        r => r,
    };
    // The RETURN trap runs when a sourced file finishes (D1283), still without the
    // DEBUG trap it hid.
    let mut ran = Ok(());
    if let Ok(st) = r
        && vp.traps.live()
    {
        if !returned {
            vp.status = st;
        }
        ran = Box::pin(super::trap::run_trap(vp, super::trap::TrapKey::Return))
            .await
            .map(|_| ());
    }
    if let Some(t) = debug {
        let traps = Rc::make_mut(&mut vp.traps);
        if !traps.fn_hidden.contains_key(&super::trap::TrapKey::Debug) {
            traps.map.entry(super::trap::TrapKey::Debug).or_insert(t);
        }
    }
    ran?;
    r
}

/// The file `source` reads: a name with a slash as it is; else the first regular file
/// of that name in `PATH` (or `-p`'s list), then the current directory.
async fn find_file(vp: &Vp, file: &[u8], search: Option<&[u8]>) -> Option<Vec<u8>> {
    if file.contains(&b'/') {
        return Some(vp.abs_path(file));
    }
    let path = match search {
        Some(p) => Some(p.to_vec()),
        None => vp.var("PATH").map(<[u8]>::to_vec),
    };
    if let Some(path) = path {
        for dir in vp.host().path_entries(&path) {
            let dir = &dir[..];
            let mut cand = if dir.is_empty() {
                vp.cwd.clone()
            } else {
                vp.abs_path(dir)
            };
            if cand.last() != Some(&b'/') {
                cand.push(b'/');
            }
            cand.extend_from_slice(file);
            if let Ok(m) = vp.host().stat(&cand, true).await
                && m.kind != FileKind::Dir
            {
                return Some(cand);
            }
        }
    }
    // `-p` replaces the search entirely; without it the cwd comes last.
    if search.is_some() {
        return None;
    }
    let cand = vp.abs_path(file);
    match vp.host().stat(&cand, true).await {
        Ok(_) => Some(cand),
        Err(_) => None,
    }
}

/// The whole file; `Err(None)` for a directory. `/dev/stdin` and `/dev/fd/N` are the
/// vproc's own descriptors (`source /dev/stdin <<EOF`).
async fn read_file(vp: &Vp, path: &[u8]) -> Result<Vec<u8>, Option<String>> {
    let fd = match crate::exec::dev_fd(path) {
        Some(n) => crate::exec::open_dev_fd(vp, n, OpenOptions::read())
            .await
            .ok_or_else(|| Some("Bad file descriptor".to_string()))?
            .map_err(|e| Some(error_text(&e)))?,
        None => {
            if let Ok(m) = vp.host().stat(path, true).await
                && m.kind == FileKind::Dir
            {
                return Err(None);
            }
            let f = vp
                .host()
                .open(path, OpenOptions::read())
                .await
                .map_err(|e| Some(error_text(&e)))?;
            Rc::new(crate::fd::FdObj::File(f))
        }
    };
    let mut out = Vec::new();
    fd.read_to_end(&vp.core.sched, &mut out)
        .await
        .map_err(|e| Some(error_text(&e)))?;
    Ok(out)
}
