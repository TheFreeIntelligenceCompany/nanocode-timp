//! Direct Rust/JSON -> JS heap builder (no intermediate JSON string serialization or parsing).
//!
//! Designed for embedding hosts (e.g. serde_json::Value -> JS heap) that want to inject
//! structured tool outputs directly into the VM arena. Uses shape-guided fast object
//! allocation and short ASCII string interning.

use alloc::vec::Vec;

use super::ParseOptions;
use crate::compiler::IdentAtoms;
use crate::heap::{Atom, Heap, HeapError, PropFlags, StrView, atoms};
use crate::value::{Str, Value};

const STR_CACHE: usize = 128;
const STR_INTERN_MAX_LEN: usize = 32;

struct Frame {
    is_obj: bool,
    keys: usize,
    values: usize,
    spec_shape: u32,
    spec_idx: u32,
    spec_ok: bool,
}

#[derive(Default)]
struct ShapeHint {
    shape: u32,
    atoms: Vec<Atom>,
}

/// Streaming builder that constructs plain JS values (objects, arrays, strings, numbers,
/// booleans, null) directly in a Heap without intermediate JSON text.
///
/// Allocates but never collects (same GC contract as parse_utf8).
pub struct HeapBuilder<'a> {
    heap: &'a mut Heap,
    opts: ParseOptions,
    stack: Vec<Frame>,
    keys: Vec<Atom>,
    values: Vec<Value>,
    shapes: Vec<ShapeHint>,
    str_cache: [Str; STR_CACHE],
    root: Option<Value>,
}

#[inline]
fn str_slot(raw: &[u8]) -> usize {
    let n = raw.len();
    let h = match n {
        0 => 0,
        _ => (n as u32)
            .wrapping_mul(31)
            .wrapping_add(raw[0] as u32 * 7)
            .wrapping_add(raw[n - 1] as u32 * 131)
            .wrapping_add(raw[n / 2] as u32 * 1031),
    };
    (h as usize ^ (h as usize >> 6)) & (STR_CACHE - 1)
}

#[inline]
fn number_value(n: f64) -> Value {
    let i = n as i32;
    if i as f64 == n && !(i == 0 && n.is_sign_negative()) {
        Value::int(i)
    } else {
        Value::number(n)
    }
}

impl<'a> HeapBuilder<'a> {
    pub fn new(heap: &'a mut Heap, opts: ParseOptions) -> Self {
        HeapBuilder {
            heap,
            opts,
            stack: Vec::with_capacity(16),
            keys: Vec::with_capacity(32),
            values: Vec::with_capacity(64),
            shapes: Vec::with_capacity(8),
            str_cache: [Str(0); STR_CACHE],
            root: None,
        }
    }

    #[inline]
    fn push_value(&mut self, v: Value) {
        if self.stack.is_empty() {
            self.root = Some(v);
        } else {
            self.values.push(v);
        }
    }

    #[inline]
    pub fn push_null(&mut self) {
        self.push_value(Value::NULL);
    }

    #[inline]
    pub fn push_bool(&mut self, v: bool) {
        self.push_value(Value::bool(v));
    }

    #[inline]
    pub fn push_i64(&mut self, v: i64) {
        let val = if let Ok(i) = i32::try_from(v) {
            Value::int(i)
        } else {
            Value::number(v as f64)
        };
        self.push_value(val);
    }

    #[inline]
    pub fn push_u64(&mut self, v: u64) {
        let val = if let Ok(i) = i32::try_from(v) {
            Value::int(i)
        } else {
            Value::number(v as f64)
        };
        self.push_value(val);
    }

    #[inline]
    pub fn push_f64(&mut self, v: f64) {
        self.push_value(number_value(v));
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) -> Result<(), HeapError> {
        if s.is_empty() {
            let empty = self.heap.atom_string(atoms::EMPTY)?;
            self.push_value(Value::string(empty));
            return Ok(());
        }
        let bytes = s.as_bytes();
        if bytes.len() <= STR_INTERN_MAX_LEN && bytes.is_ascii() {
            let slot = str_slot(bytes);
            let cached = self.str_cache[slot];
            if cached.0 != 0
                && matches!(self.heap.str_view(cached), Some(StrView::Latin1(b)) if b == bytes)
            {
                self.push_value(Value::string(cached));
                return Ok(());
            }
            let st = self.heap.alloc_latin1(bytes)?;
            self.str_cache[slot] = st;
            self.push_value(Value::string(st));
            return Ok(());
        }
        let st = if bytes.is_ascii() {
            self.heap.alloc_latin1(bytes)?
        } else {
            self.heap.alloc_str(s)?
        };
        self.push_value(Value::string(st));
        Ok(())
    }

