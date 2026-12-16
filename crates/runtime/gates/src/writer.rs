use std::fmt;
use std::sync::Arc;

use nanocode_durability_core::StoreError;
use nanocode_gatelog::ChunkRow;
use nanocode_gatelog::{
    Accepted, Block, Call, ChunkKey, ChunkSink, ClientId, Codec, Committed, Content, Cursor, Entry,
    GateError, GateStore, Hash, Head, InputClass, Key, Kind, LiveContext, LiveError, LiveSink,
    Outcome, Resolution, Resume, Session, Status, ValueKind, Writer, WriterError, check, decode,
    resolve,
};
use nanocode_workspace_fs::Digest;

use crate::compact::Window;
use crate::effects::Workspace;
use crate::extract::Extract;
use crate::roots::{Viewed, viewed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub codec: Codec,
    pub at_risk: nanocode_gatelog::AtRisk,
    pub seen: Window,
    pub thinking: nanocode_gatelog::ThinkingRetention,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatesError {
    Fenced(Head),
    Uncommitted,
    Stopped,
    Store(StoreError),
    Writer(WriterError),
    Live(LiveError),
    Facts(String),
}

impl fmt::Display for GatesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fenced(head) => write!(
                f,
                "another writer holds the session at epoch {} (gate {})",
                head.epoch, head.last
            ),
            Self::Uncommitted => {
                f.write_str("the store did not commit the gate and put its entries back in pending: reply again, or reopen the session from the store")
            }
            Self::Stopped => f.write_str("the session's owning task stopped"),
            Self::Store(error) => write!(f, "{error}"),
            Self::Writer(error) => write!(f, "{error}"),
            Self::Live(error) => write!(f, "{error}"),
            Self::Facts(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for GatesError {}

impl From<StoreError> for GatesError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<WriterError> for GatesError {
    fn from(error: WriterError) -> Self {
        Self::Writer(error)
    }
}

impl From<LiveError> for GatesError {
    fn from(error: LiveError) -> Self {
        Self::Live(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Batch {
    Ungated,
    Gated { head: Head, keys: Vec<(Call, Key)> },
}

enum Lane {
    Reading(Writer),
    Writing(Writer),
    Fenced(Head),
}

pub struct Resumable {
    pub live: LiveContext,
    pub templates: Vec<(Hash, Vec<u8>)>,
    pub chunks: Vec<(ChunkKey, Vec<u8>)>,
    pub(crate) held: Option<crate::kept::Kept>,
    pub(crate) held_verified: bool,
    pub(crate) held_entries: (usize, usize),
    pub(crate) turns: Option<crate::turns::SnapshotTurns>,
    pub(crate) snapshot_chunks: nanocode_gatelog::sections::Chunks,
    pub(crate) checkpoint_seq: u64,
    pub(crate) snapshot_absent_at: Option<u64>,
    pub(crate) last_check: Option<(u64, Option<u64>)>,
}

const RECENT_CHUNK_BYTES: usize = 4 * 1024 * 1024;

pub struct GateSession {
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    lane: Lane,
    pub(crate) facts: crate::facts::FactState,
    pub(crate) log: crate::facts::FactSeq,
    pub(crate) workspace: Option<Arc<dyn Workspace>>,
    viewed: Option<Viewed>,
    uploads: Vec<(Hash, Vec<u8>)>,
    prefetched: Vec<(Hash, Vec<u8>)>,
    pub(crate) prefetched_chunks: Vec<(ChunkKey, Vec<u8>)>,
    pub(crate) decoded_chunks: std::collections::HashMap<Hash, Vec<u8>>,
    pub(crate) held: Option<crate::kept::Kept>,
    pub(crate) held_verified: bool,
    pub(crate) held_entries: (usize, usize),
    pub(crate) turns: Option<crate::turns::SnapshotTurns>,
    pub(crate) chunks: nanocode_gatelog::sections::Chunks,
    checkpoint_every_gates: u64,
    checkpoint_every_bytes: u64,
    checkpoint_seq: u64,
    checkpoint_bytes: u64,
    snapshot_absent_at: Option<u64>,
    last_check: Option<(u64, Option<u64>)>,
    due: bool,
    snapshots_between_turns: Option<bool>,
    recent_entries: usize,
    recent_chunks: Vec<(ChunkRow, Option<u64>)>,
    recent_bytes: usize,
}

impl GateSession {
    #[cfg(not(nanocode_gates_only))]
    pub(crate) async fn replayable(&self) -> Result<std::collections::HashSet<String>, GatesError> {
        if !self.store.keeps_cells() {
            return Ok(std::collections::HashSet::new());
        }
        let Some(body) = self
            .store
            .cells(&self.session)
            .await
            .map_err(GatesError::Store)?
        else {
            return Ok(std::collections::HashSet::new());
        };
        Ok(crate::cells::Cells::decode(&body)
            .map_err(GatesError::Facts)?
            .calls())
    }

    #[cfg(nanocode_gates_only)]
    pub(crate) async fn replayable(&self) -> Result<std::collections::HashSet<String>, GatesError> {
        Ok(std::collections::HashSet::new())
    }

    pub async fn open(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
    ) -> Result<Self, GatesError> {
        Ok(Self::open_inner(store, session, policy, false, false)
            .await?
            .expect("open_inner with absent_none=false always returns Some"))
    }

    pub(crate) async fn open_if_present(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
    ) -> Result<Option<Self>, GatesError> {
        Self::open_inner(store, session, policy, true, true).await
    }

    pub(crate) fn fresh(store: Arc<dyn GateStore>, session: Session, policy: Policy) -> Self {
        let live = LiveContext::new(Head::default());
        let mut opened = Self::over(store, session, policy, live, Vec::new(), Vec::new());
        opened.snapshot_absent_at = Some(0);
        opened
    }

    async fn open_inner(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
        absent_none: bool,
        prefetch_chunks: bool,
    ) -> Result<Option<Self>, GatesError> {
        let mut resume = if prefetch_chunks {
            Resume::with_chunks(session.key())
        } else {
            Resume::new(session.key())
        };
        let opened = if store.reads_snapshots() {
            match crate::kept::open_snapshot_or_live(&*store, &session, &mut resume).await {
                Ok(opened) => Some(opened),
                Err(error) => {
                    let tip = store.tip(&session).await;
                    if let Ok(None) = tip {
                        if absent_none {
                            return Ok(None);
                        }
                        let live = LiveContext::new(Head::default());
                        return Ok(Some(Self::over(
                            store,
                            session,
                            policy,
                            live,
                            Vec::new(),
                            Vec::new(),
                        )));
                    }
                    if crate::sim::mutated(crate::sim::Mutation::LiveErrorMasked)
                        && let Ok(Some(tip)) = tip
                        && let Err(live) = resume.finish(tip.head)
                    {
                        return Err(GatesError::Live(live));
                    }
                    return Err(GatesError::Store(error));
                }
            }
        } else {
            match store
                .open_live(&session, &mut NoopSnapshotSink, &mut resume)
                .await
            {
                Ok(nanocode_gatelog::OpenedLive::Absent) => {
                    Some(crate::kept::OpenedSnapshotOrLive::Absent)
                }
                Ok(nanocode_gatelog::OpenedLive::Live(head, check_val)) => {
                    Some(crate::kept::OpenedSnapshotOrLive::Live(head, check_val))
                }
                Ok(nanocode_gatelog::OpenedLive::Snapshot(_)) => None,
                Err(error) => {
                    let tip = store.tip(&session).await;
                    if let Ok(None) = tip {
                        if absent_none {
                            return Ok(None);
                        }
                        let live = LiveContext::new(Head::default());
                        return Ok(Some(Self::over(
                            store,
                            session,
                            policy,
                            live,
                            Vec::new(),
                            Vec::new(),
                        )));
                    }
                    if crate::sim::mutated(crate::sim::Mutation::LiveErrorMasked)
                        && let Ok(Some(tip)) = tip
                        && let Err(live) = resume.finish(tip.head)
                    {
                        return Err(GatesError::Live(live));
                    }
                    return Err(GatesError::Store(error));
                }
            }
        };
        match opened {
            Some(crate::kept::OpenedSnapshotOrLive::Absent) => {
                if absent_none {
                    return Ok(None);
                }
                let live = LiveContext::new(Head::default());
                let mut opened = Self::over(store, session, policy, live, Vec::new(), Vec::new());
                opened.snapshot_absent_at = Some(0);
                return Ok(Some(opened));
            }
            Some(crate::kept::OpenedSnapshotOrLive::Snapshot(assembled, tip)) => {
                if let Some(assembled) = assembled
                    && let Some((kept, covers, live, prefetched, prefetched_chunks, chunks)) =
                        Self::finish_kept_live(&*store, &session, assembled, tip).await
                {
                    let snap_seq = kept.last;
                    let entries = live.len();
                    let mut opened =
                        Self::over(store, session, policy, live, prefetched, prefetched_chunks);
                    opened.chunks = chunks;
                    opened.held = Some(kept);
                    opened.held_verified =
                        !crate::sim::mutated(crate::sim::Mutation::SnapshotUnvalidated);
                    opened.held_entries = (covers, entries);
                    opened.checkpoint_seq = snap_seq;
                    opened.last_check = Some((tip.head.last, tip.check));
                    return Ok(Some(opened));
                }
                // Snapshot existed in store but could not be decoded/validated: fall through to store.live.
            }
            Some(crate::kept::OpenedSnapshotOrLive::Live(stored, check_val)) => {
                let prefetched = resume.take_templates();
                let prefetched_chunks = resume.take_chunks();
                let live = if stored.last == 0 {
                    LiveContext::new(stored)
                } else {
                    resume.finish(stored)?
                };
                let mut opened =
                    Self::over(store, session, policy, live, prefetched, prefetched_chunks);
                if opened.store.reads_snapshots() {
                    opened.snapshot_absent_at = Some(stored.last);
                }
                opened.last_check = Some((stored.last, check_val));
                return Ok(Some(opened));
            }
            None => {}
        }
        let mut resume = Resume::new(session.key());
        let stored = match store.live(&session, &mut resume).await {
            Ok(head) => head,
            Err(error) => {
                let tip = store.tip(&session).await;
                if let Ok(None) = tip {
                    if absent_none {
                        return Ok(None);
                    }
                    let live = LiveContext::new(Head::default());
                    return Ok(Some(Self::over(
                        store,
                        session,
                        policy,
                        live,
                        Vec::new(),
                        Vec::new(),
                    )));
                }
                if crate::sim::mutated(crate::sim::Mutation::LiveErrorMasked)
                    && let Ok(Some(tip)) = tip
                    && let Err(live) = resume.finish(tip.head)
                {
                    return Err(GatesError::Live(live));
                }
                return Err(GatesError::Store(error));
            }
        };
        let prefetched = resume.take_templates();
        let prefetched_chunks = resume.take_chunks();
        let live = if stored.last == 0 {
            LiveContext::new(stored)
        } else {
            resume.finish(stored)?
        };
        Ok(Some(Self::over(
            store,
            session,
            policy,
            live,
            prefetched,
            prefetched_chunks,
        )))
    }

    pub(crate) fn take_snapshot_absent_at(&mut self, last: u64) -> bool {
        self.snapshot_absent_at.take() == Some(last)
    }

    #[inline(never)]
    pub fn read(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
    ) -> crate::GateFuture<'static, Result<Self, GatesError>> {
        Box::pin(Self::open(store, session, policy))
    }

    pub async fn open_resumed(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
        live: LiveContext,
        prefetched: Vec<(Hash, Vec<u8>)>,
        prefetched_chunks: Vec<(ChunkKey, Vec<u8>)>,
    ) -> Result<Self, GatesError> {
        Ok(Self::over(
            store,
            session,
            policy,
            live,
            prefetched,
            prefetched_chunks,
        ))
    }

    pub(crate) async fn open_resumable(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
        resumable: Resumable,
    ) -> Result<Self, GatesError> {
        let mut opened = Self::over(
            store,
            session,
            policy,
            resumable.live,
            resumable.templates,
            resumable.chunks,
        );
        opened.held = resumable.held;
        opened.held_verified = resumable.held_verified;
        opened.held_entries = resumable.held_entries;
        opened.turns = resumable.turns;
        opened.chunks = resumable.snapshot_chunks;
        opened.checkpoint_seq = resumable.checkpoint_seq;
        opened.snapshot_absent_at = resumable.snapshot_absent_at;
        opened.last_check = resumable.last_check;
        Ok(opened)
    }

    fn over(
        store: Arc<dyn GateStore>,
        session: Session,
        policy: Policy,
        live: LiveContext,
        prefetched: Vec<(Hash, Vec<u8>)>,
        prefetched_chunks: Vec<(ChunkKey, Vec<u8>)>,
    ) -> Self {
        let predicted = if !crate::sim::mutated(crate::sim::Mutation::StaleClaimed)
            && !crate::sim::mutated(crate::sim::Mutation::ClaimUnchecked)
        {
            store.next_epoch(live.head().epoch)
        } else {
            None
        };
        let mut writer = Writer::new(session.clone(), live, policy.codec, policy.at_risk)
            .with_thinking(policy.thinking);
        writer.predict_epoch(predicted);
        Self {
            store,
            session,
            policy,
            lane: Lane::Reading(writer),
            facts: crate::facts::FactState::default(),
            log: crate::facts::FactSeq::default(),
            workspace: None,
            viewed: None,
            uploads: Vec::new(),
            prefetched,
            prefetched_chunks,
            decoded_chunks: std::collections::HashMap::new(),
            held: None,
            held_verified: false,
            held_entries: (0, 0),
            turns: None,
            chunks: nanocode_gatelog::sections::Chunks::default(),
            checkpoint_every_gates: 0,
            checkpoint_every_bytes: 0,
            checkpoint_seq: 0,
            checkpoint_bytes: 0,
            snapshot_absent_at: None,
            last_check: None,
            due: false,
            snapshots_between_turns: None,
            recent_entries: 0,
            recent_chunks: Vec::new(),
            recent_bytes: 0,
        }
    }

    pub(crate) async fn kept_live(
        store: &dyn GateStore,
        session: &Session,
    ) -> Option<(
        crate::kept::Kept,
        usize,
        LiveContext,
        Vec<(Hash, Vec<u8>)>,
        Vec<(ChunkKey, Vec<u8>)>,
        nanocode_gatelog::sections::Chunks,
    )> {
        let (assembled, tip) = match crate::kept::read_snapshot_and_tip(store, session).await {
            Ok(pair) => pair?,
            Err(error) => {
                crate::sim::snapshot_read_failed(&error);
                return None;
            }
        };
        Self::finish_kept_live(store, session, assembled, tip).await
    }

    async fn finish_kept_live(
        store: &dyn GateStore,
        session: &Session,
        assembled: nanocode_gatelog::sections::Assembled,
        tip: nanocode_gatelog::Tip,
    ) -> Option<(
        crate::kept::Kept,
        usize,
        LiveContext,
        Vec<(Hash, Vec<u8>)>,
        Vec<(ChunkKey, Vec<u8>)>,
        nanocode_gatelog::sections::Chunks,
    )> {
        let unvalidated = crate::sim::mutated(crate::sim::Mutation::SnapshotUnvalidated);
        let (kept, at_tip, live) = crate::kept::Kept::decode_live(
            session.key(),
            &assembled.body,
            tip,
            unvalidated,
            assembled.verified,
            &assembled.pages,
        )?;
        let chunks = assembled.chunks;
        drop(assembled.body);
        drop(assembled.pages);
        let covers = live.len();
        if at_tip {
            assert_eq!(
                live.head().last,
                tip.head.last,
                "a kept live context ends at the tip"
            );
            return Some((kept, covers, live, Vec::new(), Vec::new(), chunks));
        }
        let (snap_seq, snap_root) = (kept.last, kept.root);
        let mut tail = TailResume::new(session.key(), live, snap_seq, snap_root);
        let stored = store.live_after(session, snap_seq, &mut tail).await.ok()?;
        if stored.root != snap_root || stored.last < snap_seq {
            return None;
        }
        let last = tail.live.gates().last().map_or(0, |gate| gate.seq);
        if last != stored.last {
            return None;
        }
        tail.live.claimed(stored);
        assert_eq!(
            tail.live.head().last,
            stored.last,
            "a partially replayed live context ends at the tip"
        );
        Some((kept, covers, tail.live, tail.templates, tail.chunks, chunks))
    }

    #[must_use]
    pub fn with_workspace(mut self, workspace: Option<Arc<dyn Workspace>>) -> Self {
        self.viewed = workspace
            .as_ref()
            .and_then(|workspace| workspace.roots())
            .map(|roots| roots.open(&self.session, self.referenced().into_iter()));
        self.workspace = workspace;
        self
    }

    #[must_use]
    pub const fn with_checkpoint(mut self, every_gates: u64, every_bytes: u64) -> Self {
        self.checkpoint_every_gates = every_gates;
        self.checkpoint_every_bytes = every_bytes;
        self
    }

    #[must_use]
    pub const fn checkpoint_seq(&self) -> u64 {
        self.checkpoint_seq
    }

    pub(crate) async fn head_check(
        &self,
        last: u64,
        root: u64,
    ) -> Result<Option<Option<u64>>, GatesError> {
        if let Some((seq, check)) = self.last_check
            && seq == last
            && !crate::sim::mutated(crate::sim::Mutation::SnapshotReadsTip)
        {
            return Ok(Some(check));
        }
        Ok(self
            .store
            .tip(&self.session)
            .await?
            .filter(|tip| tip.head.last == last && tip.head.root == root)
            .map(|tip| tip.check))
    }

    pub async fn checkpoint(&mut self) -> Result<bool, GatesError> {
        if !self.store.keeps_snapshots() {
            return Ok(false);
        }
        let writer = self.writer()?;
        let head = writer.live().head();
        if head.last == 0 || head.deferred_base > 0 {
            return Ok(false);
        }
        let Some(check) = self.head_check(head.last, head.root).await? else {
            return Ok(false);
        };
        let Some(sealed) = crate::kept::Kept::encode_live_only(
            head.last,
            head.root,
            check,
            self.session.key(),
            self.policy.codec,
            self.writer()?.live(),
            &self.chunks,
        )
        .map_err(GatesError::Facts)?
        else {
            return Ok(false);
        };
        if !self.put_sealed(sealed).await? {
            return Ok(false);
        }
        self.checkpoint_seq = head.last;
        self.checkpoint_bytes = 0;
        assert_eq!(
            self.checkpoint_seq, head.last,
            "checkpoint sequence advances to the committed head"
        );
        Ok(true)
    }

    pub(crate) fn snapshot_due(&mut self, gates: u64, bytes: u64) -> Result<bool, GatesError> {
        let head = self.writer()?.live().head();
        let since = head.last.saturating_sub(self.checkpoint_seq.max(head.root));
        let by_gates = gates > 0 && since >= gates;
        let by_bytes = bytes > 0 && self.checkpoint_bytes >= bytes;
        self.snapshots_between_turns = Some(true);
        self.due = since > 0
            && head.deferred_base == 0
            && (by_gates || by_bytes || (gates == 0 && bytes == 0));
        Ok(self.due)
    }

    pub(crate) fn take_due(&mut self) -> bool {
        std::mem::take(&mut self.due)
            && !crate::sim::mutated(crate::sim::Mutation::SnapshotDuePriced)
    }

    pub(crate) fn snapshot_budget(&self) -> Result<Option<u64>, GatesError> {
        if crate::sim::mutated(crate::sim::Mutation::SnapshotUnpriced) {
            return Ok(None);
        }
        let live = self.writer()?.live();
        Ok(crate::kept::Kept::live_snapshot_budget(live, &self.chunks))
    }

    pub(crate) const fn kept_at(&mut self, last: u64) {
        self.checkpoint_seq = last;
        self.checkpoint_bytes = 0;
    }

    fn keep_recent(&mut self, chunks: Vec<ChunkRow>, compressed: Option<u64>) {
        if crate::sim::mutated(crate::sim::Mutation::SnapshotReadsTip) {
            return;
        }
        if self.snapshots_between_turns.is_none() && self.prompted_after_close() {
            self.snapshots_between_turns = Some(false);
            self.recent_chunks = Vec::new();
            self.recent_bytes = 0;
        }
        if self.snapshots_between_turns == Some(false) {
            return;
        }
        for row in chunks {
            self.recent_bytes = self.recent_bytes.saturating_add(row.body.len());
            self.recent_chunks.push((row, compressed));
        }
        if self.recent_bytes > RECENT_CHUNK_BYTES {
            self.recent_chunks.clear();
            self.recent_bytes = 0;
        }
    }

    fn prompted_after_close(&mut self) -> bool {
        let Ok(writer) = self.writer() else {
            return false;
        };
        let live = writer.live();
        let len = live.len();
        let from = if self.recent_entries <= len {
            self.recent_entries
        } else {
            0
        };
        let Some((close, _)) = live.last_close() else {
            self.recent_entries = len;
            return false;
        };
        let mut at = Cursor::default();
        let prompted = (from.max(close + 1)..len).any(|index| {
            live.get(index, &mut at).is_some_and(|entry| {
                matches!(
                    entry.entry,
                    Entry::Input {
                        class: InputClass::Prompt,
                        ..
                    }
                )
            })
        });
        self.recent_entries = len;
        prompted
    }

    pub(crate) fn recent_chunk(&self, hash: &Hash) -> Option<&(ChunkRow, Option<u64>)> {
        self.recent_chunks.iter().find(|(row, _)| row.hash == *hash)
    }

    fn referenced(&self) -> Vec<Digest> {
        let Ok(writer) = self.writer() else {
            return Vec::new();
        };
        let live = writer.live();
        live.iter()
            .filter_map(|live| viewed(&live.entry))
            .chain(writer.pending().iter().filter_map(viewed))
            .collect()
    }

    #[must_use]
    pub(crate) async fn put_sealed(
        &mut self,
        sealed: crate::kept::Sealed,
    ) -> Result<bool, StoreError> {
        let written = self
            .store
            .put_snapshot_rows(
                &self.session,
                nanocode_gatelog::SnapshotRows {
                    head: &sealed.head,
                    rows: &sealed.rows,
                    dropped: &sealed.dropped,
                    cleared: sealed.cleared,
                },
            )
            .await?;
        if written {
            self.chunks = sealed.chunks;
        }
        Ok(written)
    }

    pub const fn store(&self) -> &Arc<dyn GateStore> {
        &self.store
    }

    #[must_use]
    pub const fn session(&self) -> &Session {
        &self.session
    }

    #[must_use]
    pub fn into_resumable(self) -> Resumable {
        let Self {
            lane,
            prefetched,
            prefetched_chunks,
            held,
            held_verified,
            held_entries,
            turns,
            chunks: snapshot_chunks,
            checkpoint_seq,
            snapshot_absent_at,
            last_check,
            ..
        } = self;
        let live = match lane {
            Lane::Reading(writer) | Lane::Writing(writer) => {
                let (session, live) = writer.into_parts();
                drop(session);
                live
            }
            Lane::Fenced(_) => LiveContext::default(),
        };
        Resumable {
            live,
            templates: prefetched,
            chunks: prefetched_chunks,
            held,
            held_verified,
            held_entries,
            turns,
            snapshot_chunks,
            checkpoint_seq,
            snapshot_absent_at,
            last_check,
        }
    }

    pub fn into_resumed(self) -> (LiveContext, Vec<(Hash, Vec<u8>)>, Vec<(ChunkKey, Vec<u8>)>) {
        let live = match self.lane {
            Lane::Reading(writer) | Lane::Writing(writer) => {
                let (session, live) = writer.into_parts();
                drop(session);
                live
            }
            Lane::Fenced(_) => LiveContext::default(),
        };
        (live, self.prefetched, self.prefetched_chunks)
    }

    #[must_use]
    pub const fn policy(&self) -> Policy {
        self.policy
    }

    #[must_use]
    pub const fn fenced(&self) -> Option<Head> {
        match self.lane {
            Lane::Reading(_) | Lane::Writing(_) => None,
            Lane::Fenced(head) => Some(head),
        }
    }

    pub const fn writer(&self) -> Result<&Writer, GatesError> {
        match &self.lane {
            Lane::Reading(writer) | Lane::Writing(writer) => Ok(writer),
            Lane::Fenced(head) => Err(GatesError::Fenced(*head)),
        }
    }

    pub(crate) const fn writing(&mut self) -> Result<&mut Writer, GatesError> {
        match &mut self.lane {
            Lane::Reading(writer) | Lane::Writing(writer) => Ok(writer),
            Lane::Fenced(head) => Err(GatesError::Fenced(*head)),
        }
    }

    pub fn live(&self) -> Result<&LiveContext, GatesError> {
        self.writer().map(Writer::live)
    }

    pub fn held_exact_fold(
        &self,
        family: &str,
        format: u32,
        template: Hash,
    ) -> Option<(nanocode_durability_core::Snapshot, Option<Vec<u8>>)> {
        let kept = self.held.as_ref()?;
        let writer = self.writer().ok()?;
        let head = writer.live().head();
        if kept.fold.family != family
            || kept.fold.format != format
            || kept.last != head.last
            || kept.root != head.root
            || kept.template != Some(template)
            || !writer.pending().is_empty()
            || !self.log.tail.is_empty()
        {
            return None;
        }
        Some((kept.fold.clone(), kept.route.clone()))
    }

    pub fn input(
        &mut self,
        class: InputClass,
        id: ClientId,
        bytes: &[u8],
    ) -> Result<Accepted, GatesError> {
        Ok(self.writing()?.input(class, id, bytes)?)
    }

    pub async fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), GatesError> {
        let known = self.writer()?.live().template() == Some(digest);
        if !known {
            self.upload(digest, body);
        }
        Ok(self.writing()?.template(digest)?)
    }

    pub async fn decision(&mut self, digest: Hash, body: &[u8]) -> Result<(), GatesError> {
        let writer = self.writer()?;
        let known = writer.live().templates().contains(&digest)
            || writer
                .pending()
                .iter()
                .any(|entry| *entry == Entry::Template(digest));
        if !known {
            self.upload(digest, body);
        }
        Ok(self.writing()?.decided(digest)?)
    }

    fn upload(&mut self, digest: Hash, body: &[u8]) {
        if !self.uploads.iter().any(|(known, _)| *known == digest) {
            self.uploads.push((digest, body.to_vec()));
        }
    }

    pub(crate) async fn template_body(&mut self, digest: &Hash) -> Result<Vec<u8>, GatesError> {
        if let Some(at) = self
            .prefetched
            .iter()
            .position(|(known, _)| known == digest)
        {
            return Ok(self.prefetched[at].1.clone());
        }
        if let Some((_, body)) = self
            .uploads
            .iter()
            .find(|(known, _)| known == digest)
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::PendingTemplateUnread))
        {
            return Ok(body.clone());
        }
        self.store
            .template(digest)
            .await?
            .ok_or_else(|| GatesError::Facts("a template body is missing".to_owned()))
    }

    pub fn tool_table(&mut self, extract: &dyn Extract) -> Result<(), GatesError> {
        let Some(names) = extract
            .tools()
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::ToolTableDropped))
        else {
            return Ok(());
        };
        self.writing()?
            .retable(names, |id, tool, input| extract.unlisted(id, tool, input))?;
        Ok(())
    }

    async fn settled_calls(
        &mut self,
        extract: &dyn Extract,
    ) -> Result<std::collections::HashSet<String>, GatesError> {
        let digests = {
            let live = self.writer()?.live();
            let Some(open) = live.gates().last().filter(|gate| gate.kind != Kind::Reply) else {
                return Ok(std::collections::HashSet::new());
            };
            let turn = open.turn;
            let mut has_effect = false;
            let mut first_seq = open.seq;
            for gate in live
                .gates()
                .iter()
                .rev()
                .take_while(|gate| gate.turn == turn)
            {
                first_seq = gate.seq;
                if gate.kind == Kind::Effect {
                    has_effect = true;
                }
            }
            if !has_effect {
                return Ok(std::collections::HashSet::new());
            }
            let mut digests = Vec::new();
            let mut saw_output = false;
            for entry in live.iter() {
                if entry.at.seq < first_seq || entry.turn != turn {
                    continue;
                }
                match &entry.entry {
                    Entry::Output { .. } => {
                        digests.clear();
                        saw_output = true;
                    }
                    Entry::Template(digest) if saw_output => {
                        digests.push(*digest);
                    }
                    _ => {}
                }
            }
            digests
        };
        if digests.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let mut settled = std::collections::HashSet::new();
        for digest in digests {
            let body = self.template_body(&digest).await?;
            let text =
                std::str::from_utf8(&body).map_err(|error| GatesError::Facts(error.to_string()))?;
            let decision = serde_json::value::RawValue::from_string(text.to_owned())
                .map_err(|error| GatesError::Facts(error.to_string()))?;
            if let Some(id) = extract.settled_call(&decision) {
                settled.insert(id);
            }
        }
        Ok(settled)
    }

    pub(crate) async fn reconcile_settled(
        &mut self,
        extract: &dyn Extract,
    ) -> Result<(), GatesError> {
        if crate::sim::mutated(crate::sim::Mutation::NativeUsesUnreconciled) {
            return Ok(());
        }
        let settled = self.settled_calls(extract).await?;
        self.writing()?.reconcile_uses(|blocks, at| {
            crate::extract::used(extract, blocks, at)
                .is_some_and(|used| !settled.contains(&used.id))
        });
        Ok(())
    }

    pub async fn tool_uses(&mut self, extract: &dyn Extract) -> Result<(), GatesError> {
        self.tool_table(extract)?;
        self.reconcile_settled(extract).await
    }

    pub async fn prefetch(&mut self) -> Result<(), GatesError> {
        let live = self.writer()?.live();
        let mut keys: std::collections::BTreeSet<_> = live.chunk_keys().collect();
        let templates: std::collections::BTreeSet<_> = live
            .templates()
            .iter()
            .filter(|digest| !self.prefetched.iter().any(|(known, _)| known == *digest))
            .copied()
            .collect();
        for (known, _) in &self.prefetched_chunks {
            keys.remove(known);
        }
        if !keys.is_empty() {
            let keys: Vec<ChunkKey> = keys.into_iter().collect();
            let mut rows = Prefetching(Vec::with_capacity(keys.len()));
            self.store.chunks(&self.session, &keys, &mut rows).await?;
            self.prefetched_chunks.extend(rows.0);
        }
        for digest in templates {
            let body = self
                .store
                .template(&digest)
                .await?
                .ok_or_else(|| GatesError::Facts("a template body is missing".to_owned()))?;
            self.prefetched.push((digest, body));
        }
        Ok(())
    }

    #[must_use]
    pub fn prefetched_template(&self, digest: &Hash) -> Option<&[u8]> {
        self.prefetched
            .iter()
            .find(|(known, _)| known == digest)
            .map(|(_, body)| body.as_slice())
    }

    pub(crate) fn into_preloaded(self) -> Option<crate::open::Preloaded> {
        let live = match self.lane {
            Lane::Reading(writer) => writer.into_parts().1,
            _ => return None,
        };
        Some(crate::open::Preloaded {
            resumable: Resumable {
                live,
                templates: self.prefetched,
                chunks: self.prefetched_chunks,
                held: self.held,
                held_verified: self.held_verified,
                held_entries: self.held_entries,
                turns: self.turns,
                snapshot_chunks: self.chunks,
                checkpoint_seq: self.checkpoint_seq,
                snapshot_absent_at: self.snapshot_absent_at,
                last_check: self.last_check,
            },
            decoded_chunks: self.decoded_chunks,
        })
    }

    pub(crate) fn prefetched_done(&mut self) {
        self.prefetched = Vec::new();
        self.prefetched_chunks = Vec::new();
        self.decoded_chunks = std::collections::HashMap::new();
    }

    pub fn value(&mut self, what: ValueKind, bytes: Vec<u8>) -> Result<(), GatesError> {
        Ok(self.writing()?.value(what, bytes)?)
    }

    pub async fn output(
        &mut self,
        call: u64,
        blocks: Vec<Block>,
        cost: u64,
        retrievable: bool,
    ) -> Result<Option<Committed>, GatesError> {
        let writer = self.writing()?;
        if !writer.output(call, blocks, cost, retrievable)? {
            return Ok(None);
        }
        writer.at_risk()?;
        self.flush().await.map(Some)
    }

    pub async fn ack(&mut self) -> Result<Option<Committed>, GatesError> {
        let writer = self.writing()?;
        if writer.pending().is_empty() || crate::sim::mutated(crate::sim::Mutation::AckSkipped) {
            return Ok(None);
        }
        writer.at_risk()?;
        self.flush().await.map(Some)
    }

    pub async fn batch(&mut self, calls: Vec<Call>) -> Result<Batch, GatesError> {
        if self.writing()?.batch(calls)?.is_none() {
            return Ok(Batch::Ungated);
        }
        let committed = self.flush().await?;
        let keys = self.writing()?.dispatch()?;
        Ok(Batch::Gated {
            head: committed.head,
            keys,
        })
    }

    pub fn result(
        &mut self,
        call: u64,
        block: u64,
        status: Status,
        bytes: &[u8],
    ) -> Result<(), GatesError> {
        Ok(self.writing()?.result(call, block, status, bytes)?)
    }

    pub fn reproduced(
        &mut self,
        call: u64,
        block: u64,
        status: Status,
        view: Content,
    ) -> Result<(), GatesError> {
        if let (Some(viewed), Content::Workspace { hash, .. }) = (&self.viewed, &view) {
            viewed.update(|viewed| viewed.insert(Digest(*hash)));
        }
        Ok(self.writing()?.reproduced(call, block, status, view)?)
    }

    pub async fn reply(&mut self, outcome: Outcome) -> Result<Committed, GatesError> {
        self.writing()?.reply(outcome)?;
        self.flush().await
    }

    pub fn published(&mut self) -> Result<(), GatesError> {
        Ok(self.writing()?.published()?)
    }

    pub async fn chunks(
        &self,
        keys: &[ChunkKey],
        sink: &mut dyn ChunkSink,
    ) -> Result<(), GatesError> {
        self.writer()?;
        let mut held = Vec::with_capacity(keys.len());
        for key in keys {
            let Some((stored, body)) = self
                .prefetched_chunks
                .iter()
                .find(|(stored, _)| stored.seq == key.seq && stored.ord == key.ord)
            else {
                return Ok(self.store.chunks(&self.session, keys, sink).await?);
            };
            if stored.hash != key.hash {
                return Err(GatesError::Store(StoreError::Backend(
                    "a chunk row holds another hash".to_owned(),
                )));
            }
            held.push((key, body));
        }
        for (key, body) in held {
            sink.chunk(*key, body)?;
        }
        Ok(())
    }

    pub(crate) async fn claim(&mut self) -> Result<(), GatesError> {
        let (read, idle) = match &self.lane {
            Lane::Reading(writer) => (
                writer.live().head(),
                writer.pending().is_empty() && writer.sending().is_none(),
            ),
            Lane::Writing(_) => return Ok(()),
            Lane::Fenced(head) => return Err(GatesError::Fenced(*head)),
        };
        if !idle
            && !crate::sim::mutated(crate::sim::Mutation::StaleClaimed)
            && !crate::sim::mutated(crate::sim::Mutation::ClaimUnchecked)
            && let Some(tip) = self.store.tip(&self.session).await?
            && (tip.head.epoch != read.epoch
                || tip.head.last != read.last
                || tip.head.root != read.root)
        {
            self.lane = Lane::Fenced(tip.head);
            return Err(GatesError::Fenced(tip.head));
        }
        let claimed = self.store.claim(&self.session).await?;
        if (claimed.last != read.last || claimed.root != read.root)
            && !crate::sim::mutated(crate::sim::Mutation::ClaimUnchecked)
        {
            // The head advanced between our open and this claim.  Since
            // claim already bumped the epoch, the previous owner is now
            // fenced.  Re-read the live context so our view includes the
            // entries the previous owner committed, then continue as the
            // new writer.  This is safe only when the Writer has no
            // pending or sending entries that would be lost.
            if !idle {
                self.lane = Lane::Fenced(claimed);
                return Err(GatesError::Fenced(claimed));
            }
            let mut resume = Resume::new(self.session.key());
            let stored = self
                .store
                .live(&self.session, &mut resume)
                .await
                .map_err(GatesError::Store)?;
            let prefetched = resume.take_templates();
            let prefetched_chunks = resume.take_chunks();
            let live = resume.finish(stored)?;
            let mut writer = Writer::new(
                self.session.clone(),
                live,
                self.policy.codec,
                self.policy.at_risk,
            )
            .with_thinking(self.policy.thinking);
            writer.claimed(claimed)?;
            self.lane = Lane::Writing(writer);
            self.prefetched.extend(prefetched);
            self.prefetched_chunks.extend(prefetched_chunks);
            assert!(matches!(self.lane, Lane::Writing(_)));
            return Ok(());
        }
        let claimed = Head {
            deferred_base: read.deferred_base,
            ..claimed
        };
        let (lane, claiming) = match std::mem::replace(&mut self.lane, Lane::Fenced(claimed)) {
            Lane::Reading(mut writer) => match writer.claimed(claimed) {
                Ok(()) => (Lane::Writing(writer), Ok(())),
                Err(error) => (Lane::Reading(writer), Err(error)),
            },
            other => (other, Ok(())),
        };
        self.lane = lane;
        claiming?;
        assert!(matches!(self.lane, Lane::Writing(_)));
        assert_eq!(self.writer()?.live().head(), claimed);
        Ok(())
    }

    /// Reads the current tip from SQL and returns a fencing error if the
    /// epoch has advanced past this session's known epoch.
    pub async fn verify_fence(&mut self) -> Result<(), GatesError> {
        let epoch = match &self.lane {
            Lane::Writing(writer) => writer.live().head().epoch,
            Lane::Reading(writer) => writer.live().head().epoch,
            Lane::Fenced(head) => return Err(GatesError::Fenced(*head)),
        };
        let Some(tip) = self.store.tip(&self.session).await? else {
            return Ok(());
        };
        if tip.head.epoch != epoch {
            self.lane = Lane::Fenced(tip.head);
            return Err(GatesError::Fenced(tip.head));
        }
        Ok(())
    }
    #[inline(never)]
    pub fn flush<'a>(&'a mut self) -> crate::GateFuture<'a, Result<Committed, GatesError>> {
        Box::pin(self.flush_inner())
    }

    async fn flush_inner(&mut self) -> Result<Committed, GatesError> {
        let combined = match &self.lane {
            Lane::Reading(writer) if writer.sending().is_some() => {
                if !crate::sim::mutated(crate::sim::Mutation::StaleClaimed)
                    && !crate::sim::mutated(crate::sim::Mutation::ClaimUnchecked)
                {
                    let read = writer.live().head();
                    self.store.next_epoch(read.epoch).and_then(|next_epoch| {
                        let gate = writer.sending()?;
                        (gate.header.epoch == next_epoch).then_some((read, next_epoch))
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        if combined.is_none() {
            self.claim().await?;
        }
        let (resolution, templates, kind, gate_len, gate_check) = {
            let writer = match &self.lane {
                Lane::Reading(writer) | Lane::Writing(writer) => writer,
                Lane::Fenced(head) => return Err(GatesError::Fenced(*head)),
            };
            let gate = writer
                .sending()
                .ok_or(GatesError::Writer(WriterError::NotSending))?;
            let before = match combined {
                Some((read, next_epoch)) => Head {
                    epoch: next_epoch,
                    ..read
                },
                None => writer.live().head(),
            };
            let templates = writer.sending_templates().to_vec();
            let kind = gate.header.kind;
            let gate_len = gate.bytes.len() as u64;
            let gate_check = self.store.keeps_snapshots().then(|| check(&gate.bytes));
            let uploads: Vec<(Hash, &[u8])> = self
                .uploads
                .iter()
                .filter(|(digest, _)| templates.contains(digest))
                .map(|(digest, body)| (*digest, body.as_slice()))
                .collect();
            let appended = match combined {
                Some((read, _)) => {
                    self.store
                        .claim_and_append(&self.session, read, gate, &templates, &uploads)
                        .await
                }
                None => {
                    self.store
                        .append_templated(&self.session, before, gate, &templates, &uploads)
                        .await
                }
            };
            drop(uploads);
            let resolution = match appended {
                Ok(head) => Resolution::Committed(head),
                Err(GateError::Fenced { head }) => Resolution::Fenced(head),
                Err(GateError::Backend(StoreError::NotCommitted(_))) => Resolution::Retry,
                Err(GateError::Uncertain | GateError::Backend(_)) => {
                    let Some(tip) = self.store.tip(&self.session).await? else {
                        return Err(GatesError::Store(StoreError::NotCommitted(
                            "the session has no head".to_owned(),
                        )));
                    };
                    resolve(gate, before, tip)
                }
            };
            (resolution, templates, kind, gate_len, gate_check)
        };
        match resolution {
            Resolution::Committed(head) => {
                if let Some((read, next_epoch)) = combined {
                    let claimed = Head {
                        epoch: next_epoch,
                        ..read
                    };
                    let (lane, claiming) =
                        match std::mem::replace(&mut self.lane, Lane::Fenced(claimed)) {
                            Lane::Reading(mut writer) => match writer.claimed(claimed) {
                                Ok(()) => (Lane::Writing(writer), Ok(())),
                                Err(error) => (Lane::Reading(writer), Err(error)),
                            },
                            other => (other, Ok(())),
                        };
                    self.lane = lane;
                    claiming?;
                }
                let stored_bytes = self.store.last_stored_bytes(&self.session);
                let mut committed = self.writing()?.committed_stored(head, stored_bytes)?;
                self.last_check = gate_check.map(|check| (head.last, check));
                self.snapshot_absent_at = None;
                self.keep_recent(std::mem::take(&mut committed.chunks), committed.compressed);
                self.uploads
                    .retain(|(digest, _)| !templates.contains(digest));
                if kind == Kind::Compaction
                    && let Some(viewed) = &self.viewed
                    && !crate::sim::mutated(crate::sim::Mutation::RootsKept)
                {
                    viewed.set(self.referenced().into_iter().collect());
                }
                self.checkpoint_bytes = self.checkpoint_bytes.saturating_add(gate_len);
                let due_gates = self.checkpoint_every_gates > 0
                    && head.last.saturating_sub(self.checkpoint_seq) >= self.checkpoint_every_gates;
                let due_bytes = self.checkpoint_every_bytes > 0
                    && self.checkpoint_bytes >= self.checkpoint_every_bytes;
                if self.store.keeps_snapshots()
                    && head.last > 0
                    && head.deferred_base == 0
                    && (due_gates || due_bytes)
                    && let Some(gate_check) = gate_check
                    && let Ok(writer) = self.writer()
                    && let Ok(Some(sealed)) = crate::kept::Kept::encode_live_only(
                        head.last,
                        head.root,
                        gate_check,
                        self.session.key(),
                        self.policy.codec,
                        writer.live(),
                        &self.chunks,
                    )
                    && self.put_sealed(sealed).await.unwrap_or(false)
                {
                    self.checkpoint_seq = head.last;
                    self.checkpoint_bytes = 0;
                }
                Ok(committed)
            }
            Resolution::Retry => {
                let _ = self
                    .writing()
                    .and_then(|writer| writer.cancel_sending().map_err(GatesError::Writer));
                Err(GatesError::Uncommitted)
            }
            Resolution::Fenced(head) => {
                self.lane = Lane::Fenced(head);
                Err(GatesError::Fenced(head))
            }
        }
    }
}

struct TailResume {
    session_key: u64,
    live: LiveContext,
    after: u64,
    expected_root: u64,
    templates: Vec<(Hash, Vec<u8>)>,
    chunks: Vec<(ChunkKey, Vec<u8>)>,
}

impl TailResume {
    const fn new(session_key: u64, live: LiveContext, after: u64, expected_root: u64) -> Self {
        Self {
            session_key,
            live,
            after,
            expected_root,
            templates: Vec::new(),
            chunks: Vec::new(),
        }
    }
}

impl TailResume {
    fn tail(&mut self, decoded: nanocode_gatelog::Decoded) -> Result<(), StoreError> {
        if let Some(indexed) = self.live.indexed()
            && (decoded.header.kind == Kind::Compaction
                || decoded.entries.iter().any(
                    |entry| matches!(entry, Entry::Tools(logged) if logged.as_slice() != indexed),
                ))
        {
            return Err(StoreError::Backend(
                "tail gates change the indexed tool table".to_owned(),
            ));
        }
        self.live
            .apply(decoded)
            .map_err(|error| StoreError::Backend(error.to_string()))
    }
}

impl LiveSink for TailResume {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        if head.root != self.expected_root || head.last < self.after {
            return Err(StoreError::Backend(
                "the log moved past the snapshot root".to_owned(),
            ));
        }
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        if seq <= self.after {
            return Ok(());
        }
        let decoded = decode(self.session_key, record)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        self.tail(decoded)
    }

    fn gate_plain(
        &mut self,
        seq: u64,
        gate: &nanocode_gatelog::PlainGate,
    ) -> Result<(), StoreError> {
        if seq <= self.after {
            return Ok(());
        }
        let decoded = gate
            .decoded()
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        self.tail(decoded)
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.templates.push((digest, body.to_vec()));
        Ok(())
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.push((key, body.to_vec()));
        Ok(())
    }
}

struct Prefetching(Vec<(ChunkKey, Vec<u8>)>);

impl ChunkSink for Prefetching {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push((key, body.to_vec()));
        Ok(())
    }

    fn chunk_owned(&mut self, key: ChunkKey, body: Vec<u8>) -> Result<(), StoreError> {
        self.0.push((key, body));
        Ok(())
    }
}

struct NoopSnapshotSink;

impl nanocode_gatelog::SnapshotSink for NoopSnapshotSink {
    fn row(&mut self, _key: &[u8], _body: &[u8]) -> Result<(), StoreError> {
        Ok(())
    }
}
