use djs_core::bytecode::{
    decode,
    handlers::{Handler, HandlerTable},
    ops::Op,
    template,
};
use djs_core::heap::{Atom, Heap};
use djs_core::interp::realm::{self, Intrinsic};

const MAX_TEMPLATES: usize = 256;

pub(crate) fn first_unbound_global(heap: &mut Heap, root: u32) -> Option<String> {
    if realm::intrinsic(heap, Intrinsic::GlobalLexEpoch)
        .as_int()
        .unwrap_or(0)
        != 0
    {
        return None;
    }

    let eval_atom = heap.atom_str("eval").ok()?;
    let function_atom = heap.atom_str("Function").ok()?;
    let global_this_atom = heap.atom_str("globalThis").ok()?;
    let self_atom = heap.atom_str("self").ok()?;
    let global_atom = heap.atom_str("global").ok()?;

    let global = realm::intrinsic_obj(heap, Intrinsic::Global);

    let mut queue: Vec<(u32, bool)> = Vec::with_capacity(8);
    queue.push((root, false));
    let mut visited = 0usize;
    let mut candidates: Vec<Atom> = Vec::new();
    let mut typeof_atoms: Vec<Atom> = Vec::new();

    while visited < queue.len() {
        let (tmpl, in_try) = queue[visited];
        visited += 1;
        if visited > MAX_TEMPLATES {
            return None;
        }
        let handlers = HandlerTable::new(template::handlers(heap, tmpl)).ok()?;
        let code = template::code(heap, tmpl);
        let is_user_handler = |h: Handler| !matches!(decode::decode(code, h.target), Ok(target) if target.op == Op::AsyncReject);
        let child_in_try = in_try || handlers.iter().any(is_user_handler);
        let mut iter = decode::insns(code).peekable();

        while let Some(insn) = iter.next() {
            let insn = insn.ok()?;
            match insn.op {
                Op::GetGlobal => {
                    let atom = insn.atom(0);
                    if atom == eval_atom || atom == function_atom {
                        return None;
                    }
                    if atom == global_this_atom || atom == self_atom || atom == global_atom {
                        let safe_read = match iter.peek() {
                            Some(Ok(next)) => match next.op {
                                Op::GetField | Op::GetMethod => {
                                    let field = next.atom(0);
                                    field != eval_atom && field != function_atom
                                }
                                _ => false,
                            },
                            _ => false,
                        };
                        if !safe_read {
                            return None;
                        }
                    }
                    if !in_try
                        && !handlers
                            .iter()
                            .any(|h| h.covers(insn.pc) && is_user_handler(h))
                        && !heap.has_property(global, atom)
                        && !candidates.contains(&atom)
                    {
                        candidates.push(atom);
                    }
                }
                Op::PutGlobal => {
                    let atom = insn.atom(0);
                    if !in_try
                        && !handlers
                            .iter()
                            .any(|h| h.covers(insn.pc) && is_user_handler(h))
                        && !heap.has_property(global, atom)
                        && !candidates.contains(&atom)
                    {
                        candidates.push(atom);
                    }
                }
                Op::GetGlobalTypeof => {
                    let atom = insn.atom(0);
                    if !typeof_atoms.contains(&atom) {
                        typeof_atoms.push(atom);
                    }
                }
                Op::FClosure => {
                    let child_idx = insn.imm(0);
                    let child = template::child(heap, tmpl, child_idx)?;
                    if queue.len() >= MAX_TEMPLATES {
                        return None;
                    }
                    queue.push((child.0, child_in_try));
                }
                _ => {}
            }
        }
    }

    candidates
        .into_iter()
        .find(|atom| !typeof_atoms.contains(atom))
        .map(|atom| heap.atom_name(atom))
}
