//! Word expansion: brace expansion, tilde, parameters, command substitution, word
//! splitting on `IFS`, pathname expansion and quote removal (bash manual, "Shell
//! Expansions"), over the parser's word parts.
//!
//! The expander appends to [`Fields`]: quoted text, unquoted literal text and unquoted
//! expansion results are told apart there, because only the last are split, and only
//! unquoted text keeps its pattern chars for globbing.

use std::rc::Rc;

use psh_syntax::{
    Brace, CaseKind, DefaultKind, ParamName, ParamOp, ParamPrefix, Part, ReplaceKind, Subscript,
    Word, WordPart,
};

use crate::exec;
use crate::options::{SetOpt, Shopt};
use crate::pattern::{self, Pattern, ReplaceMode};
use crate::sched::{Lease, LocalBoxFuture, heap};
use crate::state::{Code, Unwind, Vp, is_name};

/// One field under construction.
#[derive(Clone, Default, Debug)]
pub(crate) struct Field {
    /// The text after quote removal.
    pub text: Vec<u8>,
    /// The same as a pattern: quoted pattern chars escaped with a backslash.
    pub pat: Vec<u8>,
    /// It has unquoted pattern chars.
    pub glob: bool,
    started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pending {
    None,
    /// IFS whitespace was seen after text: the next text starts a new field.
    Ws,
    /// A non-whitespace IFS char ended the field.
    Delim,
}

/// The fields of the words being expanded.
pub(crate) struct Fields {
    lease: Lease,
    held: usize,
    pub out: Vec<Field>,
    cur: Field,
    pending: Pending,
    ifs: Vec<u8>,
    /// Multibyte chars of IFS (UTF-8 locale): delimiters as a whole, not by byte.
    ifs_mb: Vec<Vec<u8>>,
    /// Word splitting applies (command words); off for assignments, redirection
    /// targets, here-strings, patterns.
    split: bool,
    /// The status of the last command substitution, for `$?` after an assignment-only
    /// command.
    pub subst_status: Option<i32>,
    /// A `patsub_replacement` replacement: quoting escapes only `\` and `&` (D1325).
    rep: bool,
    /// An assignment value: operands (`x=${u-~:~}`) get its tilde rules.
    assign: bool,
    /// Only the text is wanted (`expand_single`: one string, no globbing): the fields'
    /// patterns are not built. Escaping a long value into one was most of the time of
    /// `s="$s$i,"` in a loop.
    text_only: bool,
    word: psh_syntax::Span,
    extglob: bool,
    /// The piece being expanded is followed by an expansion or quoted text: a tilde
    /// prefix running to its end is not one (`~$x`, `~"/a"` are literal, bash).
    tilde_cut: bool,
    /// A declaration builtin's `name=value` argument: its value starts after the `=`.
    decl: bool,
}

fn is_ifs_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

impl Fields {
    fn shown<'a>(&self, code: &'a Code, part: &'a [u8]) -> &'a [u8] {
        match self.word.end > self.word.start {
            true => code.ast.bytes(self.word),
            false => part,
        }
    }

    pub(crate) fn new(vp: &Vp, split: bool) -> Fields {
        let mut ifs = match vp.var("IFS") {
            Some(v) => v.to_vec(),
            None => b" \t\n".to_vec(),
        };
        let mut ifs_mb = Vec::new();
        if ifs.iter().any(|&b| b >= 0x80) && vp.utf8() {
            let (units, offs) = pattern::units(&ifs, true);
            let mut single = Vec::new();
            for (i, _) in units.iter().enumerate() {
                let ch = &ifs[offs[i]..offs[i + 1]];
                if ch.len() == 1 {
                    single.push(ch[0]);
                } else {
                    ifs_mb.push(ch.to_vec());
                }
            }
            ifs = single;
        }
        Fields {
            lease: Lease::new(&vp.core.sched),
            held: 0,
            out: Vec::new(),
            cur: Field::default(),
            pending: Pending::None,
            ifs,
            ifs_mb,
            split,
            subst_status: None,
            rep: false,
            assign: false,
            text_only: false,
            word: psh_syntax::Span::default(),
            extglob: vp.opts.shopt(Shopt::Extglob),
            tilde_cut: false,
            decl: false,
        }
    }

    fn hold(&mut self, len: usize) -> bool {
        let len = match self.text_only {
            true => len,
            false => len.saturating_mul(2),
        };
        if !self.lease.grow(len) {
            return false;
        }
        self.held += len;
        true
    }

    fn counted(&mut self) {
        let now = heap(self.cur.text.capacity()) + heap(self.cur.pat.capacity());
        let was = std::mem::replace(&mut self.held, now);
        self.lease.set(self.lease.bytes() - was + now);
    }

    fn drop_cur(&mut self) {
        self.cur = Field::default();
        let was = std::mem::take(&mut self.held);
        self.lease.set(self.lease.bytes() - was);
    }

    fn push_cur(&mut self) -> bool {
        let f = std::mem::take(&mut self.cur);
        let held = std::mem::take(&mut self.held);
        let mut now = heap(f.text.capacity()) + heap(f.pat.capacity());
        let cap = self.out.capacity();
        if self.out.len() == cap && cap > 0 {
            let more = heap(2 * cap * size_of::<Field>()) - heap(cap * size_of::<Field>());
            if !self.lease.grow(more) {
                self.lease.set(self.lease.bytes() - held);
                return false;
            }
            self.out.reserve_exact(cap);
        }
        let before = heap(self.out.capacity() * size_of::<Field>());
        self.out.push(f);
        now += heap(self.out.capacity() * size_of::<Field>()) - before;
        match now.checked_sub(held) {
            Some(more) => self.lease.grow(more),
            None => {
                self.lease.set(self.lease.bytes() - (held - now));
                true
            }
        }
    }

    fn begin(&mut self) -> bool {
        let ok = match self.pending {
            Pending::Ws => self.push_cur(),
            Pending::Delim | Pending::None => true,
        };
        self.pending = Pending::None;
        ok
    }

    /// Quoted text: no splitting, no globbing; even empty, it makes a field.
    pub(crate) fn quoted(&mut self, s: &[u8]) {
        if !self.begin() || !self.hold(s.len()) {
            return;
        }
        self.cur.text.extend_from_slice(s);
        if self.text_only {
        } else if self.rep {
            for &b in s {
                if b == b'\\' || b == b'&' {
                    self.cur.pat.push(b'\\');
                }
                self.cur.pat.push(b);
            }
        } else {
            pattern::escape(s, &mut self.cur.pat);
        }
        self.cur.started = true;
        self.counted();
    }

    /// Unquoted text from the source: not split, but its pattern chars are live.
    pub(crate) fn literal(&mut self, s: &[u8]) {
        if !self.begin() || !self.hold(s.len()) {
            return;
        }
        self.cur.text.extend_from_slice(s);
        if !self.text_only {
            self.cur.pat.extend_from_slice(s);
            if pattern::has_glob_chars_ext(s, self.extglob) {
                self.cur.glob = true;
            }
        }
        self.cur.started = true;
        self.counted();
    }

    /// An extglob group (D1321): its text and its pattern, never split.
    pub(crate) fn pattern(&mut self, text: &[u8], pat: &[u8]) {
        if !self.begin() || !self.hold(text.len().max(pat.len())) {
            return;
        }
        self.cur.text.extend_from_slice(text);
        if !self.text_only {
            self.cur.pat.extend_from_slice(pat);
            self.cur.glob = true;
        }
        self.cur.started = true;
        self.counted();
    }

    /// The unquoted result of an expansion: split on IFS, pattern chars live.
    pub(crate) fn unquoted(&mut self, s: &[u8]) {
        if !self.split {
            if !s.is_empty() {
                self.literal(s);
            }
            return;
        }
        if !self.hold(s.len()) {
            return;
        }
        let mut i = 0;
        while i < s.len() {
            let b = s[i];
            i += 1;
            if b >= 0x80
                && let Some(mb) = self.ifs_mb.iter().find(|m| s[i - 1..].starts_with(m))
            {
                i += mb.len() - 1;
                if !self.push_cur() || !self.hold(s.len() - i) {
                    return;
                }
                self.pending = Pending::Delim;
                continue;
            }
            if self.ifs.contains(&b) {
                if is_ifs_ws(b) {
                    if self.pending == Pending::None && self.cur.started {
                        self.pending = Pending::Ws;
                    }
                } else {
                    if !self.push_cur() || !self.hold(s.len() - i) {
                        return;
                    }
                    self.pending = Pending::Delim;
                }
                continue;
            }
            if self.pending == Pending::Ws && (!self.begin() || !self.hold(s.len() - i + 1)) {
                return;
            }
            self.pending = Pending::None;
            self.cur.text.push(b);
            self.cur.pat.push(b);
            if matches!(b, b'*' | b'?' | b'[')
                || (self.extglob && matches!(b, b'+' | b'@' | b'!') && s.get(i) == Some(&b'('))
            {
                self.cur.glob = true;
            }
            self.cur.started = true;
        }
        self.counted();
    }

    /// Between the elements of `$@`: a new field.
    fn field_break(&mut self, quoted: bool) {
        if !self.split {
            self.quoted(b" ");
            return;
        }
        if quoted {
            self.begin();
            self.push_cur();
        } else {
            if self.pending == Pending::Ws || (self.pending == Pending::None && self.cur.started) {
                self.push_cur();
            } else {
                self.drop_cur();
            }
            self.pending = Pending::None;
        }
    }

    /// Ends a word.
    pub(crate) fn finish_word(&mut self) {
        match self.pending {
            Pending::Ws => {
                self.push_cur();
            }
            Pending::Delim => self.drop_cur(),
            Pending::None => {
                if self.cur.started {
                    self.push_cur();
                } else {
                    self.drop_cur();
                }
            }
        }
        self.pending = Pending::None;
    }

    pub(crate) fn texts(self) -> (Vec<Vec<u8>>, Lease) {
        let texts: Vec<Vec<u8>> = self.out.into_iter().map(|f| f.text).collect();
        let bytes = heap(texts.capacity() * size_of::<Vec<u8>>())
            + texts.iter().map(|t| heap(t.capacity())).sum::<usize>();
        self.lease.set(bytes);
        (texts, self.lease)
    }

    /// All fields joined with spaces (for contexts that want one string).
    pub(crate) fn joined(&mut self) -> Vec<u8> {
        // One field, the usual case: its text as it is, not a copy.
        if let [only] = self.out.as_mut_slice() {
            return std::mem::take(&mut only.text);
        }
        let mut out = Vec::new();
        for (i, f) in self.out.iter().enumerate() {
            if i > 0 {
                out.push(b' ');
            }
            out.extend_from_slice(&f.text);
        }
        out
    }
}

/// A piece of a brace-expanded word: a part of the source, or text a sequence
/// expression produced (unquoted literal).
enum Piece<'a> {
    Part(&'a WordPart),
    Text(Vec<u8>),
    Var(Vec<u8>),
}

/// Brace expansion of a word into piece lists (one per resulting word).
fn brace_expand<'a>(code: &'a Code, parts: &'a [WordPart]) -> Vec<Vec<Piece<'a>>> {
    let mut results: Vec<Vec<Piece<'a>>> = vec![Vec::new()];
    let mut braced = false;
    for part in parts {
        match &part.kind {
            Part::Brace(b) => {
                braced = true;
                let alts: Vec<Vec<Piece<'a>>> = match &**b {
                    Brace::Alts(words) => words
                        .iter()
                        .flat_map(|w| brace_expand(code, &w.parts))
                        .collect(),
                    Brace::Seq { start, end, step } => {
                        let s = code.ast.text(*start);
                        let e = code.ast.text(*end);
                        let st = step.map(|sp| code.ast.text(sp));
                        match seq(s, e, st) {
                            Some(items) => {
                                items.into_iter().map(|t| vec![Piece::Text(t)]).collect()
                            }
                            None => vec![vec![Piece::Text(code.ast.bytes(part.span).to_vec())]],
                        }
                    }
                };
                // A brace first in its word ({1..20000}): the alternatives are the
                // results, without a copy of each.
                if results.len() == 1 && results[0].is_empty() {
                    results = alts;
                    continue;
                }
                let mut next = Vec::with_capacity(results.len() * alts.len());
                for prefix in &results {
                    for alt in &alts {
                        let mut v: Vec<Piece<'a>> = prefix.iter().map(clone_piece).collect();
                        v.extend(alt.iter().map(clone_piece));
                        next.push(v);
                    }
                }
                results = next;
            }
            _ => {
                for r in &mut results {
                    r.push(Piece::Part(part));
                }
            }
        }
    }
    if braced {
        for r in &mut results {
            join_names(code, r);
        }
    }
    results
}

fn brace_size(code: &Code, parts: &[WordPart]) -> (usize, usize) {
    let add = |(w, p): (usize, usize), (aw, ap): (usize, usize)| {
        (w.saturating_add(aw), p.saturating_add(ap))
    };
    let mut words = 1usize;
    let mut pieces = 0usize;
    for part in parts {
        let (w, p) = match &part.kind {
            Part::Brace(b) => match &**b {
                Brace::Alts(alts) => alts
                    .iter()
                    .map(|w| brace_size(code, &w.parts))
                    .fold((0, 0), add),
                Brace::Seq { start, end, step } => {
                    let st = step.map(|sp| code.ast.text(sp));
                    let n =
                        seq(code.ast.text(*start), code.ast.text(*end), st).map_or(1, |s| s.len());
                    (n, n)
                }
            },
            _ => (1, 1),
        };
        pieces = pieces
            .saturating_mul(w)
            .saturating_add(words.saturating_mul(p));
        words = words.saturating_mul(w);
    }
    (words, pieces)
}

async fn brace_built<'a>(vp: &Vp, code: &'a Code, parts: &'a [WordPart]) -> Vec<Vec<Piece<'a>>> {
    if parts.iter().any(|p| matches!(p.kind, Part::Brace(_))) {
        let (words, pieces) = brace_size(code, parts);
        let bytes = words
            .saturating_mul(size_of::<Vec<Piece>>())
            .saturating_add(pieces.saturating_mul(size_of::<Piece>()));
        built(vp, bytes).await;
    }
    brace_expand(code, parts)
}

fn clone_piece<'a>(p: &Piece<'a>) -> Piece<'a> {
    match p {
        Piece::Part(p) => Piece::Part(p),
        Piece::Text(t) => Piece::Text(t.clone()),
        Piece::Var(n) => Piece::Var(n.clone()),
    }
}

fn join_names(code: &Code, pieces: &mut Vec<Piece<'_>>) {
    if let Some(Piece::Part(p)) = pieces.first()
        && matches!(p.kind, Part::Lit)
        && code.ast.bytes(p.span).first() == Some(&b'~')
    {
        let mut tilde = code.ast.bytes(p.span).to_vec();
        while let Some(next) = pieces.get(1) {
            match next {
                Piece::Part(p) if matches!(p.kind, Part::Lit) => {
                    tilde.extend_from_slice(code.ast.bytes(p.span));
                }
                Piece::Text(t) => tilde.extend_from_slice(t),
                _ => break,
            }
            pieces.remove(1);
        }
        pieces[0] = Piece::Text(tilde);
    }
    let name_char = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut i = 0;
    while i + 1 < pieces.len() {
        let joins = match &pieces[i + 1] {
            Piece::Part(p) if matches!(p.kind, Part::Lit) => {
                code.ast.bytes(p.span).first().is_some_and(name_char)
            }
            Piece::Text(t) => t.first().is_some_and(name_char),
            _ => false,
        };
        if !joins {
            i += 1;
            continue;
        }
        let mut name = match &mut pieces[i] {
            Piece::Var(n) => std::mem::take(n),
            Piece::Part(WordPart {
                kind: Part::Param(p),
                ..
            }) if !p.braced && p.name == ParamName::Var => code.ast.bytes(p.name_span).to_vec(),
            _ => {
                i += 1;
                continue;
            }
        };
        while let Some(next) = pieces.get(i + 1) {
            let text = match next {
                Piece::Part(p) if matches!(p.kind, Part::Lit) => code.ast.bytes(p.span),
                Piece::Text(t) => t.as_slice(),
                _ => break,
            };
            let n = text.iter().take_while(|b| name_char(b)).count();
            if n == 0 {
                break;
            }
            name.extend_from_slice(&text[..n]);
            if n < text.len() {
                pieces[i + 1] = Piece::Text(text[n..].to_vec());
                break;
            }
            pieces.remove(i + 1);
        }
        pieces[i] = Piece::Var(name);
        i += 1;
    }
}

