use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlQuery, SqlRow, SqlSink, SqlStatement, SqlStore, StoreError,
    StoreFuture,
};

use crate::{
    executor::Clock,
    faults::{LATENCY_MIN_NS_HIGH, LATENCY_MIN_NS_LOW, LATENCY_SPREAD_NS_MAX},
    rng::Rng,
    writeset::Lite,
};

const JOURNAL_SUFFIXES: [&str; 2] = [":subagents", ":cells"];
const JOURNAL_OPERATIONS: [&str; 2] = ["replace", "commit_many"];
const HEAD: &str = "UPDATE owners SET revision = ";
const CLAIMS: [&str; 3] = ["acquire", "acquire_many", "release"];
const FENCED_PPM: u64 = 500_000;

thread_local! {
    static JOURNAL_LOSSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(crate) fn journal_losses() -> u64 {
    JOURNAL_LOSSES.with(std::cell::Cell::get)
}

pub(crate) fn forget_journal_losses() {
    JOURNAL_LOSSES.with(|losses| losses.set(0));
}

#[derive(Clone)]
pub(crate) struct SimSql(Arc<Journals>);

pub(crate) struct Journals {
    lite: Arc<Lite>,
    clock: Arc<Clock>,
    latency: Mutex<Latency>,
    lost: Option<Mutex<Lost>>,
}

struct Latency {
    rng: Rng,
    min_ns: u64,
    spread_ns: u64,
}

struct Lost {
    rng: Rng,
    ppm: u64,
    heads: BTreeMap<String, (String, String)>,
}

impl SimSql {
    pub(crate) fn open(seed: u64, clock: &Arc<Clock>) -> Self {
        Self::with(seed, clock, None)
    }

    pub(crate) fn losing(seed: u64, ppm: u64, clock: &Arc<Clock>) -> Self {
        Self::with(
            seed,
            clock,
            Some(Mutex::new(Lost {
                rng: Rng::derive(seed, "sql journal"),
                ppm,
                heads: BTreeMap::new(),
            })),
        )
    }

    fn with(seed: u64, clock: &Arc<Clock>, lost: Option<Mutex<Lost>>) -> Self {
        let lite = Lite::open().expect("the sim SQLite opens");
        nanocode_sync::block_on(SqlStore::shared(Arc::clone(&lite)).migrate())
            .expect("the sim SQLite takes the records schema");
        let mut rng = Rng::derive(seed, "sql latency");
        let min_ns = rng.range(LATENCY_MIN_NS_LOW, LATENCY_MIN_NS_HIGH);
        let spread_ns = rng.range(0, LATENCY_SPREAD_NS_MAX);
        let latency = Mutex::new(Latency {
            rng,
            min_ns,
            spread_ns,
        });
        Self(Arc::new(Journals {
            lite,
            clock: Arc::clone(clock),
            latency,
            lost,
        }))
    }

    pub(crate) fn store(&self) -> SqlStore<Journals> {
        SqlStore::shared(Arc::clone(&self.0))
    }
}

impl Journals {
    async fn pause(&self) {
        let nanos = {
            let mut latency = self
                .latency
                .lock()
                .expect("the sim SQL latency is not poisoned");
            let spread = latency.spread_ns;
            latency.min_ns + latency.rng.below(spread + 1)
        };
        self.clock.sleep(Duration::from_nanos(nanos)).await;
    }

    fn lost(
        &self,
        operation: &str,
        statements: &[SqlStatement<'_>],
        results: &[Vec<SqlRow>],
    ) -> bool {
        let Some(lost) = &self.lost else {
            return false;
        };
        let mut lost = lost.lock().expect("the journal fault state is not poisoned");
        if CLAIMS.contains(&operation) {
            let claimed: Vec<&str> = statements
                .iter()
                .filter_map(|statement| statement.params.first().copied())
                .collect();
            lost.heads
                .retain(|state, _| !claimed.iter().any(|params| params.contains(state.as_str())));
            return false;
        }
        if !JOURNAL_OPERATIONS.contains(&operation) {
            return false;
        }
        let heads: BTreeMap<&str, (&str, &str)> = statements
            .iter()
            .filter(|statement| statement.sql.starts_with(HEAD))
            .filter_map(|statement| match statement.params[..] {
                [state, _, owner, fence, ..] => Some((state, (owner, fence))),
                _ => None,
            })
            .collect();
        let mut faulted = false;
        for row in results.iter().flatten() {
            let Some(Some(state)) = row.first() else {
                continue;
            };
            let Some(&(owner, fence)) = heads.get(state.as_str()) else {
                continue;
            };
            if !JOURNAL_SUFFIXES.iter().any(|suffix| state.ends_with(suffix)) {
                continue;
            }
            let head = (owner.to_owned(), fence.to_owned());
            let warm = lost.heads.insert(state.clone(), head.clone()) == Some(head);
            let ppm = lost.ppm;
            if warm && !faulted && lost.rng.chance(ppm) {
                faulted = true;
            }
        }
        if faulted {
            JOURNAL_LOSSES.with(|losses| losses.set(losses.get() + 1));
        }
        faulted
    }
}

impl Sql for Journals {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            self.pause().await;
            let results = self.lite.transaction(operation, statements).await;
            self.pause().await;
            let results = results?;
            if !self.lost(operation, statements, &results) {
                return Ok(results);
            }
            let fenced = self
                .lost
                .as_ref()
                .is_some_and(|lost| {
                    lost.lock()
                        .expect("the journal fault state is not poisoned")
                        .rng
                        .chance(FENCED_PPM)
                });
            Err(if fenced {
                StoreError::Fenced
            } else {
                StoreError::Backend(format!("sim: {operation} landed a journal head and reported it lost"))
            })
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        self.lite.call_bound()
    }

    fn binary_rows(&self) -> bool {
        self.lite.binary_rows()
    }

    fn stream<'a>(
        &'a self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.pause().await;
            let streamed = self
                .lite
                .stream(access, settle, operation, statements, sink)
                .await;
            self.pause().await;
            streamed
        })
    }
}
