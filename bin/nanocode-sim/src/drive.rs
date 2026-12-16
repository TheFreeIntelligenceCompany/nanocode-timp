use std::{
    future::{Future, poll_fn},
    io::Write,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    thread::Thread,
    time::{Duration, Instant},
};

use nanocode_executor::{Builder, Runtime, Sleep, UnixStream, block_on_io, sim, yield_now};
use nanocode_sync::{AtomicWaker, Slot};

use crate::rng::Rng;

const BUSY_PPM: u64 = 600_000;
const BUSY_YIELDS_PPM: u64 = 200_000;
const BUSY_TIMER_PPM: u64 = 300_000;
const BUSY_ROUNDS: u64 = 1_024;
const BUSY_PATIENCE: Duration = Duration::from_millis(250);
const THREADS_PPM: u64 = 600_000;
const MESSAGES_MIN: u64 = 8;
const MESSAGES_MAX: u64 = 48;
const PAUSES_US: [u64; 3] = [20, 50, 100];
const MULTI_PPM: u64 = 300_000;
const STALL: Duration = Duration::from_secs(1);
const WATCH: Duration = Duration::from_millis(1);
const GUARD_STALL: Duration = Duration::from_secs(20);
const ACK_WAIT: Duration = Duration::from_millis(10);
const SLEEPERS_PPM: u64 = 1_000_000;
const SLEEPERS_MIN: u64 = 4;
const SLEEPERS_MAX: u64 = 12;
const NAPS_MIN: u64 = 20;
const NAPS_MAX: u64 = 160;
const NAP_US_MIN: u64 = 50;
const NAP_US_MAX: u64 = 1_000;
const ROUNDS_MIN: u64 = 16;
const ROUNDS_MAX: u64 = 64;
const SPREAD_WORKERS_MIN: u64 = 2;
const SPREAD_WORKERS_MAX: u64 = 8;
const SPREAD_SETTLE: Duration = Duration::from_millis(10);
const SHARD_WORKERS_MIN: u64 = 2;
const SHARD_WORKERS_MAX: u64 = 8;
const SHARD_NAP: Duration = Duration::from_millis(1);
const SHARD_LATE: Duration = Duration::from_millis(5);

