//! awk's associative arrays: string keys to values, iterated in insertion order (awk
//! leaves the order unspecified; this one is stable and what people expect).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use psh_engine::util::{Held, heap};

use super::value::{S, Value};

pub type ArrRc = Rc<RefCell<Array>>;

type Entry = Option<(S, Value)>;

const RC_COUNTS: usize = 2 * size_of::<usize>();

pub struct Array {
    index: HashMap<S, usize, crate::hasher::SeededState>,
    entries: Vec<Entry>,
    live: usize,
    strings: usize,
    held: Held,
}

pub fn text(s: &[u8]) -> usize {
    heap(s.len() + RC_COUNTS)
}

fn value(v: &Value) -> usize {
    match v {
        Value::Str(s) | Value::StrNum(s) => text(s),
        Value::Uninit | Value::Num(_) => 0,
    }
}

fn tables(entries: usize, index: usize) -> usize {
    heap(entries * size_of::<Entry>()) + heap(index * (size_of::<(S, usize)>() + 1))
}

impl Array {
    pub fn new(held: Held) -> Array {
        Array {
            index: HashMap::default(),
            entries: Vec::new(),
            live: 0,
            strings: 0,
            held,
        }
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn contains(&self, k: &[u8]) -> bool {
        self.index.contains_key(k)
    }

    pub fn get(&self, k: &[u8]) -> Option<&Value> {
        let &i = self.index.get(k)?;
        self.entries[i].as_ref().map(|(_, v)| v)
    }

    fn settle(&mut self) {
        let bytes = self.strings + tables(self.entries.capacity(), self.index.capacity());
        let _ = self.held.set(bytes);
    }

    fn admit(&mut self, more: usize) -> bool {
        let entries = match self.entries.len() == self.entries.capacity() {
            true => (self.entries.capacity() * 2).max(4),
            false => self.entries.capacity(),
        };
        let index = match self.index.len() == self.index.capacity() {
            true => (self.index.capacity() + 1) * 2,
            false => self.index.capacity(),
        };
        let replaced = tables(
            match entries == self.entries.capacity() {
                true => 0,
                false => self.entries.capacity(),
            },
            match index == self.index.capacity() {
                true => 0,
                false => self.index.capacity(),
            },
        );
        self.held
            .set(self.strings + more + tables(entries, index) + replaced)
            .is_ok()
    }

    fn insert(&mut self, k: S, v: Value) -> Option<usize> {
        let more = text(&k) + value(&v);
        if !self.admit(more) {
            return None;
        }
        let i = self.entries.len();
        self.entries.push(Some((k.clone(), v)));
        self.index.insert(k, i);
        self.live += 1;
        self.strings += more;
        self.settle();
        Some(i)
    }

    pub fn get_or_create(&mut self, k: S) -> Option<&mut Value> {
        let i = match self.index.get(&k) {
            Some(&i) => i,
            None => self.insert(k, Value::Uninit)?,
        };
        Some(&mut self.entries[i].as_mut().unwrap().1)
    }

    pub fn set(&mut self, k: S, v: Value) -> bool {
        let Some(&i) = self.index.get(&k) else {
            return self.insert(k, v).is_some();
        };
        let slot = &mut self.entries[i].as_mut().unwrap().1;
        let (was, now) = (value(slot), value(&v));
        if now > was && self.held.grow(now - was).is_err() {
            return false;
        }
        *slot = v;
        self.strings = self.strings + now - was;
        self.settle();
        true
    }

    pub fn delete(&mut self, k: &[u8]) {
        if let Some(i) = self.index.remove(k) {
            if let Some((k, v)) = self.entries[i].take() {
                self.strings -= text(&k) + value(&v);
            }
            self.live -= 1;
            if self.entries.len() > 32 && self.live * 2 < self.entries.len() {
                self.compact();
            }
            self.settle();
        }
    }

    pub fn clear(&mut self) {
        self.index.clear();
        self.entries.clear();
        self.live = 0;
        self.strings = 0;
        self.settle();
    }

    fn compact(&mut self) {
        let entries: Vec<_> = self.entries.drain(..).flatten().collect();
        self.index.clear();
        for (i, (k, _)) in entries.iter().enumerate() {
            self.index.insert(k.clone(), i);
        }
        self.entries = entries.into_iter().map(Some).collect();
    }

    /// The keys now, for a `for (k in a)` loop.
    pub fn keys(&self) -> Vec<S> {
        self.entries
            .iter()
            .flatten()
            .map(|(k, _)| k.clone())
            .collect()
    }
}
