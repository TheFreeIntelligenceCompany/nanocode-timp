use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{Content, Entry, Head, LiveSink, Session, decode};
use nanocode_sync::{Atom, OrdMap, OrdSet};
use nanocode_workspace_fs::{Digest, Failure, Roots};

use crate::facts::SharedGates;

pub(crate) type Viewed = Arc<Atom<OrdSet<Digest>>>;

#[derive(Clone)]
struct Held {
    session: Session,
    open: Vec<Weak<Atom<OrdSet<Digest>>>>,
}

pub struct GateRoots {
    store: SharedGates,
    held: Atom<OrdMap<u64, Held>>,
}

pub(crate) fn viewed(entry: &Entry) -> Option<Digest> {
    match entry {
        Entry::Input { content, .. } | Entry::Result { content, .. } | Entry::Summary(content) => {
            match content {
                Content::Workspace { hash, .. } => Some(Digest(*hash)),
                _ => None,
            }
        }
        _ => None,
    }
}

impl GateRoots {
    #[must_use]
    pub fn new(store: SharedGates) -> Self {
        Self {
            store,
            held: Atom::default(),
        }
    }

    pub fn hold(&self, session: &Session) {
        self.held.update(|held| {
            if !held.contains_key(&session.key()) {
                held.insert(
                    session.key(),
                    Held {
                        session: session.clone(),
                        open: Vec::new(),
                    },
                );
            }
        });
    }

    pub fn release(&self, session: &Session) {
        self.held.update(|held| {
            held.remove(&session.key());
        });
    }

    #[must_use]
    pub fn sessions(&self) -> usize {
        self.held.read(OrdMap::len)
    }

    pub(crate) fn open(&self, session: &Session, live: impl Iterator<Item = Digest>) -> Viewed {
        let viewed: Viewed = Arc::new(Atom::new(live.collect()));
        self.held.update(|held| {
            let entry = held.entry(session.key()).or_insert_with(|| Held {
                session: session.clone(),
                open: Vec::new(),
            });
            entry.open.retain(|open| open.strong_count() > 0);
            entry.open.push(Arc::downgrade(&viewed));
        });
        viewed
    }
}

struct Marks {
    key: u64,
    found: BTreeSet<Digest>,
}

impl LiveSink for Marks {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, _seq: u64, record: &[u8]) -> Result<(), StoreError> {
        let decoded = decode(self.key, record)
            .map_err(|error| StoreError::Backend(format!("a gate does not decode: {error}")))?;
        self.found
            .extend(decoded.entries.iter().filter_map(viewed));
        Ok(())
    }
}

impl Roots for GateRoots {
    fn roots(&self) -> StoreFuture<'_, Result<Vec<Digest>, Failure>> {
        Box::pin(async move {
            if crate::sim::mutated(crate::sim::Mutation::RootsIgnored) {
                return Ok(Vec::new());
            }
            let held = self.held.read(Clone::clone);
            let mut found = BTreeSet::new();
            for held in held.values() {
                for open in held.open.iter().filter_map(Weak::upgrade) {
                    open.read(|viewed| found.extend(viewed.iter().copied()));
                }
            }
            for held in held.values() {
                let mut marks = Marks {
                    key: held.session.key(),
                    found: BTreeSet::new(),
                };
                self.store
                    .live(&held.session, &mut marks)
                    .await
                    .map_err(|error| Failure::Backend(format!("read a gate log's roots: {error}")))?;
                found.append(&mut marks.found);
            }
            Ok(found.into_iter().collect())
        })
    }
}