#[derive(Clone, Copy, Debug)]
pub struct Busy {
    pub yields: bool,
    pub timer: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Threads {
    pub messages: u64,
    pub pause_us: u64,
    pub receiver_multi: bool,
    pub spinner_multi: bool,
}

#[derive(Clone, Debug)]
pub struct Sleepers {
    pub naps: Vec<Vec<u64>>,
    pub rounds: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Spread {
    pub workers: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Shards {
    pub workers: u64,
}

pub fn shards_of(rng: &mut Rng) -> Shards {
    Shards {
        workers: rng.range(SHARD_WORKERS_MIN, SHARD_WORKERS_MAX),
    }
}

impl Shards {
    pub fn describe(self) -> String {
        format!("shards={}", self.workers)
    }
}

struct Crossing {
    readers: Vec<UnixStream>,
    late: UnixStream,
    go: Slot<nanocode_sync::oneshot::Receiver<()>>,
    naps: Vec<Slot<Pin<Box<Sleep>>>>,
    arrived: AtomicU64,
    bound: AtomicU64,
    gave_up: AtomicBool,
}

impl Crossing {
    fn gather(&self, count: &AtomicU64, workers: u64) -> bool {
        count.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        while count.load(Ordering::SeqCst) < workers {
            if self.gave_up.load(Ordering::SeqCst) || started.elapsed() >= STALL {
                self.gave_up.store(true, Ordering::SeqCst);
                return false;
            }
            std::thread::yield_now();
        }
        true
    }
}

fn drain(reader: &UnixStream) {
    let mut buffer = [0_u8; 8];
    while reader.try_read(&mut buffer).is_ok_and(|read| read > 0) {}
}

async fn cross(crossing: Arc<Crossing>, index: usize, workers: u64) -> Result<(), String> {
    let count = crossing.readers.len();
    if !crossing.gather(&crossing.arrived, workers) {
        return Err(format!(
            "{workers} tasks spawned onto {workers} idle workers never ran at once: queued work did not wake an idle worker"
        ));
    }
    drain(&crossing.readers[index]);
    if index == 0 {
        drain(&crossing.late);
    }
    let mut nap = Box::pin(nanocode_executor::sleep(SHARD_NAP));
    if poll_fn(|context| Poll::Ready(nap.as_mut().poll(context).is_ready())).await {
        return Err("a timer fired before its deadline".to_owned());
    }
    crossing.naps[index].put(nap);
    if !crossing.gather(&crossing.bound, workers) {
        return Err("a task never bound its socket and timer".to_owned());
    }
    if index == 0 {
        let go = crossing
            .go
            .take()
            .ok_or_else(|| "the go signal was taken twice".to_owned())?;
        let (done, finished) = nanocode_sync::oneshot::channel::<()>();
        let helper = nanocode_executor::spawn(async move {
            if go.await.is_ok() {
                done.send(()).ok();
            }
        });
        match block_on_io(nanocode_executor::timeout(STALL, crossing.late.readable())) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return Err(format!(
                    "a socket on the blocked worker's shard failed: {error}"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "a socket on a worker blocked in block_on_io was not delivered within {STALL:?}"
                ));
            }
        }
        if block_on_io(nanocode_executor::timeout(STALL, finished)).is_err() {
            return Err(format!(
                "a task queued on a worker blocked in block_on_io did not run within {STALL:?}"
            ));
        }
        helper
            .await
            .map_err(|error| format!("the helper task failed: {error}"))?;
    }
    let other = (index + 1) % count;
    let nap = crossing.naps[other]
        .take()
        .ok_or_else(|| "a timer was taken twice".to_owned())?;
    nap.await;
    crossing.readers[other]
        .readable()
        .await
        .map_err(|error| format!("a socket on another worker's shard failed: {error}"))?;
    drain(&crossing.readers[other]);
    Ok(())
}

struct Rescuing {
    done: Arc<AtomicBool>,
    rescuer: Option<std::thread::JoinHandle<()>>,
}

impl Rescuing {
    fn start() -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let rescuer = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    sim::rescue();
                    std::thread::sleep(WATCH);
                }
            })
        };
        Self {
            done,
            rescuer: Some(rescuer),
        }
    }
}

impl Drop for Rescuing {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(rescuer) = self.rescuer.take() {
            rescuer.join().ok();
        }
    }
}

