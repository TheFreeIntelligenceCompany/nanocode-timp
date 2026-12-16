use crate::{
    model::{Digest, Manifest, Refusal},
    sim::{Mutation, mutated},
    store::{Batch, Blob, Failure, Roots, Store},
};
use nanocode_durability_core::StoreFuture;
use nanocode_sync::{Atom, OrdMap};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default)]
struct Held {
    heads: OrdMap<String, Manifest>,
    blobs: OrdMap<Digest, (Blob, u64)>,
    orphans: OrdMap<Digest, u64>,
    commits: u64,
}

impl Held {
    fn add(&mut self, blob: &Blob) {
        self.blobs
            .entry(*blob.digest())
            .or_insert_with(|| (blob.clone(), 0))
            .1 += 1;
        self.orphans.remove(blob.digest());
    }
}

#[derive(Clone, Copy, Default)]
enum Release {
    #[default]
    Unnamed,
    Collected,
}

#[derive(Default)]
pub struct MemStore {
    held: Atom<Held>,
    release: Release,
}

impl MemStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn collected() -> Self {
        Self {
            held: Atom::default(),
            release: Release::Collected,
        }
    }

    #[must_use]
    pub fn blob_count(&self) -> usize {
        self.held.read(|held| held.blobs.len())
    }

    #[must_use]
    pub fn digests(&self) -> Vec<Digest> {
        self.held.read(|held| held.blobs.keys().copied().collect())
    }

    pub async fn collect(&self, roots: &dyn Roots) -> Result<usize, Failure> {
        let since = self.held.read(|held| held.commits);
        let rooted: BTreeSet<Digest> = roots.roots().await?.into_iter().collect();
        self.held.modify(|held| {
            let dead: Vec<Digest> = held
                .orphans
                .iter()
                .filter(|(digest, at)| **at <= since && !rooted.contains(digest))
                .map(|(digest, _)| *digest)
                .collect();
            for digest in &dead {
                held.orphans.remove(digest);
                held.blobs.remove(digest);
            }
            Ok(dead.len())
        })
    }
}

impl Store for MemStore {
    fn load<'a>(&'a self, workspace: &'a str) -> StoreFuture<'a, Result<Manifest, Failure>> {
        let manifest = self
            .held
            .read(|held| held.heads.get(workspace).cloned().unwrap_or_default());
        Box::pin(std::future::ready(Ok(manifest)))
    }

    fn commit<'a>(
        &'a self,
        workspace: &'a str,
        batch: &'a Batch,
    ) -> StoreFuture<'a, Result<u64, Failure>> {
        let change = batch.change();
        let release = self.release;
        let result = self.held.modify(|held| {
            let mut head = held.heads.get(workspace).cloned().unwrap_or_default();
            if head.version() != change.base && mutated(Mutation::LostUpdate) {
                let mut entries: BTreeMap<String, _> = head
                    .entries()
                    .iter()
                    .map(|(path, entry)| (path.clone(), entry.clone()))
                    .collect();
                for (path, entry) in &change.entries {
                    match entry {
                        Some(entry) => entries.insert(path.clone(), entry.clone()),
                        None => entries.remove(path),
                    };
                }
                head = Manifest::from_entries(change.version, entries)?;
                for blob in batch.blobs() {
                    held.add(blob);
                }
                held.heads.insert(workspace.to_owned(), head);
                return Ok(change.version);
            }
            if head.version() != change.base {
                return Err(Failure::Refused(Refusal::Stale {
                    base: change.base,
                    head: head.version(),
                }));
            }
            head.advance(change);
            held.commits += 1;
            let at = held.commits;
            let torn = usize::from(mutated(Mutation::TornCommit));
            for blob in batch.blobs().iter().skip(torn) {
                held.add(blob);
            }
            for digest in &change.dropped {
                let Some((_, count)) = held.blobs.get_mut(digest) else {
                    return Err(Failure::Missing(*digest));
                };
                *count -= 1;
                if *count == 0 {
                    match release {
                        Release::Unnamed => {
                            held.blobs.remove(digest);
                        }
                        Release::Collected => {
                            held.orphans.insert(*digest, at);
                        }
                    }
                }
            }
            held.heads.insert(workspace.to_owned(), head);
            Ok(change.version)
        });
        Box::pin(std::future::ready(result))
    }

    fn blob<'a>(&'a self, digest: &'a Digest) -> StoreFuture<'a, Result<Blob, Failure>> {
        let blob = self
            .held
            .read(|held| held.blobs.get(digest).map(|(blob, _)| blob.clone()))
            .ok_or(Failure::Missing(*digest));
        Box::pin(std::future::ready(blob))
    }
}
