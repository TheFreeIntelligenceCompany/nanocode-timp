use std::{future::Future, pin::Pin, sync::Arc};

use nanocode_agent_core::{NanocodeError, Result};
use crate::durability_rt::facts::{
    Decision, Fact, FactLog, FoldError, Folded, Input, InputKind, OwnedFact, PackSource,
    commit_fact_with, fold_facts,
};
use nanocode_sync::{future, mpsc, oneshot};

use super::fold::ClaudeFold;

#[cfg(not(target_family = "wasm"))]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + Send + 'a>>;
#[cfg(target_family = "wasm")]
type Work<'a, R> = Pin<Box<dyn Future<Output = R> + 'a>>;

type Job = Box<dyn for<'a> FnOnce(&'a mut Owner) -> Work<'a, ()> + Send>;

#[doc(hidden)]
pub struct ClaudeFacts {
    initial: nanocode_sync::Slot<Owner>,
    jobs: std::sync::OnceLock<mpsc::UnboundedSender<Job>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    facts_only: bool,
    reconciles: bool,
}

const SYNCED_PAGE_LEN: usize = 4096;

#[derive(Default)]
struct SyncedLog {
    pages: Vec<Arc<nanocode_sync::ExternalBlob>>,
    tail: Vec<u64>,
}

impl SyncedLog {
    fn len(&self) -> usize {
        self.pages.len() * SYNCED_PAGE_LEN + self.tail.len()
    }

    fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.tail.is_empty()
    }

    fn clear(&mut self) {
        self.pages.clear();
        self.tail.clear();
    }

    fn flush_pages(&mut self) {
        if nanocode_sync::external_store().is_none() || self.tail.len() < SYNCED_PAGE_LEN {
            return;
        }
        let mut cursor = 0;
        let mut raw = Vec::with_capacity(SYNCED_PAGE_LEN * 8);
        while self.tail.len() - cursor >= SYNCED_PAGE_LEN {
            raw.clear();
            for &word in &self.tail[cursor..cursor + SYNCED_PAGE_LEN] {
                raw.extend_from_slice(&word.to_le_bytes());
            }
            let Some(blob) = nanocode_sync::external_put(&raw) else {
                break;
            };
            self.pages.push(blob);
            cursor += SYNCED_PAGE_LEN;
        }
        if cursor > 0 {
            self.tail.drain(..cursor);
            if self.tail.capacity() > SYNCED_PAGE_LEN * 2 {
                self.tail.shrink_to(SYNCED_PAGE_LEN);
            }
        }
    }

    fn extend(&mut self, added: Vec<u64>) {
        self.tail.extend(added);
        self.flush_pages();
    }

    fn replace(&mut self, synced: Vec<u64>) {
        self.pages.clear();
        self.tail = synced;
        self.flush_pages();
    }

    fn take(&mut self) -> Vec<u64> {
        let pages = std::mem::take(&mut self.pages);
        let tail = std::mem::take(&mut self.tail);
        if pages.is_empty() {
            return tail;
        }
        let mut out = Vec::with_capacity(pages.len() * SYNCED_PAGE_LEN + tail.len());
        for page in pages {
            let raw = page.read().expect("an external synced page is readable");
            for chunk in raw.chunks_exact(8) {
                out.push(u64::from_le_bytes(chunk.try_into().expect("eight bytes")));
            }
        }
        out.extend(tail);
        out
    }
}

struct Owner {
    log: Arc<dyn FactLog>,
    folded: Option<Folded<ClaudeFold>>,
    empty: bool,
    generation: Arc<std::sync::atomic::AtomicU64>,
    synced: SyncedLog,
    index_live: bool,
    inline_outputs: bool,
    synced_stamp: Option<crate::WireStamp>,
    wire_seed: Option<Arc<[u8]>>,
    wire_body: Option<nanocode_backend_claude_client::WireBodySection>,
    skip_close_snapshot: bool,
}