pub fn shards(plan: Shards) -> Result<(), String> {
    let workers = usize::try_from(plan.workers).expect("a worker count fits in usize");
    let mut writers = Vec::with_capacity(workers + 1);
    let mut readers = Vec::with_capacity(workers);
    for _ in 0..=workers {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().expect("a socket pair opens");
        writer
            .set_nonblocking(true)
            .expect("a socket becomes nonblocking");
        readers.push(UnixStream::from_std(reader).expect("a socket registers"));
        writers.push(writer);
    }
    let late = readers
        .pop()
        .expect("one socket waits for the blocked worker");
    let (go, went) = nanocode_sync::oneshot::channel::<()>();
    let crossing = Arc::new(Crossing {
        readers,
        late,
        go: Slot::new(Some(went)),
        naps: (0..workers).map(|_| Slot::new(None)).collect(),
        arrived: AtomicU64::new(0),
        bound: AtomicU64::new(0),
        gave_up: AtomicBool::new(false),
    });
    let runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .build()
        .expect("a multi-thread runtime builds");
    std::thread::sleep(SPREAD_SETTLE);
    let writer = {
        let crossing = Arc::clone(&crossing);
        let writers: Vec<_> = writers
            .iter()
            .map(|writer| writer.try_clone().expect("a socket clones"))
            .collect();
        std::thread::spawn(move || {
            let started = Instant::now();
            while crossing.bound.load(Ordering::SeqCst) < plan.workers
                && !crossing.gave_up.load(Ordering::SeqCst)
                && started.elapsed() < STALL
            {
                std::thread::yield_now();
            }
            std::thread::sleep(SHARD_LATE);
            go.send(()).ok();
            for writer in &writers {
                nudge(writer);
            }
        })
    };
    let spawned = Arc::clone(&crossing);
    let spawner = runtime.spawn(async move {
        let tasks: Vec<_> = (0..workers)
            .map(|index| nanocode_executor::spawn(cross(Arc::clone(&spawned), index, plan.workers)))
            .collect();
        let mut outcome = Ok(());
        for task in tasks {
            let ended = task
                .await
                .map_err(|error| format!("a crossing task failed: {error}"))
                .and_then(|ended| ended);
            outcome = outcome.and(ended);
        }
        outcome
    });
    let crossed = match runtime.block_on(nanocode_executor::timeout(STALL, spawner)) {
        Ok(Ok(crossed)) => crossed,
        Ok(Err(error)) => Err(format!("the crossing spawner failed: {error}")),
        Err(_) => Err(format!(
            "{} workers did not finish crossing wakes within {STALL:?}: a wake reached the wrong shard or a blocked worker's shard went undriven",
            plan.workers
        )),
    };
    {
        let _rescuing = crossed.is_err().then(Rescuing::start);
        crossing.gave_up.store(true, Ordering::SeqCst);
        drop(runtime);
    }
    writer.join().ok();
    crossed?;
    nudge(&writers[0]);
    match block_on_io(nanocode_executor::timeout(
        STALL,
        crossing.readers[0].readable(),
    )) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!(
            "a socket on a dropped runtime's shard failed: {error}"
        )),
        Err(_) => Err(format!(
            "a socket on a dropped runtime's shard was not driven within {STALL:?}"
        )),
    }
}

pub fn spread_of(rng: &mut Rng) -> Spread {
    Spread {
        workers: rng.range(SPREAD_WORKERS_MIN, SPREAD_WORKERS_MAX),
    }
}

impl Spread {
    pub fn describe(self) -> String {
        format!("spread={}", self.workers)
    }
}