/// `{x..y[..step]}` with integers or single chars.
fn seq(start: &str, end: &str, step: Option<&str>) -> Option<Vec<Vec<u8>>> {
    // i128, so that steps and ends at the edges of i64 cannot overflow.
    let step_n: i128 = match step {
        // bash leaves a step of i64::MIN (which has no absolute value) unexpanded.
        Some(s) => s.parse::<i64>().ok().filter(|&n| n != i64::MIN)?.into(),
        None => 1,
    };
    let step_abs = step_n.abs().max(1);
    if let (Ok(a), Ok(b)) = (start.parse::<i64>(), end.parse::<i64>()) {
        let (a, b) = (i128::from(a), i128::from(b));
        // Zero padding when either end has a leading zero.
        let pad = |s: &str| {
            let d = s.trim_start_matches('-');
            d.len() > 1 && d.starts_with('0')
        };
        let width = if pad(start) || pad(end) {
            start.len().max(end.len())
        } else {
            0
        };
        let mut out = Vec::new();
        let mut i = a;
        loop {
            if (a <= b && i > b) || (a > b && i < b) {
                break;
            }
            let s = if width > 0 {
                if i < 0 {
                    format!("-{:0w$}", -i, w = width - 1)
                } else {
                    format!("{:0w$}", i, w = width)
                }
            } else {
                i.to_string()
            };
            out.push(s.into_bytes());
            if out.len() > 1_000_000 {
                return None;
            }
            i = if a <= b { i + step_abs } else { i - step_abs };
        }
        return Some(out);
    }
    let (a, b) = (start.as_bytes(), end.as_bytes());
    if a.len() == 1 && b.len() == 1 && a[0].is_ascii_alphabetic() && b[0].is_ascii_alphabetic() {
        let (a, b) = (i128::from(a[0]), i128::from(b[0]));
        let mut out = Vec::new();
        let mut i = a;
        loop {
            if (a <= b && i > b) || (a > b && i < b) {
                break;
            }
            // bash rescans the generated text, so a backslash quotes nothing and is
            // removed, leaving an empty word ({Z..a}).
            out.push(if i == i128::from(b'\\') { Vec::new() } else { vec![i as u8] });
            i = if a <= b { i + step_abs } else { i - step_abs };
        }
        return Some(out);
    }
    None
}

/// A for loop's word list when it is one brace sequence of plain integers
/// ({1..20000}, {10..1..2}; no zero padding, no letters) that expands to at most the
/// million words seq allows: its items unexpanded, for flat::run_for_range. The words
/// are what seq makes, and further expansion, splitting and globbing leave such words
/// as they are.
pub(crate) fn lazy_seq(code: &Code, words: &[Word]) -> Option<crate::flat::ForSrc> {
    let [w] = words else { return None };
    let [part] = &w.parts[..] else { return None };
    let Part::Brace(b) = &part.kind else {
        return None;
    };
    let Brace::Seq { start, end, step } = &**b else {
        return None;
    };
    let (s, e) = (code.ast.text(*start), code.ast.text(*end));
    let plain = |t: &str| {
        let d = t.strip_prefix('-').unwrap_or(t);
        !d.is_empty()
            && d.bytes().all(|c| c.is_ascii_digit())
            && (d.len() == 1 || !d.starts_with('0'))
    };
    if !plain(s) || !plain(e) {
        return None;
    }
    let a = i128::from(s.parse::<i64>().ok()?);
    let z = i128::from(e.parse::<i64>().ok()?);
    let step_n: i128 = match step {
        Some(sp) => {
            let n = code.ast.text(*sp).parse::<i64>().ok();
            n.filter(|&n| n != i64::MIN)?.into()
        }
        None => 1,
    };
    let step_abs = step_n.abs().max(1);
    let count = (a - z).abs() / step_abs + 1;
    if count > 1_000_000 {
        return None;
    }
    let step = if a <= z { step_abs } else { -step_abs };
    Some(crate::flat::ForSrc::Range {
        next: a as i64,
        left: count as u64,
        step: step as i64,
    })
}

/// Expands command words: brace expansion, all expansions, splitting, globbing.
pub(crate) async fn expand_words(
    vp: &mut Vp,
    code: &Rc<Code>,
    words: &[Word],
) -> Result<Fields, Unwind> {
    let mut f = Fields::new(vp, true);
    for w in words {
        f.word = w.span;
        for pieces in brace_built(vp, code, &w.parts).await {
            expand_pieces(vp, code, &pieces, false, &mut f, Ctx::Word).await?;
            f.finish_word();
        }
    }
    glob_fields(vp, &mut f).await?;
    Ok(f)
}

/// Expands a word to one string without splitting or globbing: assignment values,
/// here-strings, `case` words.
pub(crate) async fn expand_single(
    vp: &mut Vp,
    code: &Rc<Code>,
    word: &Word,
    ctx: Ctx,
) -> Result<(Vec<u8>, Option<i32>), Unwind> {
    let mut f = Fields::new(vp, false);
    f.assign = ctx == Ctx::Assign;
    f.text_only = true;
    f.word = word.span;
    let pieces: Vec<Piece> = word.parts.iter().map(Piece::Part).collect();
    expand_pieces(vp, code, &pieces, false, &mut f, ctx).await?;
    f.finish_word();
    let st = f.subst_status;
    Ok((f.joined(), st))
}

/// Expands a word to a pattern (quoted pattern chars escaped).
pub(crate) async fn expand_pattern(
    vp: &mut Vp,
    code: &Rc<Code>,
    word: &Word,
) -> Result<Vec<u8>, Unwind> {
    let mut f = Fields::new(vp, false);
    let pieces: Vec<Piece> = word.parts.iter().map(Piece::Part).collect();
    expand_pieces(vp, code, &pieces, false, &mut f, Ctx::Word).await?;
    f.finish_word();
    let mut out = Vec::new();
    for (i, field) in f.out.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(&field.pat);
    }
    Ok(out)
}

/// A redirection target: brace expansion and globbing apply; it must come out as one
/// word. `Err(None)` is "ambiguous redirect".
pub(crate) async fn expand_target(
    vp: &mut Vp,
    code: &Rc<Code>,
    word: &Word,
) -> Result<Option<Vec<u8>>, Unwind> {
    let f = expand_words(vp, code, std::slice::from_ref(word)).await?;
    if f.out.len() == 1 {
        Ok(Some(
            f.out.into_iter().next().map(|f| f.text).unwrap_or_default(),
        ))
    } else {
        Ok(None)
    }
}

/// The body of an unquoted here-document: expansions, as inside double quotes.
pub(crate) async fn expand_heredoc(
    vp: &mut Vp,
    code: &Rc<Code>,
    body: &Word,
) -> Result<Vec<u8>, Unwind> {
    let mut f = Fields::new(vp, false);
    let mut pieces: Vec<Piece> = body.parts.iter().map(Piece::Part).collect();
    join_continued_names(code, &mut pieces);
    expand_pieces(vp, code, &pieces, true, &mut f, Ctx::HereDoc).await?;
    f.finish_word();
    Ok(f.joined())
}

/// `'v'`, with each quote inside as `'\''`.
fn single_quote(v: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in v {
        match b {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
    out
}

/// A value's length in characters (bytes without UTF-8).
fn str_len(s: &[u8], utf8: bool) -> i64 {
    match utf8 {
        true => String::from_utf8_lossy(s).chars().count() as i64,
        false => s.len() as i64,
    }
}

/// In a here-doc body bash removes line continuations before it reads names, so
/// `$a\<newline>b` names `ab`: a name takes in the literal text after continuations.
fn join_continued_names(code: &Code, pieces: &mut Vec<Piece<'_>>) {
    let name_char = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let only_conts = |s: u32, e: u32| {
        s < e && {
            let gap = code.ast.bytes(psh_syntax::Span { start: s, end: e });
            gap.len().is_multiple_of(2) && gap.chunks(2).all(|c| c == b"\\\n")
        }
    };
    let mut i = 0;
    while i + 1 < pieces.len() {
        let (mut name, mut end) = match &pieces[i] {
            Piece::Part(WordPart {
                kind: Part::Param(p),
                span,
            }) if !p.braced && p.name == ParamName::Var => {
                (code.ast.bytes(p.name_span).to_vec(), span.end)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let mut joined = false;
        while let Some(Piece::Part(p)) = pieces.get(i + 1) {
            if !matches!(p.kind, Part::Lit) || !only_conts(end, p.span.start) {
                break;
            }
            let text = code.ast.bytes(p.span);
            let n = text.iter().take_while(|b| name_char(b)).count();
            if n == 0 {
                break;
            }
            name.extend_from_slice(&text[..n]);
            joined = true;
            if n < text.len() {
                pieces[i + 1] = Piece::Text(text[n..].to_vec());
                break;
            }
            end = p.span.end;
            pieces.remove(i + 1);
        }
        if joined {
            pieces[i] = Piece::Var(name);
        }
        i += 1;
    }
}

/// Where a word is: decides tilde expansion and a few quoting details.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ctx {
    Word,
    /// An assignment value: `~` also after `:`.
    Assign,
    HereDoc,
    /// The word of `${x-word}` and friends: unquoted, its literal text is split like
    /// an expansion's; in double quotes, single quotes are literal (bash).
    Operand,
    /// `"…"` inside the operand of a double-quoted `"${x:+"…"}"`: a backslash quotes
    /// any char there (bash).
    OperandDouble,
    Arith,
}

fn expand_pieces<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    pieces: &'a [Piece<'a>],
    quoted: bool,
    f: &'a mut Fields,
    ctx: Ctx,
) -> LocalBoxFuture<'a, Result<(), Unwind>> {
    Box::pin(async move {
        for (i, piece) in pieces.iter().enumerate() {
            f.tilde_cut = match pieces.get(i + 1) {
                Some(Piece::Var(_)) => true,
                Some(Piece::Part(p)) => !matches!(p.kind, Part::Lit | Part::Brace(_)),
                _ => false,
            };
            match piece {
                Piece::Text(t) if i == 0 && t.first() == Some(&b'~') => {
                    literal_with_tilde(vp, t, true, ctx, f);
                }
                Piece::Text(t) => f.literal(t),
                Piece::Part(p) => part(vp, code, p, quoted, f, ctx, i == 0).await?,
                Piece::Var(name) => {
                    let val = by_name(vp, name).unwrap_or(Val::Unset);
                    if matches!(val, Val::Unset) && vp.opts.get(SetOpt::Nounset) {
                        return unbound(vp, &String::from_utf8_lossy(name)).await;
                    }
                    emit_val(vp, f, val, quoted)?;
                }
            }
        }
        Ok(())
    })
}

async fn part(
    vp: &mut Vp,
    code: &Rc<Code>,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) -> Result<(), Unwind> {
    // In arithmetic text, an expansion inside an array subscript (`(( a[$k]++ ))`) has
    // its `[`, `]`, `$`, quotes and backslashes quoted, so the subscript is the whole
    // value and is not expanded again (bash 5.2's expand_array_subscript).
    if ctx == Ctx::Arith
        && matches!(
            part.kind,
            Part::Param(_)
                | Part::CmdSubst(_)
                | Part::FunSub { .. }
                | Part::Backtick
                | Part::Arith(_)
        )
        && in_subscript(&f.cur.text)
    {
        let at = f.cur.text.len();
        Box::pin(part_inner(vp, code, part, quoted, f, ctx, first)).await?;
        let value = f.cur.text.split_off(at.min(f.cur.text.len()));
        for b in value {
            if matches!(b, b'[' | b']' | b'$' | b'`' | b'~' | b'\\' | b'\'' | b'"') {
                f.cur.text.push(b'\\');
            }
            f.cur.text.push(b);
        }
        return Ok(());
    }
    // `(( 'a[$k]++' ))`: arithmetic text is expanded as if in double quotes, so a
    // single-quoted part keeps its quotes and its expansions still happen (bash).
    // Inside a subscript (`a['$k']`) the quoted text stays as it is.
    if ctx == Ctx::Arith
        && !quoted
        && matches!(part.kind, Part::Single)
        && !in_subscript(&f.cur.text)
    {
        let text = code.ast.bytes(part.span);
        if text.len() >= 2
            && text[1..text.len() - 1]
                .iter()
                .any(|b| matches!(b, b'$' | b'`'))
        {
            let mut src = b": \"".to_vec();
            for &b in &text[1..text.len() - 1] {
                if b == b'"' {
                    src.push(b'\\');
                }
                src.push(b);
            }
            src.push(b'"');
            let parsed = psh_syntax::parse_bytes(&src, psh_syntax::Options::default())
                .ok()
                .and_then(|ast| {
                    let id = ast.cmd_ids().find(|&id| ast.cmd(id).span.start == 0)?;
                    let word = match &ast.cmd(id).kind {
                        psh_syntax::CommandKind::Simple(sc) => sc.words.get(1).cloned()?,
                        _ => return None,
                    };
                    Some((ast, word))
                });
            if let Some((ast, word)) = parsed {
                let inner = Rc::new(Code {
                    lines: Rc::new(psh_syntax::LineIndex::from_bytes(&src)),
                    ast: std::sync::Arc::new(ast),
                    line_base: vp.line.saturating_sub(1),
                    arith: Default::default(),
                    flat: Default::default(),
                    _held: None,
                });
                f.quoted(b"'");
                let pieces: Vec<Piece> = word.parts.iter().map(Piece::Part).collect();
                expand_pieces(vp, &inner, &pieces, false, f, ctx).await?;
                f.quoted(b"'");
                return Ok(());
            }
        }
    }
    part_inner(vp, code, part, quoted, f, ctx, first).await
}

