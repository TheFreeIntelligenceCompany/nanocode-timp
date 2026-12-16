use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{
    self as gatelog, AtRisk, Block, ChunkKey, ChunkSink, ClientId, Codec, Committed, Encoded,
    GateError, GateStore, Hash, Head, InputClass, LiveSink, Outcome, Session, ThinkingRetention,
    Tip,
};
use nanocode_gates::{GateSession, GatesError, Policy, Window};
use nanocode_sync::{Atom, block_on};

use super::{Invariant, Run};
use crate::executor::{Clock, Executor, Task};
use crate::rng::Rng;

pub const COVERAGE: &[&str] = &[
    "claims_read_only",
    "claims_race_crossed",
    "claims_race_serial",
    "claims_stale_refused",
    "claims_owner_kept",
];

const SEEDED_MIN: u64 = 1;
const SEEDED_MAX: u64 = 4;
const RACERS: usize = 2;
const STALE: usize = RACERS;
const READER: usize = RACERS + 1;
const SEEDER: usize = RACERS + 2;
const SEEN_TURNS: u64 = 4;

const POLICY: Policy = Policy {
    codec: Codec::Plain,
    at_risk: AtRisk { max: None },
    seen: Window::Turns(SEEN_TURNS),
    thinking: ThinkingRetention::Session,
};

struct Yield(bool);

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        context.waker().wake_by_ref();
        Poll::Pending
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Claim,
    Append,
}

struct Paced {
    inner: Arc<dyn GateStore>,
    steps: Arc<Atom<Vec<Step>>>,
    writes: Arc<AtomicU64>,
}

impl Paced {
    fn landed(&self, step: Step) {
        self.steps.update(|steps| steps.push(step));
    }
}

impl GateStore for Paced {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            Yield(false).await;
            self.writes.fetch_add(1, Ordering::AcqRel);
            let claimed = self.inner.claim(session).await;
            self.landed(Step::Claim);
            Yield(false).await;
            claimed
        })
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            Yield(false).await;
            self.inner.tip(session).await
        })
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        self.inner.next_epoch(current)
    }

    fn claim_and_append<'a>(
        &'a self,
        session: &'a Session,
        expected: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            Yield(false).await;
            self.writes.fetch_add(1, Ordering::AcqRel);
            self.landed(Step::Claim);
            Yield(false).await;
            let appended = self
                .inner
                .claim_and_append(session, expected, gate, templates, uploads)
                .await;
            self.landed(Step::Append);
            appended
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            Yield(false).await;
            self.writes.fetch_add(1, Ordering::AcqRel);
            let appended = self.inner.append(session, head, gate).await;
            self.landed(Step::Append);
            appended
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.writes.fetch_add(1, Ordering::AcqRel);
        self.inner.put_template(digest, body)
    }
}

#[derive(Default)]
struct Gates(Vec<(u64, Vec<u8>)>);

impl LiveSink for Gates {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.0.push((seq, record.to_vec()));
        Ok(())
    }
}

struct Harness<'h> {
    label: &'static str,
    session: Session,
    open: &'h dyn Fn() -> Arc<dyn GateStore>,
    written: &'h dyn Fn() -> u64,
    steps: Arc<Atom<Vec<Step>>>,
    writes: Arc<AtomicU64>,
}

fn client(writer: usize, turn: u64) -> ClientId {
    let mut id = [0; gatelog::ID_BYTES];
    id[0] = u8::try_from(writer).expect("a writer number fits in a byte");
    id[1..9].copy_from_slice(&turn.to_le_bytes());
    id
}

async fn turn(session: &mut GateSession, id: ClientId) -> Result<Committed, GatesError> {
    session.input(InputClass::Prompt, id, b"a claims turn")?;
    session
        .output(0, vec![Block::Text("answer".to_owned())], 0, true)
        .await?;
    let committed = session.reply(Outcome::Completed).await?;
    session.published()?;
    Ok(committed)
}

impl Harness<'_> {
    fn paced(&self) -> Arc<dyn GateStore> {
        Arc::new(Paced {
            inner: (self.open)(),
            steps: Arc::clone(&self.steps),
            writes: Arc::clone(&self.writes),
        })
    }

    fn writes(&self) -> (u64, u64) {
        ((self.written)(), self.writes.load(Ordering::Acquire))
    }

    fn gates(&self) -> Vec<(u64, Vec<u8>)> {
        let mut gates = Gates::default();
        block_on((self.open)().live(&self.session, &mut gates))
            .expect("the claims harness reads its own session");
        gates.0
    }

    fn opened(&self, run: &mut Run, store: Arc<dyn GateStore>) -> Option<GateSession> {
        match block_on(GateSession::open(store, self.session.clone(), POLICY)) {
            Ok(session) => Some(session),
            Err(error) => {
                run.fail(
                    Invariant::D1,
                    format!("{}: a session failed to open: {error}", self.label),
                );
                None
            }
        }
    }

    fn read_only(&self, run: &mut Run, before: (u64, u64), what: &str) {
        let after = self.writes();
        run.checked(Invariant::D6);
        if after == before {
            run.cover("claims_read_only");
            return;
        }
        run.fail(
            Invariant::D6,
            format!(
                "{}: {what} wrote {} store rows and made {} claims or appends",
                self.label,
                after.0 - before.0,
                after.1 - before.1
            ),
        );
    }
}