pub fn spread(plan: Spread) -> Result<(), String> {
    let workers = usize::try_from(plan.workers).expect("a worker count fits in usize");
    let runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .build()
        .expect("a multi-thread runtime builds");
    std::thread::sleep(SPREAD_SETTLE);
    let arrived = Arc::new(AtomicU64::new(0));
    let met = Arc::new(AtomicU64::new(0));
    let together = Arc::new(AtomicU64::new(0));
    let parked = Arc::new(AtomicU64::new(0));
    let homed = Arc::new(AtomicU64::new(0));
    let gave_up = Arc::new(AtomicBool::new(false));
    let tasks_total = plan.workers * plan.workers;
    let (
        spawned_arrived,
        spawned_met,
        spawned_together,
        spawned_parked,
        spawned_homed,
        spawned_gave_up,
    ) = (
        Arc::clone(&arrived),
        Arc::clone(&met),
        Arc::clone(&together),
        Arc::clone(&parked),
        Arc::clone(&homed),
        Arc::clone(&gave_up),
    );
    let spawner = runtime.spawn(async move {
        let (all_parked, parked_all) = nanocode_sync::oneshot::channel::<()>();
        let all_parked = Arc::new(Slot::new(Some(all_parked)));
        let (all_homed, homed_all) = nanocode_sync::oneshot::channel::<()>();
        let all_homed = Arc::new(Slot::new(Some(all_homed)));
        let mut doors = Vec::with_capacity(workers * workers);
        let tasks: Vec<_> = (0..tasks_total)
            .map(|_| {
                let (door, knocked) = nanocode_sync::oneshot::channel::<()>();
                doors.push(door);
                let (gate, opened) = nanocode_sync::oneshot::channel::<u64>();
                let home = Arc::new(Slot::new(None));
                let (arrived, met, parked, homed, gave_up, all_parked, all_homed, at) = (
                    Arc::clone(&spawned_arrived),
                    Arc::clone(&spawned_met),
                    Arc::clone(&spawned_parked),
                    Arc::clone(&spawned_homed),
                    Arc::clone(&spawned_gave_up),
                    Arc::clone(&all_parked),
                    Arc::clone(&all_homed),
                    Arc::clone(&home),
                );
                let task = nanocode_executor::spawn(async move {
                    if parked.fetch_add(1, Ordering::SeqCst) + 1 == tasks_total
                        && let Some(all_parked) = all_parked.take()
                    {
                        all_parked.send(()).ok();
                    }
                    if knocked.await.is_err() {
                        return;
                    }
                    at.put(std::thread::current().id());
                    if homed.fetch_add(1, Ordering::SeqCst) + 1 == tasks_total
                        && let Some(all_homed) = all_homed.take()
                    {
                        all_homed.send(()).ok();
                    }
                    let Ok(together) = opened.await else {
                        return;
                    };
                    arrived.fetch_add(1, Ordering::SeqCst);
                    let started = Instant::now();
                    while arrived.load(Ordering::SeqCst) < together {
                        if gave_up.load(Ordering::SeqCst) || started.elapsed() >= STALL {
                            gave_up.store(true, Ordering::SeqCst);
                            return;
                        }
                        std::thread::yield_now();
                    }
                    met.fetch_add(1, Ordering::SeqCst);
                });
                (gate, home, task)
            })
            .collect();
        parked_all.await.ok();
        std::thread::spawn(move || {
            for door in doors {
                door.send(()).ok();
            }
        });
        homed_all.await.ok();
        nanocode_executor::sleep(SPREAD_SETTLE).await;
        let here = std::thread::current().id();
        let (near, far): (Vec<_>, Vec<_>) = tasks
            .into_iter()
            .partition(|(_, home, _)| home.take() == Some(here));
        let count = u64::try_from(near.len()).expect("a task count fits in 64 bits");
        spawned_together.store(count, Ordering::SeqCst);
        let mut woken = Vec::with_capacity(near.len());
        for (gate, _, task) in near {
            gate.send(count).ok();
            woken.push(task);
        }
        for task in woken {
            task.await.expect("a spread task ends");
        }
        for (gate, _, task) in far {
            drop(gate);
            task.await.expect("a spread task ends");
        }
    });
    let spawned = runtime.block_on(nanocode_executor::timeout(STALL * 2, spawner));
    drop(runtime);
    if spawned.is_err() {
        return Err(format!(
            "the spread spawner did not finish within {:?}: queued work did not wake an idle worker",
            STALL * 2
        ));
    }
    let (met, together) = (met.load(Ordering::SeqCst), together.load(Ordering::SeqCst));
    if met == together {
        Ok(())
    } else {
        Err(format!(
            "only {met} of {together} tasks woken together on one of {} workers ran at once within {STALL:?}: a worker that took queued work did not wake the next idle worker",
            plan.workers
        ))
    }
}

pub fn sleepers_of(rng: &mut Rng) -> Option<Sleepers> {
    if !rng.chance(SLEEPERS_PPM) {
        return None;
    }
    let mut naps = Vec::new();
    for _ in 0..rng.range(SLEEPERS_MIN, SLEEPERS_MAX) {
        let mut thread = Vec::new();
        for _ in 0..rng.range(NAPS_MIN, NAPS_MAX) {
            thread.push(rng.range(NAP_US_MIN, NAP_US_MAX));
        }
        naps.push(thread);
    }
    let rounds = rng.range(ROUNDS_MIN, ROUNDS_MAX);
    Some(Sleepers { naps, rounds })
}