/// Whether arithmetic text so far ends inside an array subscript: a `[` after a name
/// with no `]` closing it, skipping backslash-quoted chars.
fn in_subscript(text: &[u8]) -> bool {
    let (mut depth, mut i) = (0usize, 0);
    while i < text.len() {
        match text[i] {
            b'\\' => i += 1,
            b'[' if depth > 0
                || (i > 0 && (text[i - 1].is_ascii_alphanumeric() || text[i - 1] == b'_')) =>
            {
                depth += 1
            }
            b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    depth > 0
}

async fn part_inner(
    vp: &mut Vp,
    code: &Rc<Code>,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) -> Result<(), Unwind> {
    let now = match part.kind {
        Part::Arith(_) => crate::arith::probe(vp, |vp| {
            expand_part_now(vp, code, part, quoted, f, ctx, first)
        })
        .unwrap_or(Now::Later),
        _ => expand_part_now(vp, code, part, quoted, f, ctx, first),
    };
    match now {
        Now::Done => {}
        Now::Arith(msg) => return Err(arith_failed(vp, &msg).await),
        Now::Later => Box::pin(expand_part(vp, code, part, quoted, f, ctx, first)).await?,
    }
    if !vp.arith_notes.is_empty() {
        crate::arith::notes(vp).await;
    }
    Ok(())
}

enum Now {
    Done,
    Arith(String),
    Later,
}

fn expand_part_now(
    vp: &mut Vp,
    code: &Rc<Code>,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) -> Now {
    match &part.kind {
        Part::Lit | Part::Escaped | Part::Single | Part::AnsiC | Part::Brace(_) => {
            expand_text(vp, code, part, quoted, f, ctx, first);
            Now::Done
        }
        Part::Param(p) if !matches!(p.op, ParamOp::None) || p.prefix != ParamPrefix::None => {
            match param_op_now(vp, code, p, quoted, f) {
                true => Now::Done,
                false => Now::Later,
            }
        }
        Part::Param(p) => {
            if p.index.is_some() {
                return Now::Later;
            }
            let name = code.ast.text(p.name_span);
            let val = match p.name {
                ParamName::Var => match vp.vars.get(name) {
                    Some(v) if !v.nameref && v.dynamic.is_none() && name != "LINENO" => {
                        match &v.value {
                            crate::vars::Value::Str(s) => {
                                emit(f, s, quoted);
                                return Now::Done;
                            }
                            _ => return Now::Later,
                        }
                    }
                    _ => return Now::Later,
                },
                ParamName::Special(b'!') => return Now::Later,
                ParamName::Special(c @ (b'@' | b'*')) => {
                    if !f.lease.grow(list_bytes(&vp.args)) {
                        return Now::Later;
                    }
                    emit_list(vp, f, &vp.args, c == b'*', quoted);
                    return Now::Done;
                }
                ParamName::Positional | ParamName::Special(_) => {
                    match by_name(vp, name.as_bytes()) {
                        Some(Val::Unset) | None => return Now::Later,
                        Some(val) => val,
                    }
                }
            };
            match emit_val(vp, f, val, quoted) {
                Ok(()) => Now::Done,
                Err(_) => Now::Later,
            }
        }
        Part::Arith(w) => {
            let Some(lit) = crate::arith::literal(code, w) else {
                return Now::Later;
            };
            match crate::arith::eval_literal(vp, &lit) {
                Ok(v) => {
                    emit(f, v.to_string().as_bytes(), quoted);
                    Now::Done
                }
                Err(msg) => Now::Arith(msg),
            }
        }
        _ => Now::Later,
    }
}

fn op_value(vp: &Vp, code: &Code, p: &psh_syntax::Param) -> Option<Val> {
    if p.index.is_some() {
        return None;
    }
    let name = code.ast.text(p.name_span);
    let val = match p.name {
        ParamName::Var => match vp.vars.get(name) {
            Some(v) if !v.nameref && v.dynamic.is_none() && name != "LINENO" => match &v.value {
                crate::vars::Value::Str(s) => Val::Str(s.clone()),
                crate::vars::Value::Unset => Val::Unset,
                _ => return None,
            },
            None if name != "BASHPID" => Val::Unset,
            _ => return None,
        },
        ParamName::Special(b'!' | b'$' | b'@' | b'*') => return None,
        ParamName::Positional | ParamName::Special(_) => by_name(vp, name.as_bytes())?,
    };
    match val {
        Val::Unset if !matches!(p.op, ParamOp::Default { .. }) && vp.opts.get(SetOpt::Nounset) => {
            None
        }
        Val::List(..) => None,
        val => Some(val),
    }
}

fn plain_param(vp: &Vp, code: &Code, p: &WordPart) -> bool {
    match &p.kind {
        Part::Param(p) => {
            matches!(p.op, ParamOp::None)
                && p.prefix == ParamPrefix::None
                && matches!(op_value(vp, code, p), Some(Val::Str(_)))
        }
        _ => false,
    }
}

fn operand_now(vp: &Vp, code: &Code, word: &Word) -> bool {
    word.parts.iter().all(|p| match &p.kind {
        Part::Lit | Part::Escaped | Part::Single => true,
        _ => plain_param(vp, code, p),
    })
}

fn pattern_now(vp: &Vp, code: &Code, word: &Word) -> bool {
    word.parts.iter().all(|p| match &p.kind {
        Part::Lit | Part::Escaped | Part::Single => true,
        Part::Double(inner) => inner.iter().all(|p| match &p.kind {
            Part::Lit | Part::Escaped => true,
            _ => plain_param(vp, code, p),
        }),
        _ => plain_param(vp, code, p),
    })
}

fn param_op_now(
    vp: &mut Vp,
    code: &Rc<Code>,
    p: &psh_syntax::Param,
    quoted: bool,
    f: &mut Fields,
) -> bool {
    let Some(val) = op_value(vp, code, p) else {
        return false;
    };
    match (p.prefix, &p.op) {
        (ParamPrefix::Length, ParamOp::None) => {
            let n = match &val {
                Val::Str(s) if s.is_ascii() => s.len(),
                Val::Str(s) => pattern::unit_vec(s, vp.utf8()).len(),
                _ => 0,
            };
            emit(f, n.to_string().as_bytes(), quoted);
            true
        }
        (
            ParamPrefix::None,
            ParamOp::Default {
                kind: kind @ (DefaultKind::Use | DefaultKind::Alternative),
                colon,
                word,
            },
        ) if operand_now(vp, code, word) => {
            let is_set = match &val {
                Val::Str(s) => !(*colon && s.is_empty()),
                _ => false,
            };
            if is_set == (*kind == DefaultKind::Use) {
                let _ = emit_val(vp, f, val, quoted);
            } else if *kind == DefaultKind::Alternative && !is_set {
                if quoted {
                    f.quoted(b"");
                }
            } else if quoted && word.parts.is_empty() {
                f.quoted(b"");
            } else {
                for (i, part) in word.parts.iter().enumerate() {
                    let _ = part_sync(vp, code, part, quoted, f, Ctx::Operand, i == 0);
                }
            }
            true
        }
        (
            ParamPrefix::None,
            ParamOp::RemovePrefix { longest, pattern } | ParamOp::RemoveSuffix { longest, pattern },
        ) if pattern_now(vp, code, pattern) => {
            let mut pf = Fields::new(vp, false);
            for (i, part) in pattern.parts.iter().enumerate() {
                let _ = part_sync(vp, code, part, false, &mut pf, Ctx::Word, i == 0);
            }
            pf.finish_word();
            let mut pat = Vec::new();
            for (i, field) in pf.out.iter().enumerate() {
                if i > 0 {
                    pat.push(b' ');
                }
                pat.extend_from_slice(&field.pat);
            }
            let suffix = matches!(p.op, ParamOp::RemoveSuffix { .. });
            let mopts = vp.match_opts(false);
            let val = map_val(val, |s| {
                pattern::remove_affix_with(s, &pat, suffix, *longest, mopts)
            });
            let _ = emit_val(vp, f, val, quoted);
            true
        }
        _ => false,
    }
}

pub(crate) async fn arith_failed(vp: &mut Vp, msg: &str) -> Unwind {
    vp.error(msg).await;
    match vp.arith_unbound {
        true => Unwind::Exit(expansion_exit_status(vp)),
        false => Unwind::Abort(1),
    }
}

pub(crate) fn word_now(code: &Code, w: &Word, words: bool) -> bool {
    if words
        && let [p] = w.parts.as_slice()
        && matches!(p.kind, Part::Lit)
        && code.ast.bytes(p.span) == b"["
    {
        return true;
    }
    w.parts.iter().all(|p| part_static(code, p, words, false))
}

fn part_static(code: &Code, p: &WordPart, words: bool, quoted: bool) -> bool {
    match &p.kind {
        Part::Lit => quoted || !words || no_glob(code.ast.bytes(p.span)),
        Part::Escaped | Part::Single | Part::AnsiC => true,
        Part::Double(inner) => inner.iter().all(|p| part_static(code, p, words, true)),
        Part::Param(p) => {
            p.index.is_none()
                && p.name != ParamName::Special(b'!')
                && match (p.prefix, &p.op) {
                    (ParamPrefix::None | ParamPrefix::Length, ParamOp::None) => true,
                    (
                        ParamPrefix::None,
                        ParamOp::Default {
                            kind: DefaultKind::Use | DefaultKind::Alternative,
                            word,
                            ..
                        },
                    ) => word.parts.iter().all(|p| match &p.kind {
                        Part::Lit => part_static(code, p, words, quoted),
                        Part::Escaped | Part::Single | Part::Param(_) => true,
                        _ => false,
                    }),
                    (
                        ParamPrefix::None,
                        ParamOp::RemovePrefix { .. } | ParamOp::RemoveSuffix { .. },
                    ) => true,
                    _ => false,
                }
        }
        Part::Arith(w) => crate::arith::literal(code, w).is_some_and(|l| !l.text.contains(&b'[')),
        _ => false,
    }
}

fn no_glob(s: &[u8]) -> bool {
    !s.iter().enumerate().any(|(i, b)| {
        matches!(b, b'*' | b'?' | b'[')
            || (*b == b'(' && i > 0 && matches!(s[i - 1], b'+' | b'@' | b'!'))
    })
}

pub(crate) fn params_now(vp: &Vp, code: &Code, w: &Word, words: bool) -> bool {
    w.parts.iter().all(|p| param_now(vp, code, p, words, false))
}

fn param_now(vp: &Vp, code: &Code, part: &WordPart, words: bool, quoted: bool) -> bool {
    let p = match &part.kind {
        Part::Double(inner) => return inner.iter().all(|p| param_now(vp, code, p, words, true)),
        Part::Param(p) => p,
        _ => return true,
    };
    let free = quoted || !words;
    let name = code.ast.text(p.name_span);
    if !matches!(p.op, ParamOp::None) || p.prefix != ParamPrefix::None {
        let val = match op_value(vp, code, p) {
            Some(Val::Str(s)) => Some(s),
            Some(_) => None,
            None => return false,
        };
        return match &p.op {
            ParamOp::None => true,
            ParamOp::Default { word, .. } => {
                operand_now(vp, code, word)
                    && (free || val.is_none_or(|s| no_glob(&s)))
                    && word
                        .parts
                        .iter()
                        .all(|p| param_now(vp, code, p, words, quoted))
            }
            ParamOp::RemovePrefix { pattern, .. } | ParamOp::RemoveSuffix { pattern, .. } => {
                pattern_now(vp, code, pattern) && (free || val.is_none_or(|s| no_glob(&s)))
            }
            _ => false,
        };
    }
    match p.name {
        ParamName::Var => match vp.vars.get(name) {
            Some(v) if !v.nameref && v.dynamic.is_none() && name != "LINENO" => match &v.value {
                crate::vars::Value::Str(s) => free || no_glob(s),
                _ => false,
            },
            _ => false,
        },
        ParamName::Special(b'!') => false,
        ParamName::Positional | ParamName::Special(_) => match by_name(vp, name.as_bytes()) {
            Some(Val::Str(s)) => free || no_glob(&s),
            Some(Val::List(l, _)) => free || l.iter().all(|s| no_glob(s)),
            Some(Val::Unset) | None => false,
        },
    }
}

fn part_sync(
    vp: &mut Vp,
    code: &Rc<Code>,
    p: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) -> Result<(), String> {
    if let Part::Double(inner) = &p.kind {
        if inner.is_empty() || !inner.iter().all(is_at) {
            f.quoted(b"");
        }
        for p in inner {
            part_sync(vp, code, p, true, f, Ctx::Word, false)?;
        }
        return Ok(());
    }
    match expand_part_now(vp, code, p, quoted, f, ctx, first) {
        Now::Done => Ok(()),
        Now::Arith(msg) => Err(msg),
        Now::Later => {
            if let Part::Param(pp) = &p.kind {
                let val = by_name(vp, code.ast.text(pp.name_span).as_bytes()).unwrap_or(Val::Unset);
                let _ = emit_val(vp, f, val, quoted);
            }
            Ok(())
        }
    }
}

pub(crate) fn words_now(
    vp: &mut Vp,
    code: &Rc<Code>,
    words: &[Word],
) -> Result<(Vec<Vec<u8>>, Lease), String> {
    let mut f = Fields::new(vp, true);
    for w in words {
        for (i, p) in w.parts.iter().enumerate() {
            part_sync(vp, code, p, false, &mut f, Ctx::Word, i == 0)?;
        }
        f.finish_word();
    }
    Ok(f.texts())
}

/// Whether the assignment value `w` starts with a plain `$name` (or `"$name…`) of the
/// variable it assigns, with no `$@` or `$*` after it: then `name=$name…` is
/// `name+=…`, which `single_now_after` expands without copying the old value.
pub(crate) fn leads_with_self(code: &Code, name: &str, w: &Word) -> bool {
    let lead = |p: &WordPart| {
        matches!(&p.kind, Part::Param(pp) if pp.name == ParamName::Var
            && pp.index.is_none()
            && pp.prefix == ParamPrefix::None
            && matches!(pp.op, ParamOp::None)
            && code.ast.text(pp.name_span) == name)
    };
    let at = |p: &WordPart| matches!(&p.kind, Part::Param(pp) if matches!(pp.name, ParamName::Special(b'@' | b'*')));
    let Some((p, rest)) = w.parts.split_first() else {
        return false;
    };
    let inner: &[WordPart] = match &p.kind {
        _ if lead(p) => &[],
        Part::Double(inner) if inner.first().is_some_and(lead) => &inner[1..],
        _ => return false,
    };
    !inner.iter().any(at)
        && !rest
            .iter()
            .any(|p| at(p) || matches!(&p.kind, Part::Double(i) if i.iter().any(at)))
}

/// `single_now` of an assignment value, without its leading `$name` when `skip`
/// (`leads_with_self`).
pub(crate) fn single_now_after(
    vp: &mut Vp,
    code: &Rc<Code>,
    w: &Word,
    skip: bool,
) -> Result<Vec<u8>, String> {
    if !skip {
        return single_now(vp, code, w);
    }
    let mut f = Fields {
        lease: Lease::new(&vp.core.sched),
        out: Vec::new(),
        held: 0,
        cur: Field::default(),
        pending: Pending::None,
        ifs: Vec::new(),
        ifs_mb: Vec::new(),
        split: false,
        subst_status: None,
        rep: false,
        assign: true,
        text_only: true,
        word: w.span,
        extglob: false,
        tilde_cut: false,
        decl: false,
    };
    let (p, rest) = w.parts.split_first().expect("leads_with_self");
    if let Part::Double(inner) = &p.kind {
        for p in &inner[1..] {
            part_sync(vp, code, p, true, &mut f, Ctx::Word, false)?;
        }
    }
    for p in rest {
        part_sync(vp, code, p, false, &mut f, Ctx::Assign, false)?;
    }
    f.finish_word();
    Ok(f.joined())
}

pub(crate) fn single_now(vp: &mut Vp, code: &Rc<Code>, w: &Word) -> Result<Vec<u8>, String> {
    let mut f = Fields {
        lease: Lease::new(&vp.core.sched),
        out: Vec::new(),
        held: 0,
        cur: Field::default(),
        pending: Pending::None,
        ifs: Vec::new(),
        ifs_mb: Vec::new(),
        split: false,
        subst_status: None,
        rep: false,
        assign: true,
        text_only: true,
        word: w.span,
        extglob: false,
        tilde_cut: false,
        decl: false,
    };
    for (i, p) in w.parts.iter().enumerate() {
        part_sync(vp, code, p, false, &mut f, Ctx::Assign, i == 0)?;
    }
    f.finish_word();
    Ok(f.joined())
}

fn expand_parts<'a>(
    vp: &'a mut Vp,
    code: &'a Rc<Code>,
    parts: &'a [WordPart],
    quoted: bool,
    f: &'a mut Fields,
    ctx: Ctx,
) -> LocalBoxFuture<'a, Result<(), Unwind>> {
    Box::pin(async move {
        for (i, p) in parts.iter().enumerate() {
            part(vp, code, p, quoted, f, ctx, i == 0 && !quoted).await?;
        }
        Ok(())
    })
}

/// The home directory for `~` and the like.
fn tilde(vp: &Vp, name: &[u8]) -> Option<Vec<u8>> {
    match name {
        b"" => vp.var("HOME").map(<[u8]>::to_vec),
        b"+" => vp.var("PWD").map(<[u8]>::to_vec),
        b"-" => vp.var("OLDPWD").map(<[u8]>::to_vec),
        n if n
            .strip_prefix(b"+")
            .or_else(|| n.strip_prefix(b"-"))
            .unwrap_or(n)
            .iter()
            .all(u8::is_ascii_digit) =>
        {
            crate::builtins::dirs::tilde_entry(vp, n)
        }
        // `~user`, from the host (D1322).
        user if is_name(user)
            || user
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b)) =>
        {
            vp.host().home_dir(user)
        }
        _ => None,
    }
}