    #[inline]
    pub fn start_array(&mut self, len_hint: usize) {
        self.values.reserve(len_hint);
        self.stack.push(Frame {
            is_obj: false,
            keys: self.keys.len(),
            values: self.values.len(),
            spec_shape: 0,
            spec_idx: 0,
            spec_ok: false,
        });
    }

    #[inline]
    pub fn end_array(&mut self) -> Result<(), HeapError> {
        let frame = self.stack.pop().expect("end_array without start_array");
        debug_assert!(!frame.is_obj);
        let o = self
            .heap
            .new_array_from_values(self.opts.array_proto, &self.values[frame.values..])?;
        self.values.truncate(frame.values);
        self.push_value(Value::object(o));
        Ok(())
    }

    #[inline]
    pub fn start_object(&mut self, len_hint: usize) {
        let depth = self.stack.len();
        let (spec_shape, spec_ok) = match self.shapes.get(depth) {
            Some(h)
                if h.shape != 0
                    && !h.atoms.is_empty()
                    && (len_hint == 0 || len_hint == h.atoms.len()) =>
            {
                (h.shape, true)
            }
            _ => (0, false),
        };
        self.values.reserve(len_hint);
        self.stack.push(Frame {
            is_obj: true,
            keys: self.keys.len(),
            values: self.values.len(),
            spec_shape,
            spec_idx: 0,
            spec_ok,
        });
    }

    #[inline]
    pub fn key(&mut self, k: &str) -> Result<(), HeapError> {
        let depth = self.stack.len() - 1;
        let frame = &mut self.stack[depth];
        debug_assert!(frame.is_obj);
        if frame.spec_ok {
            let idx = frame.spec_idx as usize;
            let hint = &self.shapes[depth];
            if idx < hint.atoms.len() {
                let expected = hint.atoms[idx];
                if let Ok(s) = self.heap.atom_string(expected)
                    && matches!(self.heap.str_view(s), Some(StrView::Latin1(b)) if b == k.as_bytes())
                {
                    frame.spec_idx = (idx + 1) as u32;
                    return Ok(());
                }
            }
            frame.spec_ok = false;
            self.keys.extend_from_slice(&hint.atoms[..idx]);
        }
        let atom = self.key_atom(k)?;
        self.keys.push(atom);
        Ok(())
    }

    #[inline]
    fn key_atom(&mut self, k: &str) -> Result<Atom, HeapError> {
        let bytes = k.as_bytes();
        if bytes.is_ascii() && self.heap.ident_atoms_open() {
            let h = IdentAtoms::hash(bytes);
            if let Some(atom) = self.heap.ident_atoms.get(bytes, h) {
                return Ok(atom);
            }
            let atom = self.heap.atom_str(k)?;
            let units: Vec<u16> = bytes.iter().map(|&b| b as u16).collect();
            self.heap.ident_atoms.insert_units(h, &units, atom);
            return Ok(atom);
        }
        self.heap.atom_str(k)
    }

    #[inline]
    pub fn end_object(&mut self) -> Result<(), HeapError> {
        let depth = self.stack.len() - 1;
        let frame = self.stack.pop().expect("end_object without start_object");
        debug_assert!(frame.is_obj);
        let o = if frame.spec_ok && frame.spec_idx as usize == self.shapes[depth].atoms.len() {
            self.heap.new_object_with_shape(
                self.opts.object_proto,
                frame.spec_shape,
                &self.values[frame.values..],
            )?
        } else {
            if frame.spec_ok {
                let hint = &self.shapes[depth];
                self.keys
                    .extend_from_slice(&hint.atoms[..frame.spec_idx as usize]);
            }
            if self.shapes.len() <= depth {
                self.shapes.resize_with(depth + 1, ShapeHint::default);
            }
            let mut last = self.shapes[depth].shape;
            let ks = frame.keys;
            let vs = frame.values;
            let o = self.heap.new_object_from_entries_like(
                self.opts.object_proto,
                &self.keys[ks..],
                &self.values[vs..],
                &mut last,
            )?;
            let hint = &mut self.shapes[depth];
            if last != hint.shape {
                hint.shape = last;
                hint.atoms.clear();
                if last != 0
                    && self
                        .heap
                        .shape_is(last, &self.keys[ks..], PropFlags::ALL.bits() as u32)
                {
                    hint.atoms.extend_from_slice(&self.keys[ks..]);
                }
            }
            self.keys.truncate(ks);
            o
        };
        self.values.truncate(frame.values);
        self.push_value(Value::object(o));
        Ok(())
    }

    #[inline]
    pub fn finish(self) -> Value {
        debug_assert!(self.stack.is_empty());
        self.root.unwrap_or(Value::UNDEFINED)
    }
}