impl Sleepers {
    pub fn describe(&self) -> String {
        let naps: Vec<String> = self
            .naps
            .iter()
            .map(|naps| naps.len().to_string())
            .collect();
        format!("sleepers=[{}] rounds={}", naps.join(","), self.rounds)
    }

    fn total(&self) -> u64 {
        self.naps
            .iter()
            .map(|naps| u64::try_from(naps.len()).expect("a nap count fits in 64 bits"))
            .sum()
    }
}

pub fn busy_of(rng: &mut Rng) -> Option<Busy> {
    rng.chance(BUSY_PPM).then(|| Busy {
        yields: rng.chance(BUSY_YIELDS_PPM),
        timer: rng.chance(BUSY_TIMER_PPM),
    })
}

pub fn threads_of(rng: &mut Rng) -> Option<Threads> {
    rng.chance(THREADS_PPM).then(|| Threads {
        messages: rng.range(MESSAGES_MIN, MESSAGES_MAX),
        pause_us: PAUSES_US[rng.pick(PAUSES_US.len())],
        receiver_multi: rng.chance(MULTI_PPM),
        spinner_multi: rng.chance(MULTI_PPM),
    })
}

impl Busy {
    pub fn describe(self) -> String {
        format!(
            "busy={}{}",
            if self.timer { "timer" } else { "io" },
            if self.yields { "+yields" } else { "" }
        )
    }
}

impl Threads {
    pub fn describe(self) -> String {
        format!(
            "threads=m{}p{}{}{}",
            self.messages,
            self.pause_us,
            if self.receiver_multi { "R" } else { "r" },
            if self.spinner_multi { "S" } else { "s" }
        )
    }
}

struct Bell {
    rung: AtomicBool,
    waker: AtomicWaker,
}

impl Bell {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            rung: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        })
    }

    fn ring(&self) {
        self.rung.store(true, Ordering::SeqCst);
        self.waker.wake();
    }

    fn wait(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(|context| {
            if self.rung.swap(false, Ordering::SeqCst) {
                return Poll::Ready(());
            }
            self.waker.register(context.waker());
            if self.rung.swap(false, Ordering::SeqCst) {
                return Poll::Ready(());
            }
            Poll::Pending
        })
    }
}

pub async fn busy(plan: Busy) -> Result<(), String> {
    let delivered = Arc::new(AtomicBool::new(false));
    let event = {
        let delivered = Arc::clone(&delivered);
        if plan.timer {
            nanocode_executor::spawn(async move {
                nanocode_executor::sleep(Duration::from_micros(1)).await;
                delivered.store(true, Ordering::SeqCst);
            })
        } else {
            let (reader, mut writer) =
                std::os::unix::net::UnixStream::pair().expect("a socket pair opens");
            writer
                .write_all(&[1])
                .expect("one byte fits an empty socket");
            let reader = UnixStream::from_std(reader).expect("a socket registers");
            nanocode_executor::spawn(async move {
                reader.readable().await.expect("a socket pair reads");
                delivered.store(true, Ordering::SeqCst);
                drop(writer);
            })
        }
    };
    let ping = Bell::new();
    let pong = Bell::new();
    let stop = Arc::new(AtomicBool::new(false));
    let pinger = {
        let (ping, pong, stop) = (Arc::clone(&ping), Arc::clone(&pong), Arc::clone(&stop));
        nanocode_executor::spawn(async move {
            loop {
                ping.wait().await;
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                pong.ring();
            }
        })
    };
    let mut seen = false;
    let started = Instant::now();
    let mut rounds = 0_u64;
    while rounds < BUSY_ROUNDS || started.elapsed() < BUSY_PATIENCE {
        if delivered.load(Ordering::SeqCst) {
            seen = true;
            break;
        }
        rounds += 1;
        ping.ring();
        pong.wait().await;
        if plan.yields {
            yield_now().await;
        }
    }
    stop.store(true, Ordering::SeqCst);
    ping.ring();
    pinger.await.expect("the pinger ends");
    event.await.expect("the event task ends");
    if seen {
        Ok(())
    } else {
        Err(format!(
            "a ready {} was not delivered within {rounds} rounds ({BUSY_PATIENCE:?}) of ping-pong between block_on and a task: the reactor did not turn",
            if plan.timer { "timer" } else { "socket" }
        ))
    }
}