fn store_error(error: crate::durability_rt::StoreError) -> NanocodeError {
    crate::durability_rt::agent_store_error(error)
}

fn raw(value: &impl serde::Serialize) -> Result<Box<serde_json::value::RawValue>> {
    serde_json::value::to_raw_value(value)
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

fn stopped() -> NanocodeError {
    NanocodeError::InvalidRequest("the Claude fact log's owning task stopped".into())
}

pub(crate) fn decided(
    facts_only: bool,
    turn: &str,
    decision: super::ClaudeDecision,
) -> Result<OwnedFact<super::ClaudeDecision>> {
    let session = match &decision {
        super::ClaudeDecision::Rendering { .. } => true,
        super::ClaudeDecision::Compacted { .. } => {
            !crate::sim::mutated(crate::sim::Mutation::CompactionStaysHarness)
        }
        _ => false,
    };
    let fact = match (facts_only, &decision) {
        (true, super::ClaudeDecision::Template { .. }) => {
            return Err(NanocodeError::InvalidRequest(
                "a facts-only Claude session renders from a rendering template".into(),
            ));
        }
        (true, _) if !session => Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Harness,
            value: raw(&decision)?,
            metadata: raw(&())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }),
        _ => Fact::Decision(Decision::Backend(decision)),
    };
    Ok(fact)
}

struct Deferred {
    folded: Folded<ClaudeFold>,
    packing: super::fold::Packing,
    sections: Sections,
}

struct Sections {
    fold_cold: Arc<super::fold::FoldCold>,
    wire_body: Option<Arc<WireBody>>,
}

struct WireBody(nanocode_backend_claude_client::WireBodySection);

impl crate::durability_rt::facts::SectionSource for WireBody {
    fn section_len(&self) -> u64 {
        self.0.len()
    }

    fn regions(&self) -> Vec<(u64, Option<u64>)> {
        self.0.regions()
    }

    fn write_section(
        &self,
        write: &mut dyn FnMut(&[u8]) -> std::result::Result<(), FoldError>,
    ) -> std::result::Result<(), FoldError> {
        self.0.write_into(write)
    }
}

impl Sections {
    fn of(
        fold: &ClaudeFold,
        packing: &super::fold::Packing,
        wire_body: Option<nanocode_backend_claude_client::WireBodySection>,
    ) -> Result<Self> {
        let wire = wire_body
            .as_ref()
            .and_then(nanocode_backend_claude_client::WireBodySection::message_checks);
        let fold_cold = fold
            .fold_cold(packing, wire)
            .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
        let [table, records, index, frames] = fold_cold.parts();
        let wire = wire_body.as_ref().map_or(
            [0; 4],
            nanocode_backend_claude_client::WireBodySection::parts,
        );
        crate::sim::record_sections([
            table, records, index, frames, wire[0], wire[1], wire[2], wire[3],
        ]);
        Ok(Self {
            fold_cold: Arc::new(fold_cold),
            wire_body: wire_body.map(|wire| Arc::new(WireBody(wire))),
        })
    }
}

impl PackSource for Deferred {
    fn packed_len(&self) -> u64 {
        self.packing.len()
    }

    fn pack_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> std::result::Result<(), FoldError>,
    ) -> std::result::Result<(), FoldError> {
        self.folded.state().pack_with(&self.packing, write)
    }

    fn split(&self) -> std::result::Result<Option<crate::durability_rt::facts::Split>, FoldError> {
        let held = &self.sections;
        let mut split = match held {
            _ if !self.folded.state().holds_cold() && !crate::sim::cold_section_forced() => {
                let mut head = Vec::with_capacity(usize::try_from(self.packing.len()).unwrap_or(0));
                self.folded.state().pack_with(&self.packing, &mut |chunk| {
                    head.extend_from_slice(chunk);
                    Ok(())
                })?;
                crate::durability_rt::facts::Split {
                    head,
                    sections: Vec::new(),
                }
            }
            _ => self
                .folded
                .state()
                .pack_split(Arc::clone(&held.fold_cold))?,
        };
        if let Some(wire) = held.wire_body.as_ref() {
            split.sections.push((
                crate::durability::v7::WIRE_BODY_KIND,
                Arc::clone(wire) as Arc<dyn crate::durability_rt::facts::SectionSource>,
            ));
        }
        Ok(Some(split))
    }
}