impl Harness<'_> {
    fn seed(&self, run: &mut Run, rng: &mut Rng) -> bool {
        let store = self.paced();
        let before = self.writes();
        let Some(mut seeder) = self.opened(run, store) else {
            return false;
        };
        self.read_only(run, before, "opening a session the store does not hold");
        for at in 0..rng.range(SEEDED_MIN, SEEDED_MAX) {
            if let Err(error) = block_on(turn(&mut seeder, client(SEEDER, at))) {
                run.fail(
                    Invariant::D1,
                    format!("{}: the only writer failed turn {at}: {error}", self.label),
                );
                return false;
            }
        }
        true
    }

    fn race(&self, run: &mut Run, mut racers: Vec<GateSession>) -> Option<(u64, GateSession)> {
        self.steps.update(Vec::clear);
        let answers: Vec<RefCell<Option<Result<Committed, GatesError>>>> =
            (0..RACERS).map(|_| RefCell::new(None)).collect();
        let mut executor = Executor::new(Clock::new(), Rng::derive(run.seed, self.label));
        let tasks: Vec<Task<'_>> = racers
            .iter_mut()
            .zip(&answers)
            .enumerate()
            .map(|(at, (session, answer))| -> Task<'_> {
                Box::pin(async move {
                    answer.replace(Some(turn(session, client(at, 0)).await));
                })
            })
            .collect();
        executor.run(tasks, None);
        let steps = self.steps.read(Clone::clone);
        let crossed = steps
            .iter()
            .take_while(|step| **step == Step::Claim)
            .count()
            >= RACERS;
        run.cover(if crossed {
            "claims_race_crossed"
        } else {
            "claims_race_serial"
        });
        let answers: Vec<_> = answers.into_iter().map(RefCell::into_inner).collect();
        let winner = answers
            .iter()
            .position(|answer| matches!(answer, Some(Ok(_))));
        let last = self.judge(run, &racers, answers, crossed)?;
        Some((last, racers.swap_remove(winner?)))
    }

    fn judge(
        &self,
        run: &mut Run,
        racers: &[GateSession],
        answers: Vec<Option<Result<Committed, GatesError>>>,
        crossed: bool,
    ) -> Option<u64> {
        run.checked(Invariant::D4);
        let shape = if crossed {
            "after both claimed"
        } else {
            "one after the other"
        };
        let committed: Vec<u64> = answers
            .iter()
            .filter_map(|answer| match answer {
                Some(Ok(committed)) => Some(committed.head.last),
                _ => None,
            })
            .collect();
        if committed.len() > 1 {
            run.fail(
                Invariant::D4,
                format!(
                    "{}: two resumed writers both committed ({shape}): {committed:?}",
                    self.label
                ),
            );
            return None;
        }
        for (racer, answer) in racers.iter().zip(&answers) {
            match answer {
                Some(Ok(_)) => {}
                Some(Err(GatesError::Fenced(_))) if racer.fenced().is_some() => {}
                other => {
                    run.fail(
                        Invariant::D1,
                        format!(
                            "{}: a resumed writer that lost the race ({shape}) answered {other:?}",
                            self.label
                        ),
                    );
                    return None;
                }
            }
        }
        let Some(&last) = committed.first() else {
            run.fail(
                Invariant::D1,
                format!("{}: neither resumed writer committed ({shape})", self.label),
            );
            return None;
        };
        Some(last)
    }

    fn stale(&self, run: &mut Run, mut stale: GateSession, last: u64, mut owner: GateSession) {
        let before = self.gates();
        let answer = block_on(turn(&mut stale, client(STALE, 0)));
        let after = self.gates();
        run.checked(Invariant::D4);
        if after != before || before.last().map(|(seq, _)| *seq) != Some(last) {
            run.fail(
                Invariant::D4,
                format!(
                    "{}: a writer that opened at an older head moved the log from gate {last} to {:?}",
                    self.label,
                    after.last().map(|(seq, _)| *seq)
                ),
            );
            return;
        }
        match answer {
            Err(GatesError::Fenced(_)) if stale.fenced().is_some() => {
                run.cover("claims_stale_refused")
            }
            other => {
                run.fail(
                    Invariant::D4,
                    format!(
                        "{}: a writer that opened at an older head answered {other:?}",
                        self.label
                    ),
                );
                return;
            }
        }
        match block_on(turn(&mut owner, client(STALE, 1))) {
            Ok(_) => run.cover("claims_owner_kept"),
            Err(error) => run.fail(
                Invariant::D4,
                format!(
                    "{}: the writer that won the log failed its next turn after a writer that opened at an older head was refused: {error}",
                    self.label
                ),
            ),
        }
    }
}

pub fn check(
    run: &mut Run,
    label: &'static str,
    open: &dyn Fn() -> Arc<dyn GateStore>,
    written: &dyn Fn() -> u64,
) {
    let harness = Harness {
        label,
        session: Session::new(label),
        open,
        written,
        steps: Arc::new(Atom::new(Vec::new())),
        writes: Arc::new(AtomicU64::new(0)),
    };
    let mut rng = Rng::derive(run.seed, label);
    if !harness.seed(run, &mut rng) {
        return;
    }
    let stores: Vec<Arc<dyn GateStore>> = (0..=READER).map(|_| harness.paced()).collect();
    let before = harness.writes();
    let mut opened: Vec<GateSession> = Vec::with_capacity(stores.len());
    for store in stores.iter().take(READER) {
        let Some(session) = harness.opened(run, Arc::clone(store)) else {
            return;
        };
        opened.push(session);
    }
    if let Err(error) = block_on(GateSession::read(
        Arc::clone(&stores[READER]),
        harness.session.clone(),
        POLICY,
    )) {
        run.fail(
            Invariant::D1,
            format!("{label}: a session failed to read: {error}"),
        );
        return;
    }
    harness.read_only(run, before, "opening and reading a session");
    let stale = opened.pop().expect("the stale writer opened");
    if let Some((last, owner)) = harness.race(run, opened) {
        harness.stale(run, stale, last, owner);
    }
}