fn runtime(multi: bool) -> Runtime {
    if multi {
        Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("a multi-thread runtime builds")
    } else {
        Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds")
    }
}

async fn receive(
    inbox: Arc<Bell>,
    messages: u64,
    stop: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    sender: Arc<Slot<Thread>>,
) {
    for _ in 0..messages {
        inbox.wait().await;
        if stop.load(Ordering::SeqCst) {
            break;
        }
        progress.fetch_add(1, Ordering::SeqCst);
        if let Some(thread) = sender.take() {
            thread.unpark();
            sender.put(thread);
        }
    }
}

fn nudge(mut doorbell: &std::os::unix::net::UnixStream) {
    match doorbell.write(&[1]) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
        Err(error) => panic!("the doorbell socket writes: {error}"),
    }
}

struct Halt {
    inbox: Arc<Bell>,
    stop: Arc<AtomicBool>,
    spinning: Arc<AtomicBool>,
}

impl Drop for Halt {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.spinning.store(false, Ordering::SeqCst);
        self.inbox.ring();
    }
}

pub struct Threaded {
    pub received: u64,
    pub stalled: Option<String>,
}

pub fn threads(plan: Threads) -> Threaded {
    sim::pause_before_drive(Duration::from_micros(plan.pause_us));
    let inbox = Bell::new();
    let stop = Arc::new(AtomicBool::new(false));
    let spinning = Arc::new(AtomicBool::new(true));
    let progress = Arc::new(AtomicU64::new(0));
    let sender_thread = Arc::new(Slot::new(None));
    let mut stalled = None;
    std::thread::scope(|scope| {
        let _halt = Halt {
            inbox: Arc::clone(&inbox),
            stop: Arc::clone(&stop),
            spinning: Arc::clone(&spinning),
        };
        let spinner = {
            let spinning = Arc::clone(&spinning);
            scope.spawn(move || {
                let runtime = runtime(plan.spinner_multi);
                runtime.block_on(async move {
                    let spin = nanocode_executor::spawn(async move {
                        while spinning.load(Ordering::SeqCst) {
                            yield_now().await;
                        }
                    });
                    spin.await.expect("the spinner ends");
                });
            })
        };
        let receiver = {
            let (inbox, stop, progress, sender_thread) = (
                Arc::clone(&inbox),
                Arc::clone(&stop),
                Arc::clone(&progress),
                Arc::clone(&sender_thread),
            );
            scope.spawn(move || {
                let runtime = runtime(plan.receiver_multi);
                let work = receive(inbox, plan.messages, stop, progress, sender_thread);
                if plan.receiver_multi {
                    let task = runtime.spawn(work);
                    runtime.block_on(task).expect("the receiver ends");
                } else {
                    runtime.block_on(work);
                }
            })
        };
        let sender = {
            let (inbox, stop, progress) =
                (Arc::clone(&inbox), Arc::clone(&stop), Arc::clone(&progress));
            let sender_thread = Arc::clone(&sender_thread);
            scope.spawn(move || {
                sender_thread.put(std::thread::current());
                for sent in 1..=plan.messages {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    inbox.ring();
                    while progress.load(Ordering::SeqCst) < sent && !stop.load(Ordering::SeqCst) {
                        std::thread::park_timeout(ACK_WAIT);
                    }
                }
            })
        };
        let mut seen = 0;
        let mut since = Instant::now();
        while !receiver.is_finished() {
            std::thread::sleep(WATCH);
            let now = progress.load(Ordering::SeqCst);
            if now != seen {
                seen = now;
                since = Instant::now();
            } else if since.elapsed() >= STALL {
                if stalled.is_none() {
                    stalled = Some(format!(
                        "the receiving runtime stalled for {STALL:?} after {now} of {} messages: a wake was lost",
                        plan.messages
                    ));
                    stop.store(true, Ordering::SeqCst);
                    inbox.ring();
                }
                sim::rescue();
                since = Instant::now();
            }
        }
        stop.store(true, Ordering::SeqCst);
        sender.thread().unpark();
        sender.join().expect("the sender ends");
        receiver.join().expect("the receiver ends");
        spinning.store(false, Ordering::SeqCst);
        let mut since = Instant::now();
        while !spinner.is_finished() {
            std::thread::sleep(WATCH);
            if since.elapsed() >= STALL {
                if stalled.is_none() {
                    stalled = Some(format!(
                        "the spinning runtime did not shut down within {STALL:?}: a wake was lost"
                    ));
                }
                sim::rescue();
                since = Instant::now();
            }
        }
        spinner.join().expect("the spinner ends");
    });
    sim::pause_before_drive(Duration::ZERO);
    Threaded {
        received: progress.load(Ordering::SeqCst),
        stalled,
    }
}

