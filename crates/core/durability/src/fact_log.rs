use std::collections::BTreeMap;

use serde_json::value::RawValue;

use crate::{
    Digest, DurableFold, FactSink, FoldError, Folded, InputKind, OwnedFact, Snapshot, StoreError,
    StoreFuture, StoredFact, Values,
};

pub struct Replay {
    pub snapshot: Option<Snapshot>,
    pub facts: Vec<(u64, StoredFact)>,
    pub blobs: BTreeMap<Digest, Box<RawValue>>,
}

pub enum Opening {
    Replayed {
        replay: Replay,
        head: u64,
    },
    Indexed {
        replay: Replay,
        values: Values,
        head: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactToolOutcome {
    Completed,
    Failed,
    Unknown,
}

#[derive(Clone, Debug)]
pub enum FactTranscriptItem {
    User(String),
    Reasoning(String),
    Assistant(String),
    Tool {
        call_id: String,
        name: String,
        arguments: String,
        parent_call_id: Option<String>,
    },
    ToolResult {
        call_id: String,
        output: String,
        outcome: FactToolOutcome,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FactTurnStatus {
    Completed,
    Failed,
    Cancelled,
    Pending,
}

#[derive(Clone, Debug)]
pub struct FactTurn {
    pub id: String,
    pub preview: Option<String>,
    pub status: FactTurnStatus,
    pub input: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct FactHistory {
    pub transcript: Vec<FactTranscriptItem>,
    pub turns: Vec<FactTurn>,
}

pub type Append = Box<dyn FnOnce(Replay, &mut dyn FactSink) -> Result<u64, FoldError> + Send>;

pub trait FactLogs: Send + Sync {
    fn scoped(&self, state: &str, turns: bool) -> std::sync::Arc<dyn FactLog>;

    fn described(
        &self,
        _state: String,
        _summary: crate::StateSummary,
    ) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn history(
        &self,
        _state: String,
    ) -> StoreFuture<'_, Result<Option<serde_json::Value>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn typed_history(
        &self,
        _state: String,
    ) -> StoreFuture<'_, Result<Option<FactHistory>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn steer_read(
        &self,
        _state: String,
        _message_id: String,
    ) -> StoreFuture<'_, Result<Option<Option<bool>>, StoreError>> {
        Box::pin(async { Ok(None) })
    }

    fn answers_after(
        &self,
        _state: String,
        _request_id: String,
    ) -> StoreFuture<'_, Result<Option<Vec<(String, String)>>, StoreError>> {
        Box::pin(async { Ok(None) })
    }
}

pub trait FactLog: Send + Sync {
    fn replay(&self) -> StoreFuture<'_, Result<Replay, StoreError>>;

    fn replay_cached<'a>(
        &'a self,
        _family: &'a str,
        _format: u32,
    ) -> StoreFuture<'a, Result<Replay, StoreError>> {
        self.replay()
    }

    fn replay_head<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<(Replay, u64), StoreError>> {
        Box::pin(async move {
            let replay = self.replay_cached(family, format).await?;
            let fact = replay.facts.last().map_or(0, |(seq, _)| *seq);
            let snapshot = replay.snapshot.as_ref().map_or(0, |snapshot| snapshot.seq);
            let head = fact.max(snapshot);
            Ok((replay, head))
        })
    }

    fn opening<'a>(
        &'a self,
        family: &'a str,
        format: u32,
    ) -> StoreFuture<'a, Result<Opening, StoreError>> {
        Box::pin(async move {
            let (replay, head) = self.replay_head(family, format).await?;
            Ok(Opening::Replayed { replay, head })
        })
    }

    fn append(&self, after: u64, write: Append) -> StoreFuture<'_, Result<u64, StoreError>>;

    fn pin(&self) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn logs_facts(&self) -> StoreFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn content_refs(&self) -> bool {
        false
    }

    fn resend_turns(&self) -> Option<u64> {
        None
    }

    fn reconciles(&self) -> bool {
        false
    }

    fn holds<'a>(&'a self, _input: &'a InputKind) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }

    fn remembers(&self) -> bool {
        false
    }

    fn remember(&self, _snapshot: Snapshot) {}

    fn persists(&self) -> bool {
        false
    }

    fn persist(&self, _snapshot: Snapshot) -> StoreFuture<'_, Result<(), StoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn snapshot_due(&self, _gates: u64, _bytes: u64) -> StoreFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Ok(false) })
    }

    /// Remaining byte budget for Fold sections before a snapshot's written size exceeds
    /// live.stored() when no prior chunks exist; None when unbounded or unknown.
    fn snapshot_budget(&self) -> StoreFuture<'_, Result<Option<u64>, StoreError>> {
        Box::pin(async { Ok(None) })
    }
}

struct Forward<'a>(&'a mut dyn FactSink);

impl FactSink for Forward<'_> {
    fn next(&self) -> u64 {
        self.0.next()
    }

    fn put_blob(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.0.put_blob(digest, json)
    }

    fn put_interned(&mut self, digest: &Digest, json: &RawValue) -> Result<(), FoldError> {
        self.0.put_interned(digest, json)
    }

    fn append(&mut self, fact: StoredFact) -> Result<u64, FoldError> {
        self.0.append(fact)
    }

    fn cache_due(&self) -> bool {
        self.0.cache_due()
    }

    fn values(&self) -> Option<&Values> {
        self.0.values()
    }

    fn cache(&mut self, snapshot: &Snapshot) -> Result<Vec<(u64, StoredFact)>, FoldError> {
        self.0.cache(snapshot)
    }
}

