use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::size_of;

use crate::alias::AliasUse;
use crate::ast::*;
use crate::error::ParseError;
use crate::source::Source;
use crate::span::LineIndex;

pub type Heap = fn(usize) -> usize;

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub bytes: usize,
    pub heap: Heap,
}

const ARC: usize = 2 * size_of::<usize>();

pub(crate) fn vec<T>(h: Heap, v: &Vec<T>) -> usize {
    h(v.capacity() * size_of::<T>())
}

pub(crate) fn arc(h: Heap, len: usize) -> usize {
    h(ARC + len)
}

fn sum<T>(v: &[T], f: impl Fn(&T) -> usize) -> usize {
    v.iter().map(f).fold(0, usize::saturating_add)
}

pub(crate) fn word(h: Heap, w: &Word) -> usize {
    parts(h, &w.parts)
}

fn opt_word(h: Heap, w: &Option<Word>) -> usize {
    w.as_ref().map_or(0, |w| word(h, w))
}

fn words(h: Heap, v: &Vec<Word>) -> usize {
    vec(h, v) + sum(v, |w| word(h, w))
}

fn parts(h: Heap, v: &Vec<WordPart>) -> usize {
    vec(h, v) + sum(v, |p| part(h, &p.kind))
}

pub(crate) fn part(h: Heap, p: &Part) -> usize {
    match p {
        Part::Lit
        | Part::Escaped
        | Part::Single
        | Part::AnsiC
        | Part::BadSubst
        | Part::CmdSubst(_)
        | Part::FunSub { .. }
        | Part::Backtick
        | Part::ProcSubst { .. } => 0,
        Part::Double(v) | Part::Locale(v) => parts(h, v),
        Part::Param(b) => h(size_of::<Param>()) + param(h, b),
        Part::Arith(b) => h(size_of::<Word>()) + word(h, b),
        Part::Brace(b) => {
            h(size_of::<Brace>())
                + match &**b {
                    Brace::Alts(v) => words(h, v),
                    Brace::Seq { .. } => 0,
                }
        }
        Part::ExtGlob { alts, .. } => words(h, alts),
        Part::Array(lit) => array(h, lit),
    }
}

fn param(h: Heap, p: &Param) -> usize {
    let index = match &p.index {
        Some(Subscript::Expr(w)) => word(h, w),
        _ => 0,
    };
    index
        + match &p.op {
            ParamOp::None | ParamOp::Transform(_) | ParamOp::Names { .. } => 0,
            ParamOp::Default { word: w, .. }
            | ParamOp::RemovePrefix { pattern: w, .. }
            | ParamOp::RemoveSuffix { pattern: w, .. } => word(h, w),
            ParamOp::Replace {
                pattern,
                replacement,
                ..
            } => word(h, pattern) + opt_word(h, replacement),
            ParamOp::Case { pattern, .. } => opt_word(h, pattern),
            ParamOp::Substring { offset, length } => word(h, offset) + opt_word(h, length),
        }
}

fn array(h: Heap, lit: &ArrayLit) -> usize {
    vec(h, &lit.elems) + sum(&lit.elems, |e| opt_word(h, &e.key) + word(h, &e.value))
}

fn assign(h: Heap, a: &Assign) -> usize {
    opt_word(h, &a.index)
        + match &a.value {
            AssignValue::Scalar(w) => word(h, w),
            AssignValue::Array(lit) => array(h, lit),
        }
}

fn cond(h: Heap, c: &CondExpr) -> usize {
    let boxed = h(size_of::<CondExpr>());
    match &c.kind {
        CondKind::Unary { arg, .. } => word(h, arg),
        CondKind::Binary { lhs, rhs, .. } => word(h, lhs) + word(h, rhs),
        CondKind::Word(w) => word(h, w),
        CondKind::Not(a) | CondKind::Group(a) => boxed + cond(h, a),
        CondKind::And(a, b) | CondKind::Or(a, b) => 2 * boxed + cond(h, a) + cond(h, b),
    }
}

fn redirect(h: Heap, r: &Redirect) -> usize {
    match &r.target {
        RedirTarget::Word(w) => word(h, w),
        RedirTarget::HereDoc(_) => 0,
    }
}

pub(crate) fn command(h: Heap, c: &Command) -> usize {
    let kind = match &c.kind {
        CommandKind::Simple(s) => {
            vec(h, &s.assigns) + sum(&s.assigns, |a| assign(h, a)) + words(h, &s.words)
        }
        CommandKind::Brace(_) | CommandKind::Subshell(_) | CommandKind::While(_) => 0,
        CommandKind::If(i) => vec(h, &i.branches),
        CommandKind::For(f) | CommandKind::Select(f) => {
            word(h, &f.var) + f.words.as_ref().map_or(0, |v| words(h, v))
        }
        CommandKind::ArithFor(f) => word(h, &f.init) + word(h, &f.cond) + word(h, &f.step),
        CommandKind::Case(c) => {
            word(h, &c.word) + vec(h, &c.items) + sum(&c.items, |i| words(h, &i.patterns))
        }
        CommandKind::Arith(w) => word(h, w),
        CommandKind::Cond(c) => cond(h, c),
        CommandKind::Function(f) => word(h, &f.name),
        CommandKind::Coproc(c) => opt_word(h, &c.name),
    };
    kind + vec(h, &c.redirects) + sum(&c.redirects, |r| redirect(h, r))
}