const PARK_ON_DELAY: Duration = Duration::from_millis(5);
const PARK_ON_DEADLINE: Duration = Duration::from_millis(500);

pub fn park_on_wakes() -> Result<(), String> {
    let (sender, receiver) = nanocode_sync::oneshot::channel::<u64>();
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(PARK_ON_DELAY);
        let _ = sender.send(42);
    });
    let result = runtime(true).block_on(receiver);
    let elapsed = started.elapsed();
    match result {
        Ok(42) if elapsed < PARK_ON_DEADLINE => Ok(()),
        Ok(42) => Err(format!(
            "park_on woke on a non-I/O send after {elapsed:?} (expected under {PARK_ON_DEADLINE:?}): Parked::wake_by_ref did not interrupt the reactor"
        )),
        Ok(other) => Err(format!("park_on received {other} instead of 42")),
        Err(_) => Err("park_on's oneshot sender was dropped without sending".into()),
    }
}

const PARK_ON_SETTLE: Duration = Duration::from_millis(10);

pub fn park_on_driver_handoff() -> Result<(), String> {
    let rt = runtime(true);
    std::thread::sleep(PARK_ON_SETTLE);
    let (sender, receiver) = nanocode_sync::oneshot::channel::<u64>();
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(PARK_ON_DELAY);
        let _ = sender.send(42);
    });
    let result = rt.block_on(receiver);
    let elapsed = started.elapsed();
    match result {
        Ok(42) if elapsed < PARK_ON_DEADLINE => Ok(()),
        Ok(42) => Err(format!(
            "park_on driver handoff woke after {elapsed:?} (expected under {PARK_ON_DEADLINE:?}): park_on was not woken when the concurrent driver released"
        )),
        Ok(other) => Err(format!("park_on received {other} instead of 42")),
        Err(_) => Err("park_on's oneshot sender was dropped without sending".into()),
    }
}

pub struct Slept {
    pub naps: u64,
    pub stalled: Option<String>,
}

/// Wakes every reactor shard and turns each idle one once, so a driver released to no waiting
/// thread is handed on. It never parks, so a watcher can call it from its own thread.
fn kick() {
    sim::rescue();
}

/// Watches one executor seed from its own thread. A seed that runs past GUARD_STALL has a
/// runtime parked for the reactor's driver that nobody will wake (a mutation such as
/// stale_waiters lost its wakeup outside a watched phase). Once a STALL from then on, the guard
/// kicks every reactor shard until the seed finishes; the seed then fails instead of hanging its
/// run.
pub struct Guard {
    done: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<Option<String>>>,
}