fn folded<F: DurableFold>(replay: Replay) -> Result<Folded<F>, FoldError> {
    let Replay {
        snapshot,
        facts,
        blobs,
    } = replay;
    let blob = |digest: &Digest| {
        blobs
            .get(digest)
            .map(|json| &**json)
            .ok_or(FoldError::MissingBlob { digest: *digest })
    };
    Folded::open(snapshot, facts, blob).map(|(folded, _)| folded)
}

fn indexed<F: DurableFold>(replay: Replay, values: Values) -> Result<Folded<F>, FoldError> {
    let Replay {
        snapshot,
        facts,
        blobs,
    } = replay;
    assert!(
        facts
            .iter()
            .all(|(_, fact)| !matches!(fact, crate::Fact::Marker(crate::Marker::Blob { .. }))),
        "an indexed replay holds its blobs in its values, never as markers"
    );
    let start = match snapshot {
        Some(snapshot) => folded(Replay {
            snapshot: Some(Snapshot { values, ..snapshot }),
            facts: Vec::new(),
            blobs: BTreeMap::new(),
        })?,
        None => Folded::over(values),
    };
    caught_up(
        start,
        Replay {
            snapshot: None,
            facts,
            blobs,
        },
    )
}

fn caught_up<F: DurableFold>(
    mut folded: Folded<F>,
    unseen: Replay,
) -> Result<Folded<F>, FoldError> {
    let Replay {
        snapshot,
        facts,
        blobs,
    } = unseen;
    assert!(
        snapshot.is_none(),
        "the facts a fold has not seen come without a snapshot"
    );
    assert!(
        facts.iter().all(|(seq, _)| *seq > folded.seq()),
        "the facts a fold has not seen follow it"
    );
    let blob = |digest: &Digest| {
        blobs
            .get(digest)
            .map(|json| &**json)
            .ok_or(FoldError::MissingBlob { digest: *digest })
    };
    folded.prepare_replay(&facts);
    let outcome = (|| {
        for (seq, fact) in &facts {
            folded.replay(*seq, fact, &blob)?;
        }
        Ok(())
    })();
    folded.finish_replay();
    outcome?;
    Ok(folded)
}

pub async fn fold_facts<F: DurableFold>(log: &dyn FactLog) -> Result<Folded<F>, StoreError> {
    let (folded, head) = match opened::<F>(log).await? {
        (Err(FoldError::Decode { .. }), _, true) => {
            crate::sim::refused_snapshot();
            let (folded, head, _) = opened::<F>(log).await?;
            (folded.map_err(StoreError::from)?, head)
        }
        (folded, head, _) => (folded.map_err(StoreError::from)?, head),
    };
    if crate::sim::mutated(crate::sim::Mutation::FoldStopsAtOwnFact) {
        return Ok(folded);
    }
    Ok(folded.seen_through(head))
}

async fn opened<F: DurableFold>(
    log: &dyn FactLog,
) -> Result<(Result<Folded<F>, FoldError>, u64, bool), StoreError> {
    Ok(match log.opening(F::FAMILY, F::FORMAT).await? {
        Opening::Replayed { replay, head } => {
            let snapshot = replay.snapshot.is_some();
            (folded(replay), head, snapshot)
        }
        Opening::Indexed {
            replay,
            values,
            head,
        } => {
            let snapshot = replay.snapshot.is_some();
            (indexed(replay, values), head, snapshot)
        }
    })
}

pub async fn commit_fact<F>(
    log: &dyn FactLog,
    folded: Folded<F>,
    fact: OwnedFact<F::Decision>,
) -> Result<(Folded<F>, u64), StoreError>
where
    F: DurableFold + Send + 'static,
    F::Decision: Send + 'static,
{
    let (folded, seq) = commit_fact_with(log, folded, move |_| Ok(Some(fact))).await?;
    Ok((
        folded,
        seq.expect("a fact decided before the append commits"),
    ))
}

pub async fn commit_fact_with<F, D, P>(
    log: &dyn FactLog,
    folded: Folded<F>,
    decide: D,
) -> Result<(Folded<F>, Option<u64>), StoreError>
where
    F: DurableFold + Send + 'static,
    F::Decision: Send + 'static,
    D: FnOnce(&F) -> Result<Option<P>, FoldError> + Send + 'static,
    P: std::borrow::Borrow<OwnedFact<F::Decision>>,
{
    let (slot, mut committed) = nanocode_sync::oneshot::channel();
    let after = folded.seq();
    log.append(
        after,
        Box::new(move |unseen, sink| {
            let mut folded = caught_up(folded, unseen)?;
            if let Some(values) = sink.values() {
                folded = folded.indexed_through(sink.next() - 1, values)?;
            }
            let Some(fact) = decide(folded.state())? else {
                let seq = folded.seq();
                drop(slot.send((folded, None)));
                return Ok(seq);
            };
            let mut forward = Forward(sink);
            let (mut folded, seq) = folded.commit(&mut forward, fact.borrow())?;
            if forward.cache_due() {
                folded = folded.cache(&mut forward)?;
            }
            drop(slot.send((folded, Some(seq))));
            Ok(seq)
        }),
    )
    .await?;
    let committed = committed
        .try_recv()
        .ok()
        .expect("an append that returned a seq committed its fold");
    Ok(committed)
}