/// Tilde expansion of unquoted literal text at the start of a word (and after `:` in
/// assignments). `first` is whether the text starts the word.
fn literal_with_tilde(vp: &Vp, text: &[u8], first: bool, ctx: Ctx, f: &mut Fields) {
    if ctx == Ctx::HereDoc || ctx == Ctx::Arith {
        f.quoted(text);
        return;
    }
    let mut rest = text;
    let mut at_start = first;
    let mut ctx = ctx;
    // A word that looks like an assignment (`x=~/a`, also as a command argument)
    // gets tilde expansion after its `=` and each `:`, as in bash. An assignment's
    // value is past its `=` already: `a=b=~` keeps its tilde. POSIX mode drops
    // this for words that aren't assignments (`echo a=~`), not for `declare a=~`.
    let assign_value = ctx == Ctx::Assign && !f.decl;
    if first
        && !assign_value
        && (ctx == Ctx::Assign || !vp.opts.get(crate::options::SetOpt::Posix))
        && let Some(eq) = text.iter().position(|&b| b == b'=')
        && eq > 0
        && is_name(text[..eq].strip_suffix(b"+").unwrap_or(&text[..eq]))
    {
        f.literal(&text[..=eq]);
        rest = &text[eq + 1..];
        ctx = Ctx::Assign;
    }
    loop {
        if at_start && rest.first() == Some(&b'~') {
            let end = rest
                .iter()
                // A `:` ends the prefix in any word (`~:x` is `$HOME:x`, bash).
                .position(|&b| b == b'/' || b == b':')
                .unwrap_or(rest.len());
            // Only a tilde prefix that ends the literal text or a slash counts; a
            // quoted char right after it (`~"x"`) makes it literal, which we cannot
            // see here, so text that ends this part is accepted.
            let cut = end == rest.len() && f.tilde_cut;
            if !cut && let Some(home) = tilde(vp, &rest[1..end]) {
                f.quoted(&home);
                rest = &rest[end..];
            }
        }
        if ctx != Ctx::Assign {
            f.literal(rest);
            return;
        }
        match rest.iter().position(|&b| b == b':') {
            Some(i) => {
                f.literal(&rest[..=i]);
                rest = &rest[i + 1..];
                at_start = true;
            }
            None => {
                f.literal(rest);
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn expand_part(
    vp: &mut Vp,
    code: &Rc<Code>,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) -> Result<(), Unwind> {
    let text = code.ast.bytes(part.span);
    match &part.kind {
        Part::Lit | Part::Escaped | Part::Single | Part::AnsiC | Part::Brace(_) => {
            expand_text(vp, code, part, quoted, f, ctx, first)
        }
        Part::Double(inner) | Part::Locale(inner) => {
            // `"…"` makes a field even when everything inside is empty, except that
            // `"$@"` with no parameters makes none.
            if inner.is_empty() || !inner.iter().all(is_at) {
                f.quoted(b"");
            }
            let inner_ctx = if quoted && ctx == Ctx::Operand {
                Ctx::OperandDouble
            } else {
                Ctx::Word
            };
            let word = f.word;
            let open = if matches!(part.kind, Part::Locale(_)) {
                2
            } else {
                1
            };
            f.word = psh_syntax::Span::new(part.span.start + open, part.span.end - 1);
            Box::pin(async {
                for p in inner {
                    if matches!(p.kind, Part::BadSubst) {
                        let q = text.strip_prefix(b"$").unwrap_or(text);
                        let q = String::from_utf8_lossy(&q[1..q.len() - 1]);
                        vp.error(&match code.ast.bytes(p.span).starts_with(b"$[") {
                            true => format!("bad substitution: no closing `]' in {q}"),
                            false => format!("{q}: bad substitution"),
                        })
                        .await;
                        return Err(Unwind::Abort(1));
                    }
                    // `(( a["$k"]++ ))`: an expansion in double quotes inside a
                    // subscript is quoted as one outside them is.
                    let pctx = if ctx == Ctx::Arith
                        && matches!(
                            p.kind,
                            Part::Param(_)
                                | Part::CmdSubst(_)
                                | Part::FunSub { .. }
                                | Part::Backtick
                                | Part::Arith(_)
                        )
                        && in_subscript(&f.cur.text)
                    {
                        Ctx::Arith
                    } else {
                        inner_ctx
                    };
                    self::part(vp, code, p, true, f, pctx, false).await?;
                }
                Ok(())
            })
            .await?;
            f.word = word;
        }
        Part::Param(p) => param(vp, code, p, part, quoted, f).await?,
        Part::BadSubst => {
            vp.error(&format!(
                "{}: bad substitution",
                String::from_utf8_lossy(f.shown(code, text))
            ))
            .await;
            return Err(Unwind::Abort(1));
        }
        Part::CmdSubst(list) => {
            let (out, st) = exec::command_subst(vp, code, *list).await?;
            f.subst_status = Some(st);
            let captured = Lease::new(&vp.core.sched);
            listing(vp, &captured, heap(out.capacity())).await?;
            emit(f, &out, quoted);
        }
        Part::Backtick => {
            // Unescaped on the UTF-8 view, then back to the source's bytes.
            // In a `${x-…}` operand and a here-document, bash unescapes the body as
            // outside double quotes (`\"` stays).
            let in_dq = quoted && ctx != Ctx::Operand && ctx != Ctx::HereDoc;
            // A backslash-newline in the body is a line continuation, found before the
            // body is unescaped: in `\\<newline>` the first backslash quotes the second.
            let mut raw = code.ast.text(part.span).to_owned();
            let mut i = 0;
            while i + 1 < raw.len() {
                let b = raw.as_bytes();
                if b[i] == b'\\' && b[i + 1] == b'\n' {
                    raw.drain(i..i + 2);
                } else if b[i] == b'\\' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let body = psh_syntax::backtick_body(&raw, in_dq);
            let body = code.ast.restore_bytes(&body).into_owned();
            let (out, st) = exec::command_subst_text(vp, code, &body, part.span.start).await?;
            f.subst_status = Some(st);
            let captured = Lease::new(&vp.core.sched);
            listing(vp, &captured, heap(out.capacity())).await?;
            emit(f, &out, quoted);
        }
        Part::Arith(w) => {
            let value = match crate::arith::literal(code, w) {
                Some(lit) => {
                    crate::arith::expanding!(vp, |vp| crate::arith::eval_literal(vp, &lit))?
                }
                None => {
                    let (text, st) = expand_single(vp, code, w, Ctx::Arith).await?;
                    if st.is_some() {
                        f.subst_status = st;
                    }
                    crate::arith::expanding!(vp, |vp| crate::arith::eval(vp, &text))?
                }
            };
            match value {
                Ok(v) => emit(f, v.to_string().as_bytes(), quoted),
                Err(msg) => {
                    // An error in an arithmetic expansion abandons the command line; an
                    // unset variable under `set -u` ends the shell.
                    vp.error(&msg).await;
                    return Err(match vp.arith_unbound {
                        true => Unwind::Exit(expansion_exit_status(vp)),
                        false => Unwind::Abort(1),
                    });
                }
            }
        }
        Part::ProcSubst { output, list } => {
            let path = exec::process_subst(vp, code, *list, *output).await?;
            f.literal(&path);
        }
        Part::FunSub { list, reply } => {
            let (out, st) = exec::fun_subst(vp, code, *list, *reply).await?;
            f.subst_status = Some(st);
            emit(f, &out, quoted);
        }
        Part::ExtGlob { op, alts } => {
            // The pattern `op(alt|alt)` with each alternative expanded in place, split
            // like the rest of the word; the text, should nothing match, is the same with
            // quotes removed.
            f.pattern(&[*op, b'('], &[*op, b'(']);
            for (i, alt) in alts.iter().enumerate() {
                if i > 0 {
                    f.pattern(b"|", b"|");
                }
                for p in &alt.parts {
                    Box::pin(self::part(vp, code, p, false, f, Ctx::Word, false)).await?;
                }
            }
            f.pattern(b")", b")");
        }
        Part::Array(lit)
            if f.out
                .first()
                .is_some_and(|w| w.text == b"let" || w.text == b"eval") =>
        {
            // For `let` the word is one arithmetic expression: its items are not
            // split, and the whole word is one pattern (`let n=(1 * 1)` stays as it
            // is unless nullglob or failglob is on, bash).
            let is_let = f.out.first().is_some_and(|w| w.text == b"let");
            let (items, st) = if is_let {
                let mut items = Vec::new();
                let mut st = None;
                for e in &lit.elems {
                    let key = match &e.key {
                        Some(k) => Some(expand_single(vp, code, k, Ctx::Word).await?.0),
                        None => None,
                    };
                    let (value, s) = expand_single(vp, code, &e.value, Ctx::Arith).await?;
                    st = s.or(st);
                    items.push(crate::arrays::ArrayItem {
                        key,
                        value,
                        append: e.append,
                        src: None,
                    });
                }
                (items, st)
            } else {
                expand_array_lit(vp, code, lit).await?
            };
            f.subst_status = st.or(f.subst_status);
            let mut text = b"(".to_vec();
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    text.push(b' ');
                }
                if let Some(key) = &item.key {
                    text.push(b'[');
                    text.extend_from_slice(key);
                    text.extend_from_slice(if item.append { b"]+=" } else { b"]=" });
                }
                text.extend_from_slice(&item.value);
            }
            text.push(b')');
            if is_let {
                f.literal(&text);
            } else {
                f.quoted(&text);
            }
        }
        Part::Array(_) => {
            for op in *b"=+" {
                if f.cur.text.last() == Some(&op) {
                    f.cur.text.pop();
                    if f.cur.pat.last() == Some(&op) {
                        f.cur.pat.pop();
                    }
                }
            }
        }
    }
    Ok(())
}

fn expand_text(
    vp: &Vp,
    code: &Rc<Code>,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
    ctx: Ctx,
    first: bool,
) {
    let text = code.ast.bytes(part.span);
    match &part.kind {
        Part::Lit => {
            if ctx == Ctx::OperandDouble && text.contains(&b'\\') {
                // A backslash quotes any char here: `"${v:+"a\xb"}"` is `axb`.
                let mut out = Vec::with_capacity(text.len());
                let mut i = 0;
                while i < text.len() {
                    if text[i] == b'\\' && i + 1 < text.len() {
                        i += 1;
                    }
                    out.push(text[i]);
                    i += 1;
                }
                f.quoted(&out);
            } else if quoted {
                f.quoted(text);
            } else if ctx == Ctx::Operand {
                // `${x-a b}` unquoted: two words.
                if f.assign && text.contains(&b'~') {
                    literal_with_tilde(vp, text, first, Ctx::Assign, f);
                } else if first && text.first() == Some(&b'~') {
                    literal_with_tilde(vp, text, first, Ctx::Word, f);
                } else {
                    f.unquoted(text);
                }
            } else if text.contains(&b'~') || ctx == Ctx::Assign {
                literal_with_tilde(vp, text, first, ctx, f);
            } else {
                f.literal(text);
            }
        }
        Part::Escaped => {
            let c = &text[1..];
            // In double quotes (a `${x-\z}` operand) only `$ ` " \ }` and newline are
            // escapes; the backslash of anything else stays.
            if quoted
                && ctx != Ctx::OperandDouble
                && !matches!(c.first(), Some(b'$' | b'`' | b'"' | b'\\' | b'}' | b'\n'))
            {
                f.quoted(text);
            } else {
                f.quoted(c);
            }
        }
        // `"${x-'b'}"`: the quotes stay.
        Part::Single if quoted && ctx == Ctx::Operand => {
            let mut v = Vec::with_capacity(text.len());
            let mut i = 0;
            while i < text.len() {
                match (text[i], text.get(i + 1)) {
                    (b'\\', Some(b'\n')) => {}
                    (b'\\', Some(&n)) => v.extend_from_slice(&[b'\\', n]),
                    (c, _) => {
                        v.push(c);
                        i += 1;
                        continue;
                    }
                }
                i += 2;
            }
            f.quoted(&v)
        }
        Part::Single if !quoted && ctx == Ctx::Arith => f.quoted(text),
        Part::Single => f.quoted(&text[1..text.len() - 1]),
        Part::AnsiC => {
            let open = text.iter().position(|&b| b == b'\'').unwrap_or(1);
            let inner = &text[open + 1..text.len() - 1];
            let mut v = psh_syntax::decode_ansi_c_in(inner, vp.utf8());
            if let Some(nul) = v.iter().position(|&b| b == 0) {
                v.truncate(nul);
            }
            if !quoted && ctx == Ctx::Arith {
                v.insert(0, b'\'');
                v.push(b'\'');
            }
            f.quoted(&v);
        }
        Part::Brace(_) => {
            // Only reached where brace expansion does not apply: the text as is.
            if quoted {
                f.quoted(text);
            } else {
                f.literal(text);
            }
        }
        _ => {}
    }
}

/// `$@`, `${@}`, `${name[@]}`: expansions that may produce no field at all.
fn is_at(p: &WordPart) -> bool {
    match &p.kind {
        Part::Param(p) => {
            let at = p.name == ParamName::Special(b'@') || matches!(p.index, Some(Subscript::At));
            match p.prefix {
                // `"${!a[@]}"`: the keys, and `"${!pre@}"`: the names, also possibly none.
                ParamPrefix::Indirect => {
                    (matches!(p.index, Some(Subscript::At)) && matches!(p.op, ParamOp::None))
                        || matches!(p.op, ParamOp::Names { star: false })
                }
                ParamPrefix::Length => false,
                ParamPrefix::None => {
                    at && matches!(
                        p.op,
                        ParamOp::None
                            | ParamOp::Default {
                                kind: DefaultKind::Alternative,
                                ..
                            }
                            | ParamOp::Substring { .. }
                            | ParamOp::RemovePrefix { .. }
                            | ParamOp::RemoveSuffix { .. }
                            | ParamOp::Replace { .. }
                            | ParamOp::Case { .. }
                            | ParamOp::Transform(_)
                    )
                }
            }
        }
        _ => false,
    }
}

/// The status a fatal expansion error (`${x?}`, `set -u`) ends the shell with: 127
/// under `-c` unless errexit is on, else 1, as bash 5.3 does.
pub(crate) fn expansion_exit_status(vp: &Vp) -> i32 {
    // Only the shell itself, or the forked child of a pipeline stage or job that is one
    // simple command (bash's copy of the shell): a subshell (`( )`, `$( )`, a compound
    // stage) ends with 1.
    if vp.opts.dash_c && !vp.opts.get(SetOpt::Errexit) && (vp.top || vp.own_simple.is_some()) {
        127
    } else {
        1
    }
}

/// How an unset parameter that is an error (`set -u`, `${x?}`) unwinds: it ends a
/// non-interactive shell; an interactive one abandons the command line with status 1
/// and reads on, as bash does.
pub(crate) fn unset_error(vp: &Vp) -> Unwind {
    if vp.opts.interactive {
        Unwind::Abort(1)
    } else {
        Unwind::Exit(expansion_exit_status(vp))
    }
}

/// `set -u`: `NAME: unbound variable`, and the shell ends (D1282), unless it is
/// interactive (`unset_error`).
pub(crate) async fn unbound<T>(vp: &Vp, name: &str) -> Result<T, Unwind> {
    vp.error(&format!("{name}: unbound variable")).await;
    Err(unset_error(vp))
}

/// A subscript text from a nameref or `unset 'a[…]'`: expanded like a word (quotes
/// removed, `$x` and `$(…)` expanded), as bash does when it reparses it.
pub(crate) async fn expand_sub_text(vp: &mut Vp, sub: &[u8]) -> Result<Vec<u8>, Unwind> {
    if !sub
        .iter()
        .any(|b| matches!(b, b'$' | b'\'' | b'"' | b'\\' | b'`'))
    {
        return Ok(sub.to_vec());
    }
    let mut src = b": ".to_vec();
    src.extend_from_slice(sub);
    let Ok(ast) = psh_syntax::parse_bytes(&src, psh_syntax::Options::default()) else {
        return Ok(sub.to_vec());
    };
    let Some(id) = ast.cmd_ids().find(|&id| ast.cmd(id).span.start == 0) else {
        return Ok(sub.to_vec());
    };
    let psh_syntax::CommandKind::Simple(sc) = &ast.cmd(id).kind else {
        return Ok(sub.to_vec());
    };
    let words = sc.words.get(1..).unwrap_or_default().to_vec();
    let code = Rc::new(Code {
        lines: Rc::new(psh_syntax::LineIndex::from_bytes(ast.source_bytes())),
        ast: std::sync::Arc::new(ast),
        line_base: vp.line.saturating_sub(1),
        arith: Default::default(),
        _held: None,
        flat: Default::default(),
    });
    let mut out = Vec::new();
    let mut end = None;
    for w in &words {
        if let Some(e) = end {
            out.extend_from_slice(&src[e as usize..w.span.start as usize]);
        }
        out.extend_from_slice(&expand_single(vp, &code, w, Ctx::Word).await?.0);
        end = Some(w.span.end);
    }
    Ok(out)
}

pub(crate) async fn unsupported<T>(vp: &Vp, what: &str) -> Result<T, Unwind> {
    vp.error(&format!("{what}: not supported yet")).await;
    // The script stops: what follows likely depends on it (D1057).
    Err(Unwind::Exit(2))
}

fn emit(f: &mut Fields, s: &[u8], quoted: bool) {
    if quoted {
        f.quoted(s);
    } else {
        f.unquoted(s);
    }
}

/// A parameter's value before its operator.
enum Val {
    Unset,
    Str(Vec<u8>),
    /// `$@` (`star` false) or `$*`.
    List(Vec<Vec<u8>>, bool),
}

fn special(vp: &Vp, c: u8) -> Val {
    match c {
        b'?' => Val::Str(vp.status.to_string().into_bytes()),
        b'#' => Val::Str(vp.args.len().to_string().into_bytes()),
        b'$' => match vp.shell_pid {
            Some(pid) => Val::Str(pid.to_string().into_bytes()),
            None => Val::Unset,
        },
        b'!' => match &vp.last_bg {
            Some(job) => Val::Str(job.pid().to_string().into_bytes()),
            None => Val::Unset,
        },
        b'-' => Val::Str(vp.opts.dash()),
        b'0' => Val::Str(vp.arg0.clone()),
        b'@' => Val::List(vp.args.clone(), false),
        b'*' => Val::List(vp.args.clone(), true),
        _ => Val::Unset,
    }
}

fn by_name(vp: &Vp, name: &[u8]) -> Option<Val> {
    if name.iter().all(u8::is_ascii_digit) && !name.is_empty() {
        let n: usize = std::str::from_utf8(name).ok()?.parse().ok()?;
        return Some(if n == 0 {
            Val::Str(vp.arg0.clone())
        } else {
            match vp.args.get(n - 1) {
                Some(v) => Val::Str(v.clone()),
                None => Val::Unset,
            }
        });
    }
    if name.len() == 1 && b"?#$!-@*".contains(&name[0]) {
        return Some(special(vp, name[0]));
    }
    if is_name(name) {
        let name = std::str::from_utf8(name).ok()?;
        return Some(match vp.var(name) {
            Some(v) => Val::Str(v.to_vec()),
            None => Val::Unset,
        });
    }
    None
}

/// The first char of IFS, which joins `"$*"` (a whole multibyte char in UTF-8).
fn ifs_first(vp: &Vp) -> Vec<u8> {
    match vp.var("IFS") {
        Some(v) if v.first().is_some_and(|&b| b >= 0x80) => {
            let (_, offs) = pattern::units(v, vp.utf8());
            v[..offs[1]].to_vec()
        }
        Some(v) => v.first().map(|b| vec![*b]).unwrap_or_default(),
        None => b" ".to_vec(),
    }
}

async fn param(
    vp: &mut Vp,
    code: &Rc<Code>,
    p: &psh_syntax::Param,
    part: &WordPart,
    quoted: bool,
    f: &mut Fields,
) -> Result<(), Unwind> {
    // `$!` names the job's first external: let the job start it (D1900).
    if p.name == ParamName::Special(b'!')
        && let Some(job) = vp.last_bg.clone()
    {
        crate::jobs::settle(&vp.core.sched, &job).await;
    }
    let name_text = code.ast.text(p.name_span).as_bytes();
    let listed = Lease::new(&vp.core.sched);
    let word = f.word;
    let bad = |vp: &Vp| {
        let span = if word.end > word.start {
            word
        } else {
            part.span
        };
        let msg = format!("{}: bad substitution", code.ast.text(span));
        let vp = vp.clone();
        async move {
            vp.error(&msg).await;
            Err::<(), Unwind>(Unwind::Abort(1))
        }
    };
    let is_list = matches!(p.index, Some(Subscript::At | Subscript::Star));
    // `${!BASH_CMDS[@]}`: the keys of a table the shell keeps elsewhere are those it
    // holds now.
    if p.prefix == ParamPrefix::Indirect && is_list && p.name == ParamName::Var {
        let name = vp.resolve(code.ast.text(p.name_span)).into_owned();
        if vp.vars.get(&name).is_some_and(|v| {
            matches!(
                v.dynamic,
                Some(crate::vars::Dynamic::BashCmds | crate::vars::Dynamic::BashAliases)
            )
        }) {
            vp.refresh_dynamic(&name);
        }
    }
    // `${!a[@]}`: the keys of an array.
    if p.prefix == ParamPrefix::Indirect
        && is_list
        && p.name == ParamName::Var
        && (matches!(p.op, ParamOp::None)
            || (matches!(p.op, ParamOp::Default { .. })
                && vp
                    .vars
                    .get(&vp.resolve(code.ast.text(p.name_span)))
                    .is_some_and(|v| v.keys().is_empty())))
    {
        let name = vp.resolve(code.ast.text(p.name_span)).into_owned();
        let keys = vp.vars.get(&name).map(|v| v.keys()).unwrap_or_default();
        let star = matches!(p.index, Some(Subscript::Star));
        // `${!a[@]-DEF}` of an empty array: no keys is unset.
        if keys.is_empty()
            && let ParamOp::Default { kind, word, .. } = &p.op
        {
            match kind {
                DefaultKind::Use => return expand_operand(vp, code, word, quoted, f).await,
                DefaultKind::Alternative => return Ok(()),
                _ => return bad(vp).await,
            }
        }
        // Unquoted with an empty IFS, `${!a[*]}` is one word, joined by spaces (bash).
        if star && !quoted && f.ifs.is_empty() {
            return emit_val(vp, f, Val::Str(keys.join(&b' ')), quoted);
        }
        return emit_val(vp, f, Val::List(keys, star), quoted);
    }
    // `${x:o:l}` on arrays and `$@` slices by index, so it reads the source itself.
    // `${x:}`: no offset and no length (`${x: }` and `${x::1}` are offset 0).
    if let ParamOp::Substring {
        offset,
        length: None,
    } = &p.op
        && offset.span.start == offset.span.end
    {
        return bad(vp).await;
    }
    if let ParamOp::Substring { offset, length } = &p.op
        && p.prefix == ParamPrefix::None
        && (is_list || matches!(p.name, ParamName::Special(b'@' | b'*')))
        && !(p.name == ParamName::Var && is_scalar(vp, code.ast.text(p.name_span)))
    {
        let label = substring_label(code, p, offset);
        let off = arith_word_in(vp, code, offset, &label).await?;
        let len = match length {
            Some(w) => Some(arith_word_in(vp, code, w, &label).await?),
            None => None,
        };
        let star = matches!(p.index, Some(Subscript::Star)) || p.name == ParamName::Special(b'*');
        let items = if p.name == ParamName::Var {
            let name = vp.resolve(code.ast.text(p.name_span)).into_owned();
            slice_array(vp, &name, off, len)
        } else {
            let mut all = vec![(0, vp.arg0.clone())];
            all.extend(
                vp.args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| (i as i64 + 1, a.clone())),
            );
            let past = vp.args.len() as i64 + 1;
            slice_items(&all, off, len, past)
        };
        let items = match items {
            Ok(items) => items,
            Err(msg) => {
                let msg = length
                    .as_ref()
                    .map_or(msg.as_str(), |w| code.ast.text(w.span));
                vp.error(&format!("{msg}: substring expression < 0")).await;
                return Err(Unwind::Abort(1));
            }
        };
        return emit_val(vp, f, Val::List(items, star), quoted);
    }
    if matches!(p.name, ParamName::Special(b'$') | ParamName::Var) {
        check_pid(vp, code.ast.text(p.name_span).as_bytes()).await?;
    }
    let mut val = match p.name {
        // `$LINENO`: the line of the command running (in a trap, the line it fired at).
        ParamName::Var if code.ast.text(p.name_span) == "LINENO" && p.index.is_none() => {
            Val::Str(vp.line.to_string().into_bytes())
        }
        ParamName::Var
            if code.ast.text(p.name_span) == "LINENO"
                && matches!(p.index, Some(Subscript::At | Subscript::Star)) =>
        {
            Val::List(
                vec![vp.line.to_string().into_bytes()],
                matches!(p.index, Some(Subscript::Star)),
            )
        }
        ParamName::Var => match vp.target(code.ast.text(p.name_span)) {
            // A nameref to an element (`declare -n r='a[2]'`).
            Ok((name, Some(sub))) if p.index.is_none() => match &sub[..] {
                b"@" | b"*" => {
                    listing(vp, &listed, var_bytes(vp, &name)).await?;
                    let values = vp.vars.get(&name).map(|v| v.values()).unwrap_or_default();
                    Val::List(values, sub == b"*")
                }
                _ => {
                    let sub = expand_sub_text(vp, &sub).await?;
                    element(vp, &name, &sub).await?
                }
            },
            // A subscript on a reference to an element: nothing (bash).
            Ok((_, Some(_))) => match p.index {
                Some(Subscript::At) => Val::List(Vec::new(), false),
                Some(Subscript::Star) => Val::List(Vec::new(), true),
                _ => Val::Unset,
            },
            Ok((name, None)) => {
                vp.refresh_dynamic(&name);
                // `${#a[@]}` counts the elements without copying them: a loop testing
                // it against a large array was quadratic.
                if p.prefix == ParamPrefix::Length
                    && matches!(p.op, ParamOp::None)
                    && matches!(p.index, Some(Subscript::At | Subscript::Star))
                {
                    // `set -u`: counting an array that was never given a value is an
                    // error that ends a non-interactive shell with status 1 (bash).
                    if vp.opts.get(SetOpt::Nounset)
                        && vp
                            .vars
                            .get(&name)
                            .is_none_or(|v| v.declared_only || v.value == crate::vars::Value::Unset)
                    {
                        vp.error(&format!("{name}: unbound variable")).await;
                        return Err(match vp.opts.interactive {
                            true => Unwind::Abort(1),
                            false => Unwind::Exit(1),
                        });
                    }
                    let n = vp.vars.get(&name).map_or(0, crate::vars::Var::count);
                    emit(f, n.to_string().as_bytes(), quoted);
                    return Ok(());
                }
                // `${#a[-9]}` before the start of an indexed array or scalar abandons the
                // command line (bash), where `${a[-9]}` only warns.
                if p.prefix == ParamPrefix::Length
                    && matches!(p.op, ParamOp::None)
                    && let Some(Subscript::Expr(w)) = &p.index
                    && matches!(
                        vp.vars.get(&name).map(|v| &v.value),
                        Some(crate::vars::Value::Indexed(_) | crate::vars::Value::Str(_))
                    )
                {
                    let (sub, _) = expand_single(vp, code, w, Ctx::Arith).await?;
                    match crate::arith::expanding!(vp, |vp| vp.resolve_read(&name, &sub))? {
                        Ok(Some(i)) => {
                            let utf8 = vp.utf8();
                            let n = vp
                                .elem(&name, i)
                                .map_or(0, |s| pattern::units(&s, utf8).0.len());
                            emit(f, n.to_string().as_bytes(), quoted);
                            return Ok(());
                        }
                        Ok(None) => {
                            let msg = format!("{}]: bad array subscript", code.ast.text(w.span));
                            vp.error(&msg).await;
                            return Err(Unwind::Abort(1));
                        }
                        Err(msg) => {
                            vp.error(&msg).await;
                            return Err(match std::mem::take(&mut vp.sub_fatal) {
                                true => vp.subscript_unwind(),
                                false => Unwind::Abort(1),
                            });
                        }
                    }
                }
                match p.index {
                    Some(Subscript::At | Subscript::Star) => {
                        listing(vp, &listed, var_bytes(vp, &name)).await?
                    }
                    None => {
                        let bytes = vp.vars.value(&name).map_or(0, |v| heap(v.len()));
                        listing(vp, &listed, bytes).await?
                    }
                    Some(Subscript::Expr(_)) => {}
                }
                lookup_var(vp, code, &name, &p.index).await?
            }
            Err(msg) => {
                vp.error(&format!("warning: {msg}")).await;
                Val::Unset
            }
        },
        ParamName::Positional | ParamName::Special(_) => {
            if matches!(p.name, ParamName::Special(b'@' | b'*')) {
                listing(vp, &listed, list_bytes(&vp.args)).await?;
            }
            let val = by_name(vp, name_text).unwrap_or(Val::Unset);
            if let Val::Str(s) = &val {
                listing(vp, &listed, heap(s.capacity())).await?;
            }
            val
        }
    };

    // `set -u` (D1282): an unset parameter is an error unless an operator handles it.
    if matches!(val, Val::Unset)
        && p.prefix != ParamPrefix::Indirect
        && !matches!(p.op, ParamOp::Default { .. } | ParamOp::Names { .. })
        && vp.opts.get(SetOpt::Nounset)
    {
        let mut name = String::new();
        if !p.braced && p.name != ParamName::Var {
            name.push('$');
        }
        name.push_str(&String::from_utf8_lossy(name_text));
        if let Some(Subscript::Expr(w)) = &p.index {
            name.push_str(&format!("[{}]", code.ast.text(w.span)));
        }
        return unbound(vp, &name).await;
    }
    let mut via = None;
    match p.prefix {
        ParamPrefix::None => {}
        ParamPrefix::Length => {
            let utf8 = vp.utf8();
            let n = match &val {
                Val::Unset => 0,
                Val::Str(s) => pattern::unit_vec(s, utf8).len(),
                Val::List(l, _) => l.len(),
            };
            emit(f, n.to_string().as_bytes(), quoted);
            return Ok(());
        }
        ParamPrefix::Indirect => {
            if let ParamOp::Names { star } = p.op {
                let prefix = code.ast.text(p.name_span);
                let mut names: Vec<Vec<u8>> = vp
                    .vars
                    .iter()
                    .filter(|(n, v)| n.starts_with(prefix) && v.value != crate::vars::Value::Unset)
                    .map(|(n, _)| n.as_bytes().to_vec())
                    .collect();
                names.sort();
                // Unquoted with an empty IFS, `${!p*}` is one word (bash).
                if star && !quoted && f.ifs.is_empty() {
                    return emit_val(vp, f, Val::Str(names.concat()), quoted);
                }
                return emit_val(vp, f, Val::List(names, star), quoted);
            }
            // A nameref: `${!ref}` is the name it refers to.
            if p.name == ParamName::Var
                && let Some(v) = vp
                    .vars
                    .get(code.ast.text(p.name_span))
                    .filter(|v| v.nameref)
            {
                // Through a chain of namerefs: the last name.
                let first = v.get().map(<[u8]>::to_vec);
                val = if matches!(p.index, Some(Subscript::Expr(_))) {
                    Val::Unset
                } else {
                    match vp.resolve_checked(code.ast.text(p.name_span)) {
                        Ok(n) if first.is_some() => Val::Str(n.as_bytes().to_vec()),
                        _ => first.map_or(Val::Unset, Val::Str),
                    }
                };
            } else if matches!(val, Val::Unset)
                && p.name == ParamName::Var
                && vp
                    .var_ref(code.ast.text(p.name_span))
                    .is_some_and(crate::vars::Var::is_array)
            {
            } else {
                let target = match &val {
                    Val::Str(s) => Some(s.clone()),
                    Val::Unset
                        if p.name == ParamName::Var
                            && vp
                                .vars
                                .get(code.ast.text(p.name_span))
                                .is_some_and(|v| v.is_array()) =>
                    {
                        None
                    }
                    // `${!1}` with $1 unset expands to nothing (bash 5.2).
                    Val::Unset if p.name == ParamName::Positional => {
                        if vp.opts.get(SetOpt::Nounset) && !matches!(p.op, ParamOp::Default { .. }) {
                            return unbound(vp, &format!("!{}", String::from_utf8_lossy(name_text)))
                                .await;
                        }
                        None
                    }
                    Val::Unset => {
                        vp.error(&format!(
                            "{}: invalid indirect expansion",
                            String::from_utf8_lossy(name_text)
                        ))
                        .await;
                        return Err(Unwind::Abort(1));
                    }
                    Val::List(l, _) if !l.is_empty() && is_list => Some(l.join(&b' ')),
                    Val::List(..) if is_list => {
                        vp.error(&format!(
                            "{}[{}]: invalid indirect expansion",
                            String::from_utf8_lossy(name_text),
                            if matches!(p.index, Some(Subscript::Star)) {
                                '*'
                            } else {
                                '@'
                            }
                        ))
                        .await;
                        return Err(Unwind::Abort(1));
                    }
                    Val::List(..) => return bad(vp).await,
                };
                if let Some(target) = target {
                    via = Some(target.clone());
                    val = match indirect(vp, code, &target, &listed).await? {
                        Some(Val::Unset)
                            if vp.opts.get(SetOpt::Nounset)
                                && !matches!(p.op, ParamOp::Default { .. }) =>
                        {
                            return unbound(
                                vp,
                                &format!("!{}", String::from_utf8_lossy(name_text)),
                            )
                            .await;
                        }
                        Some(v) => v,
                        None => {
                            vp.error(&format!(
                                "{}: invalid variable name",
                                String::from_utf8_lossy(&target)
                            ))
                            .await;
                            return Err(Unwind::Abort(1));
                        }
                    };
                }
            }
        }
    }

    let utf8 = vp.utf8();
    let mopts = vp.match_opts(false);
    match &p.op {
        ParamOp::None => emit_val(vp, f, val, quoted),
        ParamOp::Default { kind, colon, word } => {
            let is_set = match &val {
                Val::Unset => false,
                Val::Str(s) => !(*colon && s.is_empty()),
                Val::List(l, _) if via.is_some() => !l.is_empty(),
                // `"$*"` with `:` is null when it joins to nothing; `$@` when it has no
                // elements or one empty one.
                Val::List(l, true) if *colon && quoted => !l.join(&ifs_first(vp)[..]).is_empty(),
                Val::List(l, _) => {
                    !l.is_empty() && !(*colon && l.iter().all(|s| s.is_empty()) && l.len() == 1)
                }
            };
            match kind {
                DefaultKind::Use => {
                    if is_set {
                        emit_val(vp, f, val, quoted)
                    } else {
                        expand_operand(vp, code, word, quoted, f).await
                    }
                }
                DefaultKind::Alternative => {
                    if is_set {
                        expand_operand(vp, code, word, quoted, f).await
                    } else {
                        // Quoted, an unset `${x+…}` is an empty word; an empty `$@`
                        // is none.
                        if quoted && !matches!(val, Val::List(_, false)) {
                            f.quoted(b"");
                        }
                        Ok(())
                    }
                }
                DefaultKind::Assign => {
                    if is_set {
                        return emit_val(vp, f, val, quoted);
                    }
                    if let Some(t) = via {
                        let elem = t
                            .iter()
                            .position(|&b| b == b'[')
                            .filter(|&o| t.ends_with(b"]") && is_name(&t[..o]))
                            .map(|o| (o, &t[o + 1..t.len() - 1]))
                            .filter(|e| e.1 != b"@" && e.1 != b"*");
                        if !is_name(&t) && elem.is_none() {
                            vp.error(&format!(
                                "${}: cannot assign in this way",
                                String::from_utf8_lossy(&t)
                            ))
                            .await;
                            return Err(Unwind::Abort(1));
                        }
                        let v = {
                            let mut sub = Fields::new(vp, false);
                            sub.assign = f.assign;
                            expand_operand(vp, code, word, quoted, &mut sub).await?;
                            sub.finish_word();
                            sub.joined()
                        };
                        let r = match elem {
                            Some((o, sub)) => {
                                let name = String::from_utf8_lossy(&t[..o]).into_owned();
                                let sub = expand_sub_text(vp, sub).await?;
                                vp.assign_elem(&name, &sub, v.clone(), false)
                            }
                            None => vp.assign(&String::from_utf8_lossy(&t), v.clone()),
                        };
                        if let Err(msg) = r {
                            vp.error(&msg).await;
                            return Err(Unwind::Abort(1));
                        }
                        let v = match elem {
                            None => vp
                                .var(&String::from_utf8_lossy(&t))
                                .map(<[u8]>::to_vec)
                                .unwrap_or(v),
                            Some(_) => v,
                        };
                        emit(f, &v, quoted);
                        return Ok(());
                    }
                    if p.name != ParamName::Var
                        || matches!(p.index, Some(Subscript::At | Subscript::Star))
                    {
                        vp.error(&format!(
                            "${}: cannot assign in this way",
                            String::from_utf8_lossy(name_text)
                        ))
                        .await;
                        return Err(Unwind::Abort(1));
                    }
                    // The operand as `${x-word}` would expand it, as one word.
                    let v = {
                        let mut sub = Fields::new(vp, false);
                        sub.assign = f.assign;
                        expand_operand(vp, code, word, quoted, &mut sub).await?;
                        sub.finish_word();
                        sub.joined()
                    };
                    let name = code.ast.text(p.name_span);
                    let r = match &p.index {
                        Some(Subscript::Expr(w)) => {
                            let ctx = subscript_ctx(vp, name);
                            let (sub, _) = expand_single(vp, code, w, ctx).await?;
                            vp.assign_elem(name, &sub, v.clone(), false)
                        }
                        _ => vp.assign(name, v.clone()),
                    };
                    if let Err(msg) = r {
                        vp.error(&msg).await;
                        return Err(Unwind::Abort(1));
                    }
                    // The value as assigned (`-i`, `-u`, … applied).
                    let v = match &p.index {
                        None => vp.var(name).map(<[u8]>::to_vec).unwrap_or(v),
                        _ => v,
                    };
                    emit(f, &v, quoted);
                    Ok(())
                }
                DefaultKind::Error => {
                    if is_set {
                        return emit_val(vp, f, val, quoted);
                    }
                    let (msg, _) = expand_single(vp, code, word, Ctx::Word).await?;
                    let msg = if msg.is_empty() {
                        if *colon {
                            "parameter null or not set".to_string()
                        } else {
                            "parameter not set".to_string()
                        }
                    } else {
                        String::from_utf8_lossy(&msg).into_owned()
                    };
                    // bash names the parameter as written, subscript and all (`a[0]`).
                    let sub = match &p.index {
                        None => String::new(),
                        Some(Subscript::At) => "[@]".into(),
                        Some(Subscript::Star) => "[*]".into(),
                        Some(Subscript::Expr(w)) => format!("[{}]", code.ast.text(w.span)),
                    };
                    vp.error(&format!(
                        "{}{}{sub}: {msg}",
                        if via.is_some() { "!" } else { "" },
                        String::from_utf8_lossy(name_text)
                    ))
                    .await;
                    Err(unset_error(vp))
                }
            }
        }
        ParamOp::RemovePrefix { longest, pattern } | ParamOp::RemoveSuffix { longest, pattern } => {
            let suffix = matches!(p.op, ParamOp::RemoveSuffix { .. });
            let pat = expand_pattern(vp, code, pattern).await?;
            let val = map_val(val, |s| {
                pattern::remove_affix_with(s, &pat, suffix, *longest, mopts)
            });
            emit_val(vp, f, val, quoted)
        }
        ParamOp::Replace {
            kind,
            pattern,
            replacement,
        } => {
            let pat = expand_pattern(vp, code, pattern).await?;
            // `patsub_replacement`: an unquoted `&` is the match (D1325).
            let rep = match replacement {
                Some(w) if vp.opts.shopt(Shopt::PatsubReplacement) => {
                    let mut f = Fields::new(vp, false);
                    f.rep = true;
                    let pieces: Vec<Piece> = w.parts.iter().map(Piece::Part).collect();
                    expand_pieces(vp, code, &pieces, false, &mut f, Ctx::Word).await?;
                    f.finish_word();
                    let pat: Vec<u8> = f.out.into_iter().flat_map(|x| x.pat).collect();
                    pattern::replacement(&pat)
                }
                Some(w) => vec![pattern::Rep::Lit(
                    expand_single(vp, code, w, Ctx::Word).await?.0,
                )],
                None => Vec::new(),
            };
            let mode = match kind {
                ReplaceKind::First => ReplaceMode::First,
                ReplaceKind::All => ReplaceMode::All,
                ReplaceKind::Prefix => ReplaceMode::Prefix,
                ReplaceKind::Suffix => ReplaceMode::Suffix,
            };
            // `nocasematch` applies to `${x/…}` but not to `${x#…}` (bash).
            let rep_opts = vp.match_opts(vp.opts.shopt(Shopt::Nocasematch));
            let whole =
                pat.is_empty() && mode != ReplaceMode::Prefix && mode != ReplaceMode::Suffix;
            if !whole {
                let grown =
                    |s: &Vec<u8>| pattern::replace_with::<usize>(s, &pat, &rep, mode, rep_opts);
                let need = match &val {
                    Val::Unset => 0,
                    Val::Str(s) => grown(s),
                    Val::List(l, _) => l.iter().map(grown).fold(0, usize::saturating_add),
                };
                built(vp, need).await;
            }
            let val = map_val(val, |s| match whole {
                true => s.to_vec(),
                false => pattern::replace_with(s, &pat, &rep, mode, rep_opts),
            });
            emit_val(vp, f, val, quoted)
        }
        ParamOp::Case { kind, pattern } => {
            let pat = match pattern {
                Some(w) => expand_pattern(vp, code, w).await?,
                None => b"?".to_vec(),
            };
            let pat = Pattern::with(&pat, mopts);
            let val = map_val(val, |s| change_case(s, *kind, &pat, utf8));
            emit_val(vp, f, val, quoted)
        }
        ParamOp::Substring { offset, length } => {
            let label = substring_label(code, p, offset);
            let off = arith_word_in(vp, code, offset, &label).await?;
            let len = match length {
                Some(w) => Some(arith_word_in(vp, code, w, &label).await?),
                None => None,
            };
            let mut err = None;
            let array = via
                .as_ref()
                .and_then(|t| t.strip_suffix(b"[@]").or_else(|| t.strip_suffix(b"[*]")))
                .filter(|b| is_name(b))
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .filter(|b| !is_scalar(vp, b));
            let val = match array {
                Some(b) => {
                    let star = via.as_ref().is_some_and(|t| t.ends_with(b"[*]"));
                    let name = vp.resolve(&b).into_owned();
                    match slice_array(vp, &name, off, len) {
                        Ok(items) => Val::List(items, star),
                        Err(e) => {
                            err = Some(e);
                            Val::Unset
                        }
                    }
                }
                // `${s[@]:off}` of a scalar: no word at all once the offset is past
                // its end (bash slices it as a one-element array there).
                None if matches!(p.index, Some(Subscript::At))
                    && match &val {
                        Val::Str(s) => past_end(off, str_len(s, utf8)),
                        Val::List(items, false) if items.len() == 1 => {
                            past_end(off, str_len(&items[0], utf8))
                        }
                        _ => false,
                    } =>
                {
                    Val::List(Vec::new(), false)
                }
                None => map_val(val, |s| match substring(s, off, len, utf8) {
                    Ok(v) => v,
                    Err(e) => {
                        err = Some(e);
                        Vec::new()
                    }
                }),
            };
            if let Some(e) = err {
                let e = length
                    .as_ref()
                    .map_or(e.as_str(), |w| code.ast.text(w.span));
                vp.error(&format!("{e}: substring expression < 0")).await;
                return Err(Unwind::Abort(1));
            }
            emit_val(vp, f, val, quoted)
        }
        ParamOp::Transform(op) => {
            let op = *op;
            let any = Pattern::new(b"?", utf8);
            match op {
                b'P' => {
                    // Decoded, then expanded like a prompt under `promptvars`.
                    let val = match val {
                        Val::Unset => Val::Unset,
                        Val::Str(s) => Val::Str(crate::builtins::set::prompt(vp, &s).await),
                        Val::List(l, star) => {
                            let mut out = Vec::with_capacity(l.len());
                            for s in &l {
                                out.push(crate::builtins::set::prompt(vp, s).await);
                            }
                            Val::List(out, star)
                        }
                    };
                    emit_val(vp, f, val, quoted)
                }
                b'Q' | b'E' | b'U' | b'L' | b'u' => {
                    let val = match (&val, op) {
                        // `@Q` of nothing is nothing, not `''`.
                        (Val::Unset, _) => Val::Unset,
                        _ => map_val(val, |s| match op {
                            b'Q' => quote(s, utf8),
                            b'E' => psh_syntax::decode_ansi_c_in(s, utf8),
                            b'U' => change_case(s, CaseKind::UpperAll, &any, utf8),
                            b'L' => change_case(s, CaseKind::LowerAll, &any, utf8),
                            _ => change_case(s, CaseKind::UpperFirst, &any, utf8),
                        }),
                    };
                    emit_val(vp, f, val, quoted)
                }
                b'A' | b'a' | b'K' | b'k' => {
                    let val = transform_var(vp, code, p, op, val, via.as_deref(), quoted);
                    emit_val(vp, f, val, quoted)
                }
                _ => bad(vp).await,
            }
        }
        ParamOp::Names { .. } => bad(vp).await,
    }
}

/// Split `s` on the bytes of `ifs` that are outside its quoted parts (`"…"`,
/// `'…'`, `$'…'`) and parentheses, dropping empty fields.
fn split_outside_quotes(s: &[u8], ifs: &[u8]) -> Vec<Vec<u8>> {
    let mut words = Vec::new();
    let mut cur = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        let close = match b {
            b'"' => Some(b'"'),
            b'\'' => Some(b'\''),
            b'$' if s.get(i + 1) == Some(&b'\'') => Some(b'\''),
            _ => None,
        };
        if let Some(c) = close {
            let escapes = b != b'\'';
            let st = i;
            i += if b == b'$' { 2 } else { 1 };
            while i < s.len() && s[i] != c {
                i += if escapes && s[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(s.len());
            cur.extend_from_slice(&s[st..i]);
            continue;
        }
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && ifs.contains(&b) {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(b);
        }
        i += 1;
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// `${x@A}`, `@a`, `@K`, `@k`: transformations that need the variable, not only
/// its value.
fn transform_var(
    vp: &Vp,
    code: &Rc<Code>,
    p: &psh_syntax::Param,
    op: u8,
    val: Val,
    via: Option<&[u8]>,
    quoted: bool,
) -> Val {
    use crate::builtins::declare::{declaration, key_quote, value_quote};
    let mut name = match p.name {
        ParamName::Var => vp.resolve(code.ast.text(p.name_span)).into_owned(),
        _ => String::new(),
    };
    // `${!ref@a}`: the variable `ref` names.
    let indirect = p.prefix == ParamPrefix::Indirect && (p.name == ParamName::Var || via.is_some());
    if indirect {
        name = match via {
            Some(t) => {
                String::from_utf8_lossy(t.split(|&b| b == b'[').next().unwrap_or(t)).into_owned()
            }
            None => vp
                .var(&name)
                .map(|v| String::from_utf8_lossy(v).into_owned())
                .unwrap_or_default(),
        };
        name = vp.resolve(&name).into_owned();
    }
    let var = match p.name {
        ParamName::Var => vp.var_ref(&name).cloned(),
        _ if indirect => vp.var_ref(&name).cloned(),
        _ => None,
    };
    let list = matches!(p.index, Some(Subscript::At | Subscript::Star));
    let star = matches!(p.index, Some(Subscript::Star));
    match op {
        b'a' => {
            let flags = var.as_ref().map_or(String::new(), |v| {
                let f = v.flags();
                if f == "-" { String::new() } else { f }
            });
            match val {
                // An array declared but never assigned still shows its attributes once;
                // an assigned empty one shows nothing.
                Val::List(items, _)
                    if items.is_empty() && var.as_ref().is_some_and(|v| v.declared_only) =>
                {
                    Val::Str(flags.into_bytes())
                }
                Val::List(items, st) => Val::List(
                    items.iter().map(|_| flags.clone().into_bytes()).collect(),
                    st,
                ),
                Val::Unset if var.is_none() => Val::Unset,
                _ => Val::Str(flags.into_bytes()),
            }
        }
        b'A' => {
            let Some(var) = var else {
                return match val {
                    Val::Str(s) if p.name != ParamName::Var => Val::Str(quote(&s, vp.utf8())),
                    _ => Val::Unset,
                };
            };
            if list && var.is_array() {
                // Quoted, `"${x[@]@A}"` is the declaration split on IFS outside its
                // quotes (`declare`, the flags, the assignment); `[*]` or unquoted,
                // one text.
                let mut d = declaration(&name, &var, vp.utf8());
                d.pop();
                if !quoted || star {
                    return Val::Str(d);
                }
                let ifs = vp.var("IFS").map_or(b" \t\n".to_vec(), <[u8]>::to_vec);
                return Val::List(split_outside_quotes(&d, &ifs), false);
            }
            let flags = var.flags();
            // `${x[@]@A}` of a scalar is `${x@A}`.
            let val = match val {
                Val::List(mut l, _) if list && l.len() == 1 => {
                    Val::Str(l.pop().unwrap_or_default())
                }
                v => v,
            };
            let Val::Str(s) = val else {
                // An array without element 0: its declaration alone.
                return if var.is_array() && !list {
                    Val::Str(format!("declare -{flags} {name}").into_bytes())
                } else {
                    Val::Unset
                };
            };
            let mut out = Vec::new();
            if flags != "-" {
                out.extend_from_slice(format!("declare -{flags} ").as_bytes());
            }
            out.extend_from_slice(name.as_bytes());
            out.push(b'=');
            out.extend_from_slice(&quote(&s, vp.utf8()));
            Val::Str(out)
        }
        _ => {
            // `@K`: key-value pairs as one quoted text; `@k`: separate words.
            let pairs: Vec<(Vec<u8>, Vec<u8>)> = match (&var, list) {
                (Some(v), true) if v.is_array() => v.keys().into_iter().zip(v.values()).collect(),
                _ => {
                    return match val {
                        Val::Str(s) => Val::Str(quote(&s, vp.utf8())),
                        Val::List(items, st) => {
                            Val::List(items.iter().map(|s| quote(s, vp.utf8())).collect(), st)
                        }
                        other => other,
                    };
                }
            };
            if op == b'k' {
                return Val::List(pairs.into_iter().flat_map(|(k, v)| [k, v]).collect(), star);
            }
            let assoc = var.as_ref().is_some_and(|v| v.is_assoc());
            // An empty associative array's `@K` is no word at all.
            if assoc && pairs.is_empty() {
                return Val::List(Vec::new(), false);
            }
            let mut out = Vec::new();
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                if assoc {
                    out.extend_from_slice(&key_quote(k, vp.utf8()));
                } else {
                    out.extend_from_slice(k);
                }
                out.push(b' ');
                out.extend_from_slice(&value_quote(v, vp.utf8()));
            }
            if assoc {
                out.push(b' ');
            }
            Val::Str(out)
        }
    }
}

/// `${x@P}`: the prompt escapes of a non-interactive shell.
pub(crate) fn prompt(vp: &Vp, s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i] != b'\\' || i + 1 >= s.len() {
            out.push(s[i]);
            i += 1;
            continue;
        }
        let c = s[i + 1];
        i += 2;
        match c {
            b'a' => out.push(7),
            b'e' => out.push(0x1b),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b'\\' => out.push(b'\\'),
            b'$' => out.push(b'$'),
            b's' => out.extend_from_slice(vp.msg_name().as_bytes()),
            b'v' => out.extend_from_slice(b"5.3"),
            b'u' => out.extend_from_slice(vp.var("USER").unwrap_or_default()),
            b'w' | b'W' => {
                let pwd = vp.var("PWD").unwrap_or_default().to_vec();
                let home = vp.var("HOME").unwrap_or_default().to_vec();
                let shown = if !home.is_empty() && pwd.starts_with(&home) {
                    let mut v = b"~".to_vec();
                    v.extend_from_slice(&pwd[home.len()..]);
                    v
                } else {
                    pwd
                };
                if c == b'W' {
                    let base = shown
                        .rsplit(|&b| b == b'/')
                        .next()
                        .unwrap_or_default()
                        .to_vec();
                    out.extend_from_slice(if base.is_empty() { &shown } else { &base });
                } else {
                    out.extend_from_slice(&shown);
                }
            }
            b'[' | b']' => {}
            b'0'..=b'7' => {
                // `\nnn`: up to three octal digits.
                let mut n = u32::from(c - b'0');
                let mut k = 1;
                while k < 3 && i < s.len() && (b'0'..=b'7').contains(&s[i]) {
                    n = n * 8 + u32::from(s[i] - b'0');
                    i += 1;
                    k += 1;
                }
                out.push((n & 0xff) as u8);
            }
            _ => {
                out.push(b'\\');
                out.push(c);
            }
        }
    }
    out
}

/// The value of a variable for `${name}`, `${name[sub]}`, `${name[@]}`.
async fn lookup_var(
    vp: &mut Vp,
    code: &Rc<Code>,
    name: &str,
    index: &Option<Subscript>,
) -> Result<Val, Unwind> {
    match index {
        None => Ok(vp
            .vars
            .value(name)
            .map_or(Val::Unset, |v| Val::Str(v.to_vec()))),
        Some(Subscript::At) | Some(Subscript::Star) => {
            let values = vp.vars.get(name).map(|v| v.values()).unwrap_or_default();
            Ok(Val::List(values, matches!(index, Some(Subscript::Star))))
        }
        Some(Subscript::Expr(w)) => {
            let ctx = subscript_ctx(vp, name);
            let (sub, _) = expand_single(vp, code, w, ctx).await?;
            element(vp, name, &sub).await
        }
    }
}

pub(crate) fn subscript_ctx(vp: &Vp, name: &str) -> Ctx {
    match vp.vars.get(&vp.resolve(name)) {
        Some(v) if v.is_assoc() => Ctx::Word,
        _ => Ctx::Arith,
    }
}

/// `name[sub]` with `sub` expanded: an associative key or an arithmetic index.
async fn element(vp: &mut Vp, name: &str, sub: &[u8]) -> Result<Val, Unwind> {
    match crate::arith::expanding!(vp, |vp| vp.get_elem(name, sub))? {
        Ok(v) => Ok(v.map_or(Val::Unset, Val::Str)),
        Err(msg) if msg.ends_with("bad array subscript") => {
            // A reference before the start: an error, but the word goes on empty.
            vp.error(&msg).await;
            Ok(Val::Unset)
        }
        Err(msg) => {
            vp.error(&msg).await;
            // A subscript that is not arithmetic ends a `-c` script (bash).
            match std::mem::take(&mut vp.sub_fatal) {
                true => Err(vp.subscript_unwind()),
                false => Err(Unwind::Abort(1)),
            }
        }
    }
}

/// `$$` or `$BASHPID` where psh has no process id to give (D1413): a nested `bash`/`sh`
/// (`$$`, `BASHPID`) or a subshell (`BASHPID`). An expansion error that ends the shell,
/// as `${x:?}` does.
async fn check_pid(vp: &Vp, name: &[u8]) -> Result<(), Unwind> {
    let missing = match name {
        b"$" => vp.shell_pid.is_none(),
        b"BASHPID" => vp.bashpid.is_none(),
        _ => false,
    };
    if !missing {
        return Ok(());
    }
    vp.error(&pid_error(vp, name)).await;
    Err(Unwind::Exit(expansion_exit_status(vp)))
}

/// The message for a process id psh cannot give (D1413).
pub(crate) fn pid_error(vp: &Vp, name: &[u8]) -> String {
    let what = if vp.shell_pid.is_none() {
        "this shell"
    } else {
        "this subshell"
    };
    let name = if name == b"$" { "$$" } else { "BASHPID" };
    format!("{name}: {what} runs inside psh and has no process id")
}

/// `${!name}`: the value of the variable (or `a[sub]`, `a[@]`, positional) named by
/// `target`; `None` if it is not a valid name.
async fn indirect(
    vp: &mut Vp,
    code: &Rc<Code>,
    target: &[u8],
    listed: &Lease,
) -> Result<Option<Val>, Unwind> {
    check_pid(vp, target).await?;
    if let Some(open) = target.iter().position(|&b| b == b'[')
        && target.ends_with(b"]")
        && is_name(&target[..open])
        && quotes_closed(&target[open + 1..target.len() - 1])
    {
        let name = vp
            .resolve(&String::from_utf8_lossy(&target[..open]))
            .into_owned();
        let sub = &target[open + 1..target.len() - 1];
        let _ = code;
        return Ok(Some(match sub {
            b"@" | b"*" => {
                listing(vp, listed, var_bytes(vp, &name)).await?;
                let values = vp.vars.get(&name).map(|v| v.values()).unwrap_or_default();
                Val::List(values, sub == b"*")
            }
            _ => {
                let sub = expand_sub_text(vp, sub).await?;
                element(vp, &name, &sub).await?
            }
        }));
    }
    if is_name(target) {
        let name = String::from_utf8_lossy(target).into_owned();
        vp.refresh_dynamic(&name);
        return Ok(Some(
            vp.var(&name).map_or(Val::Unset, |v| Val::Str(v.to_vec())),
        ));
    }
    Ok(by_name(vp, target))
}

fn quotes_closed(s: &[u8]) -> bool {
    let (mut single, mut double, mut escaped) = (false, false, false);
    for &b in s {
        match b {
            _ if escaped => escaped = false,
            b'\\' if !single => escaped = true,
            b'\'' if !double => single = !single,
            b'"' if !single => double = !double,
            _ => {}
        }
    }
    !single && !double && !escaped
}

/// An arithmetic word (offsets, lengths): expanded, then evaluated.
/// The parameter of ${x:offset:length} as written (!r, a[@], #), which bash names
/// before an arithmetic error in the offset or length (it sets this_command_name to it).
fn substring_label(code: &Rc<Code>, p: &psh_syntax::Param, offset: &Word) -> String {
    let start = p.name_span.start - u32::from(p.prefix == ParamPrefix::Indirect);
    if offset.span.start < start {
        return String::new();
    }
    let text = code.ast.bytes(psh_syntax::Span::new(start, offset.span.start));
    let end = text.iter().rposition(|&b| b == b':').unwrap_or(text.len());
    String::from_utf8_lossy(&text[..end]).into_owned()
}

/// An offset or length of ${x:offset:length}: an arithmetic error names the parameter.
async fn arith_word_in(
    vp: &mut Vp,
    code: &Rc<Code>,
    w: &Word,
    label: &str,
) -> Result<i64, Unwind> {
    let (text, _) = expand_single(vp, code, w, Ctx::Arith).await?;
    let r = crate::arith::expanding!(vp, |vp| crate::arith::eval(vp, &text))?;
    crate::arith::notes(vp).await;
    match r {
        Ok(v) => Ok(v),
        Err(msg) if label.is_empty() => {
            vp.error(&msg).await;
            Err(Unwind::Abort(1))
        }
        Err(msg) => {
            vp.error(&format!("{label}: {msg}")).await;
            Err(Unwind::Abort(1))
        }
    }
}

/// A set variable that is not an array (`${s[@]:1:2}` slices its string, bash), LINENO
/// included.
fn is_scalar(vp: &mut Vp, name: &str) -> bool {
    if name == "LINENO" {
        return true;
    }
    let name = vp.resolve(name).into_owned();
    vp.refresh_dynamic(&name);
    matches!(
        vp.vars.get(&name).map(|v| &v.value),
        Some(crate::vars::Value::Str(_))
    )
}

/// `${a[@]:off:len}`: elements by index (`off` counts from after the last index when
/// negative), at most `len` of them.
fn slice_array(vp: &Vp, name: &str, off: i64, len: Option<i64>) -> Result<Vec<Vec<u8>>, String> {
    let items: Vec<(i64, Vec<u8>)> = match vp.vars.get(name).map(|v| &v.value) {
        Some(crate::vars::Value::Indexed(m)) => m.iter().map(|(k, v)| (*k, v.clone())).collect(),
        // bash numbers the elements of an associative array from 1, like positional
        // parameters, and offset 0 starts at the first.
        Some(crate::vars::Value::Assoc(a)) => {
            let items: Vec<(i64, Vec<u8>)> = a
                .iter()
                .enumerate()
                .map(|(i, (_, v))| (i as i64 + 1, v.to_vec()))
                .collect();
            let past = items.len() as i64;
            return slice_items(&items, if off == 0 { 1 } else { off }, len, past);
        }
        _ => Vec::new(),
    };
    let past = items.last().map_or(0, |(k, _)| *k);
    slice_items(&items, off, len, past)
}

/// A slice of numbered items. A negative length is an error, unless the slice is empty
/// anyway: no items, a negative offset before the first, or an offset beyond `past`
/// (bash: the highest subscript of an indexed array, the count of an associative one,
/// one more than `$#` for the positional parameters).
pub(crate) fn slice_items(
    items: &[(i64, Vec<u8>)],
    off: i64,
    len: Option<i64>,
    past: i64,
) -> Result<Vec<Vec<u8>>, String> {
    let start = if off < 0 {
        // One past the last index; bash's arithmetic wraps when that is i64::MAX + 1,
        // and a negative offset then selects nothing.
        let end = items.last().map_or(0, |(k, _)| k.wrapping_add(1));
        if end < 0 {
            return Ok(Vec::new());
        }
        end.saturating_add(off)
    } else {
        off
    };
    if off < 0 && start < 0 || items.is_empty() || start > past {
        return Ok(Vec::new());
    }
    if let Some(l) = len
        && l < 0
    {
        return Err(l.to_string());
    }
    let it = items
        .iter()
        .filter(|(k, _)| *k >= start)
        .map(|(_, v)| v.clone());
    Ok(match len {
        Some(l) => it.take(l as usize).collect(),
        None => it.collect(),
    })
}

/// Whether a substring offset points outside a string of `n` chars: past its end,
/// or (negative) before its start.
fn past_end(off: i64, n: i64) -> bool {
    let start = if off < 0 { n.saturating_add(off) } else { off };
    start < 0 || start > n
}

/// `${x:off:len}` on a string, by chars (UTF-8 locale) or bytes.
fn substring(s: &[u8], off: i64, len: Option<i64>, utf8: bool) -> Result<Vec<u8>, String> {
    let (u, offs) = pattern::units(s, utf8);
    let n = u.len() as i64;
    let start = if off < 0 { n.saturating_add(off) } else { off };
    if start < 0 || start > n {
        return Ok(Vec::new());
    }
    let end = match len {
        None => n,
        Some(l) if l < 0 => {
            let e = n.saturating_add(l);
            if e < start {
                return Err(l.to_string());
            }
            e
        }
        Some(l) => start.saturating_add(l).min(n),
    };
    Ok(s[offs[start as usize]..offs[end as usize]].to_vec())
}

/// `${x@Q}`: quoted for reuse as shell input.
pub(crate) fn quote(s: &[u8], utf8: bool) -> Vec<u8> {
    // Control chars and invalid UTF-8 need `$'…'`; a lone quote is `\'` (bash).
    if crate::builtins::set::needs_ansi(s, utf8) {
        return crate::builtins::set::ansi_c_quote(s, utf8);
    }
    if s == b"'" {
        return b"\\'".to_vec();
    }
    let mut out = vec![b'\''];
    for &b in s {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn change_case(s: &[u8], kind: CaseKind, pat: &Pattern, utf8: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let all = matches!(
        kind,
        CaseKind::UpperAll | CaseKind::LowerAll | CaseKind::ToggleAll
    );
    // Bytes that are not valid UTF-8 stay as they are, one character each.
    let mut i = 0;
    for chunk in s.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let mut buf = [0u8; 4];
            let enc = ch.encode_utf8(&mut buf).as_bytes();
            let applies = (all || i == 0) && pat.matches(enc, utf8);
            i += 1;
            if !applies || (!utf8 && !ch.is_ascii()) {
                out.extend_from_slice(enc);
                continue;
            }
            // Like towupper/towlower: only one-char mappings (ß stays ß).
            let one = |m: &mut dyn Iterator<Item = char>| {
                let v: Vec<char> = m.collect();
                if v.len() == 1 { v[0] } else { ch }
            };
            let up = || one(&mut ch.to_uppercase());
            let down = || one(&mut ch.to_lowercase());
            let c = match kind {
                CaseKind::UpperFirst | CaseKind::UpperAll => up(),
                CaseKind::LowerFirst | CaseKind::LowerAll => down(),
                CaseKind::ToggleFirst | CaseKind::ToggleAll => {
                    if ch.is_uppercase() {
                        down()
                    } else {
                        up()
                    }
                }
            };
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
        i += chunk.invalid().len();
        out.extend_from_slice(chunk.invalid());
    }
    out
}

pub(crate) fn list_bytes(items: &[Vec<u8>]) -> usize {
    heap(size_of_val(items)) + items.iter().map(|i| heap(i.len())).sum::<usize>()
}

fn var_bytes(vp: &Vp, name: &str) -> usize {
    vp.vars.get(name).map_or(0, crate::vars::Var::bytes)
}

async fn listing(vp: &Vp, listed: &Lease, bytes: usize) -> Result<(), Unwind> {
    if listed.grow(bytes) {
        return Ok(());
    }
    crate::sched::checkpoint(&vp.core.sched).await;
    Err(Unwind::Abort(1))
}

async fn built(vp: &Vp, bytes: usize) {
    let sched = vp.core.sched.clone();
    sched.charge(bytes);
    let _held = Lease::of(&sched, bytes);
    crate::sched::checkpoint(&sched).await;
}

fn map_val(val: Val, mut f: impl FnMut(&[u8]) -> Vec<u8>) -> Val {
    match val {
        Val::Unset => Val::Unset,
        Val::Str(s) => Val::Str(f(&s)),
        Val::List(l, star) => Val::List(l.iter().map(|s| f(s)).collect(), star),
    }
}

fn emit_val(vp: &Vp, f: &mut Fields, val: Val, quoted: bool) -> Result<(), Unwind> {
    match val {
        Val::Unset => {
            if quoted {
                f.quoted(b"");
            }
        }
        Val::Str(s) => emit(f, &s, quoted),
        Val::List(items, star) => emit_list(vp, f, &items, star, quoted),
    }
    Ok(())
}

fn emit_list(vp: &Vp, f: &mut Fields, items: &[Vec<u8>], star: bool, quoted: bool) {
    if star && (quoted || !f.split) {
        let sep = ifs_first(vp);
        let joined = items.join(&sep[..]);
        emit(f, &joined, quoted);
        return;
    }
    // Unquoted, an empty element is an empty word unless IFS has
    // whitespace or is empty, which drops it, or it is the last (bash).
    let keep_empty =
        !quoted && f.split && !f.ifs.is_empty() && !f.ifs.iter().any(|&b| is_ifs_ws(b));
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            f.field_break(quoted);
        }
        if item.is_empty() && keep_empty && i + 1 < items.len() {
            f.quoted(b"");
        } else {
            emit(f, item, quoted);
        }
    }
}

/// The word of `${x:-word}` and friends, in the quoting context of the expansion.
async fn expand_operand(
    vp: &mut Vp,
    code: &Rc<Code>,
    word: &Word,
    quoted: bool,
    f: &mut Fields,
) -> Result<(), Unwind> {
    if quoted && word.parts.is_empty() {
        f.quoted(b"");
        return Ok(());
    }
    expand_parts(vp, code, &word.parts, quoted, f, Ctx::Operand).await
}

/// Pathname expansion of the fields with unquoted pattern chars; `set -f`, `nullglob`
/// and `failglob` (D1280).
async fn glob_fields(vp: &mut Vp, f: &mut Fields) -> Result<(), Unwind> {
    if !f.out.iter().any(|x| x.glob) || vp.opts.get(SetOpt::Noglob) {
        return Ok(());
    }
    let fields = std::mem::take(&mut f.out);
    for field in fields {
        if !field.glob {
            f.out.push(field);
            continue;
        }
        let matches = glob(vp, &field.pat).await;
        if matches.is_empty() && is_pattern(&field.pat, f.extglob) {
            if vp.opts.shopt(Shopt::Failglob) {
                vp.error(&format!(
                    "no match: {}",
                    String::from_utf8_lossy(&field.text)
                ))
                .await;
                return Err(match vp.opts.get(SetOpt::Errexit) {
                    true => Unwind::Exit(1),
                    false => Unwind::Abort(1),
                });
            }
            if !vp.opts.shopt(Shopt::Nullglob) {
                f.out.push(field);
            }
        } else if matches.is_empty() {
            f.out.push(field);
        } else {
            for m in matches {
                f.out.push(Field {
                    pat: Vec::new(),
                    text: m,
                    glob: false,
                    started: true,
                });
            }
        }
    }
    Ok(())
}

/// Whether a glob pattern can match anything but itself: an unescaped `*` or `?`, or a
/// `[` with a `]` after it (a lone `[` is an ordinary char). For `nullglob`/`failglob`.
fn is_pattern(pat: &[u8], extglob: bool) -> bool {
    let mut i = 0;
    while i < pat.len() {
        match pat[i] {
            b'\\' => i += 2,
            b'*' | b'?' => return true,
            b'+' | b'@' | b'!' if extglob && pat.get(i + 1) == Some(&b'(') => return true,
            b'[' if closes_before_slash(&pat[i + 1..]) => return true,
            _ => i += 1,
        }
    }
    false
}

fn closes_before_slash(rest: &[u8]) -> bool {
    let mut i = 0;
    while i < rest.len() {
        match rest[i] {
            b'\\' => i += 2,
            b']' => return true,
            b'/' => return false,
            _ => i += 1,
        }
    }
    false
}

fn ignore_specs(v: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < v.len() {
        match v[i] {
            b'\\' => i += 2,
            b'[' => i = bracket_end(v, i + 1).unwrap_or(i + 1),
            b':' => {
                out.push(&v[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    out.push(&v[start..]);
    out
}

pub(crate) fn bracket_end(v: &[u8], mut i: usize) -> Option<usize> {
    if matches!(v.get(i), Some(b'!' | b'^')) {
        i += 1;
    }
    if v.get(i) == Some(&b']') {
        i += 1;
    }
    while i < v.len() {
        match v[i] {
            b']' => return Some(i + 1),
            b'[' if v.get(i + 1) == Some(&b':') => {
                let close = v[i + 2..].windows(2).position(|w| w == b":]")?;
                i += close + 4;
            }
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    None
}

/// Unescapes a pattern component that has no pattern chars.
fn unescape(p: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        if p[i] == b'\\' && i + 1 < p.len() {
            out.push(p[i + 1]);
            i += 2;
        } else {
            out.push(p[i]);
            i += 1;
        }
    }
    out
}

/// The paths matching a pattern, sorted; empty if none.
pub(crate) async fn glob(vp: &Vp, pat: &[u8]) -> Vec<Vec<u8>> {
    let opts = vp.match_opts(vp.opts.shopt(Shopt::Nocaseglob));
    // A non-empty GLOBIGNORE turns dotglob on (bash).
    let ignore: Vec<Vec<Pattern>> = vp
        .var("GLOBIGNORE")
        .filter(|v| !v.is_empty())
        .map(|v| {
            ignore_specs(v)
                .into_iter()
                .filter(|p| !p.is_empty())
                .map(|p| {
                    p.split(|&b| b == b'/')
                        .map(|c| Pattern::with(c, opts))
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default();
    let globignore = vp.var("GLOBIGNORE").is_some_and(|v| !v.is_empty());
    let dotglob = vp.opts.shopt(Shopt::Dotglob) || globignore;
    let globstar = vp.opts.shopt(Shopt::Globstar);
    let absolute = pat.first() == Some(&b'/');
    let comps: Vec<&[u8]> = pat
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    let join = |a: &[u8], b: &[u8]| {
        let mut v = a.to_vec();
        if !v.is_empty() && v.last() != Some(&b'/') {
            v.push(b'/');
        }
        v.extend_from_slice(b);
        v
    };
    let is_dir = |p: Vec<u8>| async move {
        vp.host()
            .stat(&p, true)
            .await
            .is_ok_and(|m| m.kind == crate::host::FileKind::Dir)
    };
    // (shown path, absolute path)
    let mut cur: Vec<(Vec<u8>, Vec<u8>)> = vec![if absolute {
        (b"/".to_vec(), b"/".to_vec())
    } else {
        (Vec::new(), vp.cwd.clone())
    }];
    for (i, comp) in comps.iter().enumerate() {
        let last = i + 1 == comps.len();
        let mut next = Vec::new();
        if globstar && *comp == b"**" {
            // `**`: this directory and every one below it (and, last, every file).
            let mut stack: Vec<(Vec<u8>, Vec<u8>)> = cur.clone();
            while let Some((shown, abs)) = stack.pop() {
                let Ok(mut entries) = vp.host().read_dir(&abs).await else {
                    continue;
                };
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for e in entries.into_iter().rev() {
                    if e.name.first() == Some(&b'.') && !dotglob {
                        continue;
                    }
                    let full = join(&abs, &e.name);
                    let shown_e = join(&shown, &e.name);
                    // Symlinks to directories are not followed (bash).
                    let dir = vp
                        .host()
                        .stat(&full, false)
                        .await
                        .is_ok_and(|m| m.kind == crate::host::FileKind::Dir);
                    if dir {
                        stack.push((shown_e.clone(), full.clone()));
                    }
                    // Last, `**` is every file too, unless the pattern ends in `/`.
                    if dir || (last && !pat.ends_with(b"/")) {
                        next.push((shown_e, full));
                    }
                }
            }
            // Zero levels: the starting directories themselves (`a/**` lists `a/`;
            // the current directory is never listed).
            for c in &cur {
                if !c.0.is_empty() {
                    let mut shown = c.0.clone();
                    if last && shown.last() != Some(&b'/') {
                        shown.push(b'/');
                    }
                    next.push((shown, c.1.clone()));
                } else if !last {
                    next.push(c.clone());
                }
            }
        } else if !pattern::has_glob_chars_ext(comp, opts.extglob) {
            let name = unescape(comp);
            for (shown, abs) in &cur {
                let p = join(abs, &name);
                if last || is_dir(p.clone()).await {
                    next.push((join(shown, &name), p));
                }
            }
            if last {
                // The final literal component must exist.
                let mut kept = Vec::new();
                for (s, p) in next {
                    if vp.host().stat(&p, false).await.is_ok() {
                        kept.push((s, p));
                    }
                }
                next = kept;
            }
        } else {
            let p = Pattern::with(comp, opts);
            let dot_ok = comp.first() == Some(&b'.') || dotglob;
            // `dir/*/`: only directories.
            let need_dir = !last || pat.ends_with(b"/");
            // `shopt -u globskipdots`: `.*` also matches `.` and `..`.
            let dots = comp.first() == Some(&b'.') && !vp.opts.shopt(Shopt::Globskipdots);
            for (shown, abs) in &cur {
                let Ok(mut entries) = vp.host().read_dir(abs).await else {
                    continue;
                };
                if dots {
                    for d in [&b"."[..], b".."] {
                        entries.push(crate::host::DirEntry { name: d.to_vec() });
                    }
                }
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for e in entries {
                    if e.name.first() == Some(&b'.') && !dot_ok {
                        continue;
                    }
                    if !p.matches(&e.name, opts.utf8) {
                        continue;
                    }
                    let full = join(abs, &e.name);
                    if need_dir && !is_dir(full.clone()).await {
                        continue;
                    }
                    next.push((join(shown, &e.name), full));
                }
            }
        }
        cur = next;
        if cur.is_empty() {
            return Vec::new();
        }
    }
    let mut out: Vec<Vec<u8>> = cur.into_iter().map(|(s, _)| s).collect();
    if globignore {
        out.retain(|o| {
            let base = o.rsplit(|&b| b == b'/').next().unwrap_or(o);
            base != b"."
                && base != b".."
                && !ignore.iter().any(|p| {
                    p.len() == o.split(|&b| b == b'/').count()
                        && p.iter()
                            .zip(o.split(|&b| b == b'/'))
                            .all(|(p, c)| p.matches(c, opts.utf8))
                })
        });
    }
    if pat.ends_with(b"/") {
        for o in &mut out {
            if o.last() != Some(&b'/') {
                o.push(b'/');
            }
        }
    }
    match vp.collates() {
        true => out.sort_by(|a, b| collate(a, b)),
        false => out.sort(),
    }
    out.dedup();
    out
}

fn collate(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    const PUNCT: &[u8] = b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    let alnum =
        |s: &[u8]| -> Vec<u8> { s.iter().copied().filter(|c| !PUNCT.contains(c)).collect() };
    let (x, y) = (alnum(a), alnum(b));
    let folded = |s: &[u8]| s.to_ascii_lowercase();
    let rank = |s: &[u8]| -> Vec<usize> {
        s.iter()
            .map(|c| PUNCT.iter().position(|p| p == c).unwrap_or(PUNCT.len()))
            .collect()
    };
    folded(&x)
        .cmp(&folded(&y))
        .then_with(|| {
            x.iter()
                .map(|c| c.is_ascii_uppercase())
                .cmp(y.iter().map(|c| c.is_ascii_uppercase()))
        })
        .then_with(|| rank(a).cmp(&rank(b)))
        .then_with(|| a.cmp(b))
}

/// Assignment values, for exec.
pub(crate) async fn assign_value(
    vp: &mut Vp,
    code: &Rc<Code>,
    word: &Word,
) -> Result<(Vec<u8>, Option<i32>), Unwind> {
    expand_single(vp, code, word, Ctx::Assign).await
}

/// The elements of a compound assignment `(…)`: `[key]=value` elements are expanded
/// like assignment values; plain elements like command words (split, globbed), each
/// field an element.
pub(crate) async fn expand_array_lit(
    vp: &mut Vp,
    code: &Rc<Code>,
    lit: &psh_syntax::ArrayLit,
) -> Result<(Vec<crate::arrays::ArrayItem>, Option<i32>), Unwind> {
    let (items, status, _held) = expand_array_items(vp, code, lit).await?;
    Ok((items, status))
}

async fn item_room(
    vp: &Vp,
    held: &Lease,
    items: &mut Vec<crate::arrays::ArrayItem>,
    more: usize,
) -> Result<(), Unwind> {
    let cap = items.capacity();
    let want = items.len() + more;
    if want <= cap {
        return Ok(());
    }
    let want = want.max(2 * cap);
    let size = size_of::<crate::arrays::ArrayItem>();
    listing(vp, held, heap(want * size) - heap(cap * size)).await?;
    items.reserve_exact(want - items.len());
    Ok(())
}

pub(crate) async fn expand_array_items(
    vp: &mut Vp,
    code: &Rc<Code>,
    lit: &psh_syntax::ArrayLit,
) -> Result<(Vec<crate::arrays::ArrayItem>, Option<i32>, Lease), Unwind> {
    let mut items = Vec::new();
    let mut status = None;
    let held = Lease::new(&vp.core.sched);
    for e in &lit.elems {
        match &e.key {
            Some(k) => {
                let (key, st1) = expand_single(vp, code, k, Ctx::Word).await?;
                let (value, st2) = expand_single(vp, code, &e.value, Ctx::Assign).await?;
                status = st2.or(st1).or(status);
                let src = code.ast.bytes(e.span).to_vec();
                let bytes = heap(key.capacity()) + heap(value.capacity()) + heap(src.capacity());
                listing(vp, &held, bytes).await?;
                item_room(vp, &held, &mut items, 1).await?;
                items.push(crate::arrays::ArrayItem {
                    key: Some(key),
                    value,
                    append: e.append,
                    src: Some(src),
                });
            }
            None => {
                let f = expand_words(vp, code, std::slice::from_ref(&e.value)).await?;
                status = f.subst_status.or(status);
                let (texts, fields) = f.texts();
                item_room(vp, &held, &mut items, texts.len()).await?;
                let bytes = texts.iter().map(|t| heap(t.capacity())).sum::<usize>();
                fields.set(fields.bytes() - bytes);
                held.set(held.bytes() + bytes);
                for value in texts {
                    items.push(crate::arrays::ArrayItem {
                        key: None,
                        value,
                        append: false,
                        src: None,
                    });
                }
            }
        }
    }
    Ok((items, status, held))
}

/// Whether a word starts like an assignment: `name=`, `name+=` or `name[`.
fn assignment_like(code: &Code, w: &Word) -> bool {
    let Some(p) = w.parts.first() else {
        return false;
    };
    if !matches!(p.kind, Part::Lit) {
        return false;
    }
    let t = code.ast.bytes(p.span);
    let end = t
        .iter()
        .position(|&b| b == b'=' || b == b'[' || b == b'+')
        .unwrap_or(t.len());
    end > 0
        && end < t.len()
        && is_name(&t[..end])
        && (t[end] != b'+' || t.get(end + 1) == Some(&b'='))
}

/// The arguments of a declaration builtin (`declare a=(…) b=$x c`): assignments are
/// expanded like assignment values (no splitting), `name=(…)` into array items, the
/// rest like command words. Returns the builtin's name, its arguments and the status of
/// the last command substitution.
pub(crate) async fn expand_decl_args(
    vp: &mut Vp,
    code: &Rc<Code>,
    words: &[Word],
) -> Result<(Vec<u8>, Vec<crate::builtins::declare::DeclArg>, Option<i32>), Unwind> {
    use crate::builtins::declare::DeclArg;
    let mut args = Vec::new();
    let mut status = None;
    let name = expand_single(vp, code, &words[0], Ctx::Word).await?.0;
    for w in &words[1..] {
        if let Some((i, Part::Array(lit))) =
            w.parts.iter().enumerate().find_map(|(i, p)| match &p.kind {
                Part::Array(l) => Some((i, Part::Array(l.clone()))),
                _ => None,
            })
        {
            // `name=(…)` / `name+=(…)`: the text before the parentheses names it.
            let mut lhs = Vec::new();
            for p in &w.parts[..i] {
                lhs.extend_from_slice(code.ast.bytes(p.span));
            }
            let lhs = lhs.strip_suffix(b"=").unwrap_or(&lhs).to_vec();
            let (lhs, append) = match lhs.strip_suffix(b"+") {
                Some(l) => (l.to_vec(), true),
                None => (lhs, false),
            };
            let (mut items, st) = expand_array_lit(vp, code, &lit).await?;
            status = st.or(status);
            // declare gets the elements as words, which bash quotes when it warns.
            for item in &mut items {
                if let Some(k) = &item.key {
                    let mut t = b"[".to_vec();
                    t.extend_from_slice(&single_quote(k));
                    t.extend_from_slice(if item.append { b"]+=" } else { b"]=" });
                    t.extend_from_slice(&single_quote(&item.value));
                    item.src = Some(t);
                }
            }
            args.push(DeclArg::Array {
                name: lhs,
                append,
                items,
            });
        } else if assignment_like(code, w) {
            // Brace expansion applies (`local a={1..3}` is `local a=1 a=2 a=3`, bash).
            // The words it makes are no longer assignments, so they expand as command
            // words do (`"${a[@]}"` splits) before each is read as an argument.
            let expanded = brace_built(vp, code, &w.parts).await;
            if expanded.len() > 1 {
                let mut f = Fields::new(vp, true);
                f.word = w.span;
                for pieces in expanded {
                    expand_pieces(vp, code, &pieces, false, &mut f, Ctx::Word).await?;
                    f.finish_word();
                }
                glob_fields(vp, &mut f).await?;
                status = f.subst_status.or(status);
                args.extend(f.out.into_iter().map(|f| DeclArg::from_word(f.text)));
                continue;
            }
            for pieces in expanded {
                let mut f = Fields::new(vp, false);
                f.assign = true;
                f.text_only = true;
                f.decl = true;
                f.word = w.span;
                expand_pieces(vp, code, &pieces, false, &mut f, Ctx::Assign).await?;
                f.finish_word();
                status = f.subst_status.or(status);
                args.push(DeclArg::from_word(f.joined()));
            }
        } else {
            let f = expand_words(vp, code, std::slice::from_ref(w)).await?;
            status = f.subst_status.or(status);
            args.extend(f.out.into_iter().map(|f| DeclArg::from_word(f.text)));
        }
    }
    Ok((name, args, status))
}