impl Guard {
    pub fn start() -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let started = Instant::now();
                let mut kicks = 0_u64;
                let mut kicked: Option<Instant> = None;
                while !done.load(Ordering::SeqCst) {
                    std::thread::sleep(WATCH * 10);
                    if started.elapsed() < GUARD_STALL
                        || kicked.is_some_and(|at| at.elapsed() < STALL)
                    {
                        continue;
                    }
                    kicks += 1;
                    kicked = Some(Instant::now());
                    kick();
                }
                (kicks > 0).then(|| {
                    format!(
                        "the seed ran past {GUARD_STALL:?} and took {kicks} driver kicks to finish: a runtime parked for the reactor's driver was never woken"
                    )
                })
            })
        };
        Self {
            done,
            watcher: Some(watcher),
        }
    }

    pub fn finish(mut self) -> Option<String> {
        self.done.store(true, Ordering::SeqCst);
        self.watcher
            .take()
            .and_then(|watcher| watcher.join().ok())
            .flatten()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
    }
}

pub fn sleepers(plan: &Sleepers) -> Slept {
    let progress = Arc::new(AtomicU64::new(0));
    let arrived = Arc::new(AtomicU64::new(0));
    let gave_up = Arc::new(AtomicBool::new(false));
    let total = plan.total();
    let threads = u64::try_from(plan.naps.len()).expect("a thread count fits in 64 bits");
    let rounds = plan.rounds;
    let mut stalled = None;
    std::thread::scope(|scope| {
        let sleepers: Vec<_> = plan
            .naps
            .iter()
            .map(|naps| {
                let progress = Arc::clone(&progress);
                let arrived = Arc::clone(&arrived);
                let gave_up = Arc::clone(&gave_up);
                scope.spawn(move || {
                    let count = u64::try_from(naps.len()).expect("a nap count fits in 64 bits");
                    for round in 0..rounds {
                        if gave_up.load(Ordering::SeqCst) {
                            return;
                        }
                        let start =
                            usize::try_from(count * round / rounds).expect("a nap index fits");
                        let end = usize::try_from(count * (round + 1) / rounds)
                            .expect("a nap index fits");
                        block_on_io(async {
                            for nap in &naps[start..end] {
                                nanocode_executor::sleep(Duration::from_micros(*nap)).await;
                                progress.fetch_add(1, Ordering::SeqCst);
                            }
                        });
                        arrived.fetch_add(1, Ordering::SeqCst);
                        while arrived.load(Ordering::SeqCst) < threads * (round + 1)
                            && !gave_up.load(Ordering::SeqCst)
                        {
                            std::thread::yield_now();
                        }
                    }
                })
            })
            .collect();
        let mut seen = (0, 0);
        let mut since = Instant::now();
        while sleepers.iter().any(|sleeper| !sleeper.is_finished()) {
            std::thread::sleep(WATCH);
            let now = (
                progress.load(Ordering::SeqCst),
                arrived.load(Ordering::SeqCst),
            );
            if now != seen {
                seen = now;
                since = Instant::now();
            } else if since.elapsed() >= STALL {
                if stalled.is_none() {
                    stalled = Some(format!(
                        "{} sleeping runtimes stalled for {STALL:?} after {} of {total} naps and {} of {} round ends: the reactor's driver was released to no waiting thread",
                        plan.naps.len(),
                        now.0,
                        now.1,
                        threads * rounds
                    ));
                    gave_up.store(true, Ordering::SeqCst);
                }
                kick();
                since = Instant::now();
            }
        }
        for sleeper in sleepers {
            sleeper.join().expect("a sleeper ends");
        }
    });
    Slept {
        naps: progress.load(Ordering::SeqCst),
        stalled,
    }
}