fn serve(mut owner: Owner, mut jobs: mpsc::UnboundedReceiver<Job>) -> impl Future<Output = ()> {
    async move {
        while let Some(job) = jobs.recv().await {
            job(&mut owner).await;
        }
        if owner.log.remembers()
            && let Some(folded) = owner.folded.take()
            && let Ok(snapshot) = folded.packed()
        {
            owner.log.remember(snapshot);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn spawn(owner: Owner) -> Result<mpsc::UnboundedSender<Job>> {
    let runtime = nanocode_platform::Handle::try_current()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
    let (jobs, received) = mpsc::unbounded_channel();
    runtime.spawn(serve(owner, received));
    Ok(jobs)
}

#[cfg(target_family = "wasm")]
fn spawn(owner: Owner) -> Result<mpsc::UnboundedSender<Job>> {
    let (jobs, received) = mpsc::unbounded_channel();
    nanocode_platform::spawn_local(serve(owner, received));
    Ok(jobs)
}

impl Owner {
    async fn taken(&mut self) -> Result<Folded<ClaudeFold>> {
        if let Some(folded) = self.folded.take() {
            return Ok(folded);
        }
        if self.empty {
            self.empty = false;
            let mut folded =
                Folded::<ClaudeFold>::over(crate::durability_rt::facts::Values::default());
            self.index_idle(&mut folded);
            return Ok(folded);
        }
        if crate::sim::mutated(crate::sim::Mutation::AbandonedCommitPoisons) {
            return Err(NanocodeError::InvalidRequest(
                "the Claude fact log could not be refolded after an abandoned commit".into(),
            ));
        }
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.synced.clear();
        self.synced_stamp = None;
        crate::sim::refolded();
        let mut folded = fold_facts::<ClaudeFold>(&*self.log)
            .await
            .map_err(store_error)?;
        self.index_idle(&mut folded);
        Ok(folded)
    }

    async fn read<R>(&mut self, read: impl FnOnce(&ClaudeFold) -> R) -> Result<R> {
        let folded = self.taken().await?;
        let value = read(folded.state());
        self.folded = Some(folded);
        Ok(value)
    }

    async fn commit(&mut self, fact: OwnedFact<super::ClaudeDecision>) -> Result<u64> {
        let fact = std::sync::Arc::new(fact);
        let seq = self.commit_with(move |_| Ok(Some(fact))).await?;
        seq.ok_or_else(|| {
            NanocodeError::InvalidRequest("a Claude fact decided before its append".into())
        })
    }

    async fn commit_with<D, P>(&mut self, decide: D) -> Result<Option<u64>>
    where
        D: FnOnce(&ClaudeFold) -> std::result::Result<Option<P>, FoldError>
            + Clone
            + Send
            + 'static,
        P: std::borrow::Borrow<OwnedFact<super::ClaudeDecision>>,
    {
        let folded = self.taken().await?;
        let at = folded.seq();
        let refused = match commit_fact_with(&*self.log, folded, decide.clone()).await {
            Ok((mut folded, seq)) => {
                self.index_idle(&mut folded);
                self.folded = Some(folded);
                return Ok(seq);
            }
            Err(error) => error,
        };
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.synced.clear();
        self.synced_stamp = None;
        if !matches!(refused, crate::durability_rt::StoreError::NotCommitted(_))
            || crate::sim::mutated(crate::sim::Mutation::FactsStaleFoldKept)
        {
            return Err(store_error(refused));
        }
        let mut folded = fold_facts::<ClaudeFold>(&*self.log)
            .await
            .map_err(store_error)?;
        self.index_idle(&mut folded);
        if folded.seq() == at {
            self.folded = Some(folded);
            return Err(store_error(refused));
        }
        let (mut folded, seq) = commit_fact_with(&*self.log, folded, decide)
            .await
            .map_err(store_error)?;
        self.index_idle(&mut folded);
        self.folded = Some(folded);
        Ok(seq)
    }

    async fn snapshot_due(&mut self, gates: u64, bytes: u64) -> Result<bool> {
        if !self.log.persists() {
            return Ok(false);
        }
        self.log
            .snapshot_due(gates, bytes)
            .await
            .map_err(store_error)
    }

    async fn snapshot(&mut self) -> Result<bool> {
        if !self.log.persists() {
            return Ok(false);
        }
        if crate::sim::mutated(crate::sim::Mutation::SnapshotDropsFold) {
            self.close().await?;
            return Ok(!self.log.snapshot_due(0, 0).await.map_err(store_error)?);
        }
        let Some(folded) = self.folded.take() else {
            return Ok(false);
        };
        let mut folded =
            match commit_fact_with(&*self.log, folded, |_| Ok(None::<OwnedFact<_>>)).await {
                Ok((folded, _)) => folded,
                Err(crate::durability_rt::StoreError::NotCommitted(_)) => {
                    fold_facts::<ClaudeFold>(&*self.log)
                        .await
                        .map_err(store_error)?
                }
                Err(error) => return Err(store_error(error)),
            };
        folded.state_mut().seed_wire(self.wire_seed.take());
        let packing = folded
            .state()
            .measure()
            .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
        let sections = Sections::of(folded.state(), &packing, self.wire_body.take())?;
        let deferred = Arc::new(Deferred {
            folded,
            packing,
            sections,
        });
        let snapshot = deferred
            .folded
            .packed_by(Arc::clone(&deferred) as Arc<dyn PackSource>);
        let persisted = self.log.persist(snapshot).await;
        match Arc::try_unwrap(deferred) {
            Ok(deferred) => self.folded = Some(deferred.folded),
            Err(_) => {
                self.synced = SyncedLog::default();
                self.synced_stamp = None;
            }
        }
        persisted.map_err(store_error)?;
        Ok(!self.log.snapshot_due(0, 0).await.map_err(store_error)?)
    }

    async fn close(&mut self) -> Result<()> {
        if !self.log.persists() {
            return Ok(());
        }
        let Some(folded) = self.folded.take() else {
            return Ok(());
        };
        if self.skip_close_snapshot {
            self.synced = SyncedLog::default();
            self.synced_stamp = None;
            return Ok(());
        }
        if let Ok(Some(budget)) = self.log.snapshot_budget().await
            && (budget == 0 || folded.state().cold_lower_bound() >= budget)
        {
            self.synced = SyncedLog::default();
            self.synced_stamp = None;
            return Ok(());
        }
        let folded = match commit_fact_with(&*self.log, folded, |_| Ok(None::<OwnedFact<_>>)).await
        {
            Ok((folded, _)) => folded,
            Err(crate::durability_rt::StoreError::NotCommitted(_)) => {
                fold_facts::<ClaudeFold>(&*self.log)
                    .await
                    .map_err(store_error)?
            }
            Err(error) => return Err(store_error(error)),
        };
        let mut folded = folded;
        folded.state_mut().seed_wire(self.wire_seed.take());
        let packing = folded
            .state()
            .measure()
            .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
        let sections = Sections::of(folded.state(), &packing, self.wire_body.take())?;
        let deferred = Arc::new(Deferred {
            folded,
            packing,
            sections,
        });
        let snapshot = deferred
            .folded
            .packed_by(Arc::clone(&deferred) as Arc<dyn PackSource>);
        let persisted = self.log.persist(snapshot).await;
        drop(deferred);
        self.synced = SyncedLog::default();
        self.synced_stamp = None;
        persisted.map_err(store_error)
    }

    async fn refresh(&mut self) -> Result<()> {
        self.empty = false;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let mut folded = fold_facts::<ClaudeFold>(&*self.log)
            .await
            .map_err(store_error)?;
        self.index_idle(&mut folded);
        self.synced.clear();
        self.synced_stamp = None;
        self.folded = Some(folded);
        Ok(())
    }

    fn index_idle(&self, folded: &mut Folded<ClaudeFold>) {
        let idle =
            folded.state().idle() || crate::sim::mutated(crate::sim::Mutation::FoldIndexedMidTurn);
        if self.index_live && idle && !folded.state().indexed() {
            if !folded.state().idle() {
                crate::sim::indexed_open_turn();
            }
            folded.state_mut().index();
        }
    }
}

impl ClaudeFacts {
    #[doc(hidden)]
    pub fn open(log: Arc<dyn FactLog>) -> Result<Self> {
        Self::opened(log, false)
    }

    pub(crate) fn opened(log: Arc<dyn FactLog>, facts_only: bool) -> Result<Self> {
        Self::opened_with(log, facts_only, false, false, None, false)
    }

    pub(crate) fn opened_folded(
        log: Arc<dyn FactLog>,
        facts_only: bool,
        refers: bool,
        folded: Option<Folded<ClaudeFold>>,
        empty: bool,
    ) -> Result<Self> {
        let live = !log.persists() && !log.remembers();
        Self::opened_with(log, facts_only, live, live && !refers, folded, empty)
    }

    fn opened_with(
        log: Arc<dyn FactLog>,
        facts_only: bool,
        index_live: bool,
        inline_outputs: bool,
        mut folded: Option<Folded<ClaudeFold>>,
        empty: bool,
    ) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        nanocode_platform::Handle::try_current()
            .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
        let reconciles = log.reconciles();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        if let Some(folded) = folded.as_mut()
            && index_live
            && !folded.state().indexed()
            && (folded.state().idle()
                || crate::sim::mutated(crate::sim::Mutation::FoldIndexedMidTurn))
        {
            if !folded.state().idle() {
                crate::sim::indexed_open_turn();
            }
            folded.state_mut().index();
        }
        let owner = Owner {
            log,
            folded,
            empty,
            generation: Arc::clone(&generation),
            synced: SyncedLog::default(),
            index_live,
            inline_outputs,
            synced_stamp: None,
            wire_seed: None,
            wire_body: None,
            skip_close_snapshot: false,
        };
        Ok(Self {
            initial: nanocode_sync::Slot::new(Some(owner)),
            jobs: std::sync::OnceLock::new(),
            generation,
            facts_only,
            reconciles,
        })
    }

    fn channel(&self) -> Result<&mpsc::UnboundedSender<Job>> {
        if let Some(jobs) = self.jobs.get() {
            return Ok(jobs);
        }
        if let Some(owner) = self.initial.take() {
            let jobs = spawn(owner)?;
            let _ = self.jobs.set(jobs);
        }
        self.jobs.get().ok_or_else(stopped)
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) const fn facts_only(&self) -> bool {
        self.facts_only
    }

    pub(crate) const fn reconciles(&self) -> bool {
        self.reconciles
    }

    pub(crate) async fn decide(&self, turn: &str, decision: super::ClaudeDecision) -> Result<u64> {
        self.commit(decided(self.facts_only, turn, decision)?).await
    }

    pub(crate) async fn decide_with<D>(&self, turn: &str, decide: D) -> Result<Option<u64>>
    where
        D: FnOnce(&ClaudeFold) -> Result<Option<super::ClaudeDecision>> + Clone + Send + 'static,
    {
        let (facts_only, turn) = (self.facts_only, turn.to_owned());
        let decide = move |fold: &ClaudeFold| {
            decide(fold)
                .and_then(|decision| {
                    decision
                        .map(|decision| decided(facts_only, &turn, decision))
                        .transpose()
                })
                .map_err(|error| FoldError::Encode(error.to_string()))
        };
        self.run(move |owner| Box::pin(owner.commit_with(decide)))
            .await?
    }

    async fn run<R: Send + 'static>(
        &self,
        work: impl for<'a> FnOnce(&'a mut Owner) -> Work<'a, R> + Send + 'static,
    ) -> Result<R> {
        let (mut reply, replied) = oneshot::channel();
        let job: Job = Box::new(move |owner| {
            Box::pin(async move {
                if reply.is_closed() {
                    return;
                }
                let work = work(owner);
                let output = {
                    let abandoned = Box::pin(reply.closed());
                    match future::select(work, abandoned).await {
                        future::Either::Left((output, _)) => Some(output),
                        future::Either::Right(_) => None,
                    }
                };
                if let Some(output) = output {
                    drop(reply.send(output));
                }
            })
        });
        self.channel()?.send(job).map_err(|_| stopped())?;
        replied.await.map_err(|_| stopped())
    }

    pub(crate) async fn pin(&self) -> Result<()> {
        self.run(|owner| Box::pin(async move { owner.log.pin().await.map_err(store_error) }))
            .await?
    }

    pub(crate) async fn holds(&self, input: crate::durability_rt::facts::InputKind) -> Result<bool> {
        self.run(move |owner| {
            Box::pin(async move { owner.log.holds(&input).await.map_err(store_error) })
        })
        .await?
    }

    #[doc(hidden)]
    pub async fn read<R: Send + 'static>(
        &self,
        read: impl FnOnce(&ClaudeFold) -> R + Send + 'static,
    ) -> Result<R> {
        self.run(move |owner| Box::pin(owner.read(read))).await?
    }

    pub(crate) async fn refers(&self) -> Result<bool> {
        self.run(|owner| {
            Box::pin(async move {
                let refers = owner.log.content_refs() && !owner.inline_outputs;
                let indexed = owner.read(ClaudeFold::indexed).await?;
                Ok(refers && indexed)
            })
        })
        .await?
    }

    #[doc(hidden)]
    pub async fn seq(&self) -> Result<u64> {
        self.run(|owner| {
            Box::pin(async move {
                let folded = owner.taken().await?;
                let seq = folded.seq();
                owner.folded = Some(folded);
                Ok(seq)
            })
        })
        .await?
    }

    #[doc(hidden)]
    pub async fn commit(&self, fact: OwnedFact<super::ClaudeDecision>) -> Result<u64> {
        self.run(move |owner| Box::pin(owner.commit(fact))).await?
    }

    pub(crate) async fn refresh(&self) -> Result<()> {
        self.run(|owner| Box::pin(owner.refresh())).await?
    }

    pub(crate) async fn close(&self) -> Result<()> {
        if self.jobs.get().is_none() {
            return Ok(());
        }
        self.run(|owner| Box::pin(owner.close())).await?
    }

    pub(crate) async fn snapshot_due(&self, gates: u64, bytes: u64) -> Result<bool> {
        if self.jobs.get().is_none() {
            return Ok(false);
        }
        self.run(move |owner| Box::pin(owner.snapshot_due(gates, bytes)))
            .await?
    }

    pub(crate) async fn close_wire_budget(&self) -> Result<Option<u64>> {
        if self.jobs.get().is_none() {
            return Ok(None);
        }
        self.run(|owner| {
            Box::pin(async move {
                let Some(budget) = owner.log.snapshot_budget().await.map_err(store_error)? else {
                    return Ok(None);
                };
                if budget == 0 {
                    return Ok(Some(0));
                }
                let cold = owner
                    .folded
                    .as_ref()
                    .map_or(0, |f| f.state().cold_lower_bound());
                Ok(Some(budget.saturating_sub(cold)))
            })
        })
        .await?
    }

    pub(crate) fn mark_skip_close_snapshot(&self) {
        if let Ok(jobs) = self.channel() {
            let job: Job =
                Box::new(move |owner| Box::pin(async move { owner.skip_close_snapshot = true }));
            drop(jobs.send(job));
        }
    }

    pub(crate) async fn snapshot(&self) -> Result<bool> {
        if self.jobs.get().is_none() {
            return Ok(false);
        }
        self.run(|owner| Box::pin(owner.snapshot())).await?
    }

    pub(crate) async fn take_synced(&self) -> Result<Vec<u64>> {
        self.run(|owner| {
            Box::pin(async move {
                let synced = owner.synced.take();
                owner.synced_stamp = None;
                if owner.folded.is_some() {
                    synced
                } else {
                    Vec::new()
                }
            })
        })
        .await
    }

    pub(crate) async fn synced_known(
        &self,
        stamp: crate::WireStamp,
        len: usize,
    ) -> Result<Option<usize>> {
        self.run(move |owner| {
            Box::pin(async move {
                if owner.folded.is_some()
                    && owner.synced_stamp == Some(stamp)
                    && owner.synced.len() <= len
                {
                    Some(owner.synced.len())
                } else {
                    None
                }
            })
        })
        .await
    }

    pub(crate) async fn extend_synced(
        &self,
        stamp: crate::WireStamp,
        added: Vec<u64>,
    ) -> Result<()> {
        self.run(move |owner| {
            Box::pin(async move {
                owner.synced.extend(added);
                owner.synced_stamp = Some(stamp);
                if let Some(folded) = owner.folded.as_mut() {
                    folded.state_mut().settle_digests();
                }
            })
        })
        .await
    }

    pub(crate) fn keep_wire_body(&self, section: nanocode_backend_claude_client::WireBodySection) {
        if let Ok(jobs) = self.channel() {
            let job: Job =
                Box::new(move |owner| Box::pin(async move { owner.wire_body = Some(section) }));
            drop(jobs.send(job));
        }
    }

    pub(crate) fn seed_wire(&self, seed: Vec<u8>) {
        if let Ok(jobs) = self.channel() {
            let seed: Arc<[u8]> = seed.into();
            let job: Job =
                Box::new(move |owner| Box::pin(async move { owner.wire_seed = Some(seed) }));
            drop(jobs.send(job));
        }
    }

    pub(crate) async fn put_synced(
        &self,
        stamp: Option<crate::WireStamp>,
        synced: Vec<u64>,
    ) -> Result<()> {
        self.run(move |owner| {
            Box::pin(async move {
                owner.synced.replace(synced);
                owner.synced_stamp = stamp;
                if let Some(folded) = owner.folded.as_mut() {
                    folded.state_mut().settle_digests();
                }
            })
        })
        .await
    }

    pub(crate) fn seed_synced(&self, stamp: Option<crate::WireStamp>, synced: Vec<u64>) {
        if stamp.is_none() && synced.is_empty() && self.jobs.get().is_none() {
            return;
        }
        if let Ok(jobs) = self.channel() {
            let job: Job = Box::new(move |owner| {
                Box::pin(async move {
                    if owner.synced.is_empty() {
                        owner.synced.replace(synced);
                        owner.synced_stamp = stamp;
                    }
                })
            });
            drop(jobs.send(job));
        }
    }

    pub(crate) async fn sync_probe<R: Send + 'static>(
        &self,
        stamp: crate::WireStamp,
        len: usize,
        read: impl FnOnce(&ClaudeFold) -> R + Send + 'static,
    ) -> Result<(R, Option<usize>)> {
        self.run(move |owner| {
            Box::pin(async move {
                let folded = owner.taken().await?;
                let value = read(folded.state());
                owner.folded = Some(folded);
                let known = (owner.synced_stamp == Some(stamp) && owner.synced.len() <= len)
                    .then_some(owner.synced.len());
                Ok((value, known))
            })
        })
        .await?
    }
}