fn pipeline(h: Heap, p: &Pipeline) -> usize {
    vec(h, &p.stages)
}

pub(crate) fn and_or(h: Heap, a: &AndOr) -> usize {
    pipeline(h, &a.first) + vec(h, &a.rest) + sum(&a.rest, |(_, p)| pipeline(h, p))
}

pub(crate) fn list(h: Heap, l: &List) -> usize {
    vec(h, &l.items) + sum(&l.items, |a| and_or(h, a))
}

fn warning(h: Heap, w: &Warning) -> usize {
    match w {
        Warning::HereDocEof { delimiter, .. } => vec(h, delimiter),
        Warning::Unterminated { .. } => 0,
    }
}

fn warnings(h: Heap, v: &Vec<Warning>) -> usize {
    vec(h, v) + sum(v, |w| warning(h, w))
}

fn error(h: Heap, e: &ParseError) -> usize {
    h(e.message.capacity())
        + warnings(h, &e.warnings)
        + e.alias_text.as_ref().map_or(0, |t| vec(h, t))
}

pub(crate) fn heredoc(h: Heap, d: &HereDoc) -> usize {
    word(h, &d.delimiter) + heredoc_body(h, d)
}

pub(crate) fn heredoc_body(h: Heap, d: &HereDoc) -> usize {
    word(h, &d.body)
        + d.error
            .as_ref()
            .map_or(0, |e| h(size_of::<ParseError>()) + error(h, e))
        + warnings(h, &d.warnings)
}

fn alias_uses(h: Heap, v: &Vec<AliasUse>) -> usize {
    vec(h, v) + sum(v, |u| vec(h, &u.name))
}

impl Ast {
    pub fn heap_bytes(&self, h: Heap) -> usize {
        vec(h, &self.lists)
            + sum(&self.lists, |l| list(h, l))
            + vec(h, &self.cmds)
            + sum(&self.cmds, |c| command(h, c))
            + vec(h, &self.heredocs)
            + sum(&self.heredocs, |d| heredoc(h, d))
            + alias_uses(h, &self.alias_uses)
            + warnings(h, &self.warnings)
    }
}

impl Source {
    pub fn heap_bytes(&self, h: Heap) -> usize {
        arc(h, self.view().len())
            + match self.is_utf8() {
                true => 0,
                false => arc(h, self.bytes().len()),
            }
            + arc(h, self.invalid_len() * size_of::<u32>())
    }
}

impl LineIndex {
    pub fn heap_bytes(&self, h: Heap) -> usize {
        vec(h, &self.starts)
    }
}

pub(crate) fn growth<T>(h: Option<Heap>, v: &Vec<T>, cap: usize) -> usize {
    match h {
        Some(h) => h(v.capacity() * size_of::<T>()).saturating_sub(h(cap * size_of::<T>())),
        None => 0,
    }
}

pub(crate) fn boxed(h: Heap, p: &Part) -> usize {
    match p {
        Part::Param(_) => h(size_of::<Param>()),
        Part::Arith(_) => h(size_of::<Word>()),
        Part::Brace(_) => h(size_of::<Brace>()),
        _ => 0,
    }
}

pub(crate) fn entry<K, V>(h: Heap, key: &Vec<u8>) -> usize {
    vec(h, key) + 2 * size_of::<(K, V)>()
}

pub(crate) fn regions(h: Heap, map: &BTreeMap<Vec<u8>, (usize, usize)>) -> usize {
    sum(&map.keys().collect::<Vec<_>>(), |k| {
        entry::<Vec<u8>, (usize, usize)>(h, k)
    })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Meter {
    budget: Option<Budget>,
    kept: usize,
    loose: usize,
    over: bool,
}

impl Meter {
    pub(crate) fn new(budget: Option<Budget>) -> Meter {
        Meter {
            budget,
            kept: 0,
            loose: 0,
            over: false,
        }
    }

    pub(crate) fn heap(&self) -> Option<Heap> {
        self.budget.map(|b| b.heap)
    }

    pub(crate) fn on(&self) -> bool {
        self.budget.is_some()
    }

    pub(crate) fn over(&self) -> bool {
        self.over
    }

    pub(crate) fn spent(&self) -> usize {
        self.kept.saturating_add(self.loose)
    }

    pub(crate) fn mark(&self) -> (usize, usize) {
        (self.kept, self.loose)
    }

    pub(crate) fn reset(&mut self, (kept, loose): (usize, usize)) {
        self.kept = kept;
        self.loose = loose;
    }

    pub(crate) fn loosen(&mut self, bytes: usize) -> bool {
        self.loose = self.loose.saturating_add(bytes);
        self.check()
    }

    pub(crate) fn settle(&mut self, moved: usize, grown: usize) -> bool {
        self.loose = self.loose.saturating_sub(moved);
        self.kept = self.kept.saturating_add(moved).saturating_add(grown);
        self.check()
    }

    fn check(&mut self) -> bool {
        if let Some(b) = self.budget
            && self.spent() > b.bytes
        {
            self.over = true;
        }
        !self.over
    }
}
