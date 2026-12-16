use std::{
    cell::{Cell, RefCell},
    fmt,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering, fence},
    },
    task::{Context, Poll, Wake, Waker},
    thread::Thread,
    time::{Duration, Instant},
};

use nanocode_sys::{
    SwapOption,
    queue::Consumer,
    steal::{Owner, Ring},
};

use crate::{
    blocking::{self, KEEP_ALIVE, MAX_BLOCKING_THREADS, Pool},
    coop::Budget,
    queue::Shared as Queue,
    reactor::{self, Reactor},
    sim::{self, Mutation},
    task::{JoinHandle, Runnable, Task},
};

const WORKER_THREAD: &str = "nanocode-worker";
const EVENT_INTERVAL: u32 = 61;
const LOCAL_CAPACITY: usize = 256;
const LIFO_POLLS: u8 = 3;

const RUNNING: u8 = 0;
const PARKED: u8 = 1;
const DRIVING: u8 = 2;
const ABSENT: u8 = 3;
const SEARCHING: u8 = 4;

const NO_RUNTIME: &str =
    "there is no reactor running, must be called from the context of a nanocode runtime";
const NESTED: &str = "Cannot start a runtime from within a runtime. This happens because a function (like `block_on`) attempted to block the current thread while the thread is being used to drive asynchronous tasks.";

struct Slot {
    state: AtomicU8,
    thread: SwapOption<Thread>,
    reactor: &'static Reactor,
    inbox: Queue<Arc<dyn Runnable>>,
    blocked: AtomicBool,
}

impl Slot {
    fn new(state: u8, reactor: &'static Reactor) -> Self {
        Self {
            state: AtomicU8::new(state),
            thread: SwapOption::new(None),
            reactor,
            inbox: Queue::new(),
            blocked: AtomicBool::new(false),
        }
    }

    fn rouse(&self) {
        fence(Ordering::SeqCst);
        if sim::mutated(Mutation::Unroused) {
            return;
        }
        match self.state.load(Ordering::SeqCst) {
            PARKED => self.unpark(),
            DRIVING => self.reactor.wake(),
            _ => {}
        }
    }

    fn unpark(&self) {
        if let Some(thread) = self.thread.load_full() {
            thread.unpark();
        }
    }

    fn is_idle(&self) -> bool {
        matches!(self.state.load(Ordering::SeqCst), PARKED | DRIVING)
    }

    fn claim(&self, from: u8) -> bool {
        self.state.load(Ordering::SeqCst) == from
            && self
                .state
                .compare_exchange(from, SEARCHING, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    CurrentThread,
    MultiThread,
}

pub(crate) struct Shared {
    queue: Queue<Arc<dyn Runnable>>,
    locals: Box<[Ring<Arc<dyn Runnable>>]>,
    slots: Box<[Slot]>,
    kind: Kind,
    shutdown: AtomicBool,
    owned: Queue<Weak<dyn Runnable>>,
    registered: AtomicUsize,
    live: AtomicUsize,
    running: AtomicUsize,
    idle: AtomicUsize,
    placed: AtomicUsize,
    searching: AtomicBool,
    waiter: SwapOption<Thread>,
    blocking: Arc<Pool>,
    drives: bool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.drives {
            for slot in &self.slots {
                reactor::give_back(slot.reactor);
            }
        }
    }
}

impl Shared {
    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    pub(crate) fn finished(&self) {
        self.live.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn schedule(&self, task: Arc<dyn Runnable>) {
        if self.is_shutdown() {
            task.cancel();
            return;
        }
        let Some(task) = self.home(task) else {
            return;
        };
        let notify = match self.local(task, !DEFERRING.with(Cell::get)) {
            Ok(notify) => {
                if notify {
                    fence(Ordering::SeqCst);
                }
                notify
            }
            Err(task) => {
                self.queue.push(task);
                true
            }
        };
        if notify {
            self.notify();
        }
    }

    pub(crate) fn reschedule(&self, task: Arc<dyn Runnable>) {
        let _deferring = Deferring::enter();
        self.schedule(task);
    }

    fn address(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn here(&self) -> Option<usize> {
        WORKER.with(|worker| {
            worker
                .borrow()
                .as_ref()
                .filter(|worker| worker.shared == self.address())
                .map(|worker| worker.index)
        })
    }

    fn place(&self, task: &dyn Runnable) {
        if self.locals.is_empty() {
            return;
        }
        let next = self.placed.fetch_add(1, Ordering::Relaxed);
        task.settle(next % self.slots.len());
    }

    fn home(&self, task: Arc<dyn Runnable>) -> Option<Arc<dyn Runnable>> {
        let Some(slot) = task
            .home()
            .filter(|home| self.here() != Some(*home))
            .and_then(|home| self.slots.get(home))
        else {
            return Some(task);
        };
        slot.inbox.push(task);
        if slot.blocked.load(Ordering::SeqCst) {
            self.notify();
        } else {
            slot.rouse();
        }
        None
    }

    fn local(&self, task: Arc<dyn Runnable>, lifo: bool) -> Result<bool, Arc<dyn Runnable>> {
        WORKER.with(|worker| {
            let mut worker = worker.borrow_mut();
            let Some(worker) = worker
                .as_mut()
                .filter(|worker| worker.shared == self.address())
            else {
                return Err(task);
            };
            let task = if lifo {
                match worker.lifo.replace(task) {
                    Some(previous) => previous,
                    None => return Ok(false),
                }
            } else {
                task
            };
            self.locals[worker.index]
                .push(&mut worker.owner, task)
                .map(|()| true)
        })
    }

    fn has_work(&self) -> bool {
        fence(Ordering::SeqCst);
        self.queue.len() > 0
            || self.locals.iter().any(|ring| !ring.is_empty())
            || self
                .slots
                .iter()
                .any(|slot| slot.blocked.load(Ordering::SeqCst) && slot.inbox.len() > 0)
    }

    fn notify(&self) {
        loop {
            if self.searching.load(Ordering::SeqCst) || self.idle.load(Ordering::SeqCst) == 0 {
                return;
            }
            if self
                .searching
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            if let Some(slot) = self.slots.iter().find(|slot| slot.claim(PARKED)) {
                slot.unpark();
                return;
            }
            if let Some(slot) = self.slots.iter().find(|slot| slot.claim(DRIVING)) {
                if sim::mutated(Mutation::StrayWake) {
                    if let Ok(reactor) = reactor::home() {
                        reactor.wake();
                    }
                } else {
                    slot.reactor.wake();
                }
                return;
            }
            self.searching.store(false, Ordering::SeqCst);
            if !self.slots.iter().any(Slot::is_idle) {
                return;
            }
        }
    }

    fn release(&self, searching: &mut bool, chain: bool) {
        if !std::mem::take(searching) {
            return;
        }
        self.searching.store(false, Ordering::SeqCst);
        if chain && self.has_work() {
            self.notify();
        }
    }

    fn settle(&self, searching: &mut bool) {
        self.release(searching, false);
        if !sim::mutated(Mutation::UnchainedSearch) && self.has_work() {
            self.notify();
        }
    }

    fn rest(&self, slot: &Slot, state: u8) {
        slot.state.store(state, Ordering::SeqCst);
        self.idle.fetch_add(1, Ordering::SeqCst);
    }

    fn resume(&self, slot: &Slot) -> bool {
        let searching = slot.state.swap(RUNNING, Ordering::SeqCst) == SEARCHING;
        self.idle.fetch_sub(1, Ordering::SeqCst);
        searching
    }

    fn notify_all(&self) {
        for slot in &self.slots {
            slot.unpark();
            slot.reactor.wake();
        }
    }

    fn register(&self, task: Weak<dyn Runnable>) {
        self.live.fetch_add(1, Ordering::AcqRel);
        self.owned.push(task);
        let registered = self.registered.fetch_add(1, Ordering::AcqRel) + 1;
        if registered > 2 * self.live.load(Ordering::Acquire) + self.slots.len() {
            self.compact();
        }
    }

    fn compact(&self) {
        let Some(mut consumer) = self.owned.hold() else {
            return;
        };
        let mut kept = Vec::new();
        while let Some(task) = self.owned.pop_held(&mut consumer) {
            if task.upgrade().is_some_and(|task| !task.done()) {
                kept.push(task);
            }
        }
        self.registered.store(kept.len(), Ordering::Release);
        for task in kept {
            self.owned.push(task);
        }
        self.owned.give_back(consumer);
    }

    fn cancel_all(&self) {
        for task in self.owned.drain() {
            if let Some(task) = task.upgrade() {
                task.cancel();
            }
        }
        for task in self.queue.try_drain() {
            task.cancel();
        }
        for ring in &self.locals {
            while let Some(task) = ring.steal() {
                task.cancel();
            }
        }
        for slot in &self.slots {
            for task in slot.inbox.try_drain() {
                task.cancel();
            }
        }
    }

    fn pop_global(&self, held: Option<&mut Consumer>) -> Option<Arc<dyn Runnable>> {
        match held {
            Some(consumer) => self.queue.pop_held(consumer),
            None => self.queue.pop(),
        }
    }

    fn pop_local(&self) -> Option<Arc<dyn Runnable>> {
        WORKER.with(|worker| {
            let mut worker = worker.borrow_mut();
            let worker = worker
                .as_mut()
                .filter(|worker| worker.shared == self.address())?;
            let ring = &self.locals[worker.index];
            if let Some(task) = worker.lifo.take() {
                if worker.streak < LIFO_POLLS {
                    worker.streak += 1;
                    return Some(task);
                }
                if let Err(task) = ring.push(&mut worker.owner, task) {
                    self.queue.push(task);
                }
            }
            worker.streak = 0;
            ring.pop(&mut worker.owner)
        })
    }

    fn steal(&self, searching: &mut bool) -> Option<Arc<dyn Runnable>> {
        if self.locals.len() < 2 {
            return None;
        }
        if !*searching {
            if self
                .searching
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return None;
            }
            *searching = true;
        }
        let index = self.here()?;
        let count = self.locals.len();
        let victims = || (1..count).map(|offset| (index + offset) % count);
        victims()
            .find_map(|victim| self.locals[victim].steal())
            .or_else(|| {
                victims().find_map(|victim| {
                    self.slots
                        .get(victim)
                        .filter(|slot| slot.blocked.load(Ordering::SeqCst))
                        .and_then(|slot| slot.inbox.try_pop())
                })
            })
    }

    fn flush(&self) {
        WORKER.with(|worker| {
            let mut worker = worker.borrow_mut();
            let Some(worker) = worker
                .as_mut()
                .filter(|worker| worker.shared == self.address())
            else {
                return;
            };
            if let Some(task) = worker.lifo.take()
                && let Err(task) = self.locals[worker.index].push(&mut worker.owner, task)
            {
                self.queue.push(task);
            }
        });
    }

    fn pop_inbox(&self) -> Option<Arc<dyn Runnable>> {
        self.here()
            .and_then(|index| self.slots.get(index))
            .and_then(|slot| slot.inbox.try_pop())
    }

    fn next(
        &self,
        mut held: Option<&mut Consumer>,
        ticks: u32,
        searching: &mut bool,
    ) -> Option<Arc<dyn Runnable>> {
        if self.locals.is_empty() {
            return self.pop_global(held);
        }
        if ticks == 0
            && let Some(task) = self
                .pop_inbox()
                .or_else(|| self.pop_global(held.as_deref_mut()))
        {
            return Some(task);
        }
        self.pop_local()
            .or_else(|| self.pop_inbox())
            .or_else(|| self.pop_global(held))
            .or_else(|| self.steal(searching))
    }

    fn worker_exited(&self) {
        if self.running.fetch_sub(1, Ordering::SeqCst) == 1
            && let Some(waiter) = self.waiter.load_full()
        {
            waiter.unpark();
        }
    }

    fn run_queue(
        &self,
        reactor: &Reactor,
        mut held: Option<&mut Consumer>,
        ticks: &mut u32,
        searching: &mut bool,
    ) -> bool {
        let mut ran = false;
        if sim::mutated(Mutation::UncountedPolls) {
            *ticks = 0;
        }
        while *ticks < EVENT_INTERVAL {
            if self.is_shutdown() {
                return true;
            }
            let Some(task) = self.next(held.as_deref_mut(), *ticks, searching) else {
                if DEFERRED.with(|deferred| !deferred.borrow().is_empty()) {
                    *ticks = 0;
                    reactor.try_turn(Some(Duration::ZERO), || false, || {});
                }
                return wake_deferred() || ran;
            };
            self.release(searching, !sim::mutated(Mutation::UnchainedSearch));
            if task.home().is_none()
                && let Some(index) = self.here()
            {
                task.settle(index);
            }
            task.run();
            ran = true;
            *ticks += 1;
        }
        *ticks = 0;
        reactor.try_turn(Some(Duration::ZERO), || false, || {});
        wake_deferred();
        true
    }

    fn idle(&self, slot: &Slot, main: Option<&AtomicBool>, searching: &mut bool) {
        let pending = || {
            self.queue.len() > 0
                || slot.inbox.len() > 0
                || self.is_shutdown()
                || main.is_some_and(|main| main.load(Ordering::SeqCst))
        };
        if !self.drives {
            self.rest(slot, PARKED);
            self.settle(searching);
            if !pending() {
                std::thread::park();
            }
            *searching = self.resume(slot);
            return;
        }
        self.rest(slot, DRIVING);
        self.settle(searching);
        if pending() {
            *searching = self.resume(slot);
            return;
        }
        sim::pause();
        let woken = || {
            let _ =
                slot.state
                    .compare_exchange(DRIVING, RUNNING, Ordering::SeqCst, Ordering::SeqCst);
        };
        let ready = || !sim::mutated(Mutation::UncheckedDrive) && pending();
        if !slot.reactor.try_turn(None, ready, woken)
            && slot
                .state
                .compare_exchange(DRIVING, PARKED, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            && !pending()
        {
            slot.reactor.park_for_driver(pending);
        }
        *searching = self.resume(slot);
    }

    fn work(self: &Arc<Self>, index: usize, mut held: Option<Box<Consumer>>) {
        let slot = &self.slots[index];
        let handle = Handle(self.clone());
        let _context = handle.enter();
        let _driving = Driving::enter(slot.reactor, self.drives);
        let mut ticks = 0;
        let mut searching = false;
        WORKER.with(|worker| {
            *worker.borrow_mut() =
                self.locals
                    .get(index)
                    .and_then(Ring::owner)
                    .map(|owner| Worker {
                        shared: self.address(),
                        index,
                        owner,
                        lifo: None,
                        streak: 0,
                    });
        });
        loop {
            if self.is_shutdown() {
                break;
            }
            if !self.run_queue(
                slot.reactor,
                held.as_deref_mut(),
                &mut ticks,
                &mut searching,
            ) {
                self.idle(slot, None, &mut searching);
            }
        }
        self.release(&mut searching, false);
        if let Some(task) = WORKER
            .with(|worker| worker.borrow_mut().take())
            .and_then(|worker| worker.lifo)
        {
            self.queue.push(task);
        }
        slot.state.store(ABSENT, Ordering::SeqCst);
        if let Some(consumer) = held {
            self.queue.give_back(consumer);
        }
        self.worker_exited();
    }
}

thread_local! {
    static CONTEXT: RefCell<Option<Handle>> = const { RefCell::new(None) };
    static BLOCKING_THREAD: Cell<bool> = const { Cell::new(false) };
    static DEFERRED: RefCell<Vec<Waker>> = const { RefCell::new(Vec::new()) };
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    static DEFERRING: Cell<bool> = const { Cell::new(false) };
}

struct Worker {
    shared: usize,
    index: usize,
    owner: Owner,
    lifo: Option<Arc<dyn Runnable>>,
    streak: u8,
}

struct Deferring(bool);

impl Deferring {
    fn enter() -> Self {
        Self(DEFERRING.with(|deferring| deferring.replace(true)))
    }
}

impl Drop for Deferring {
    fn drop(&mut self) {
        DEFERRING.with(|deferring| deferring.set(self.0));
    }
}

pub(crate) fn defer(waker: &Waker) -> bool {
    if !BLOCKING_THREAD.with(Cell::get) {
        return false;
    }
    DEFERRED.with(|deferred| deferred.borrow_mut().push(waker.clone()));
    true
}

fn wake_deferred() -> bool {
    let woken = DEFERRED.with(|deferred| std::mem::take(&mut *deferred.borrow_mut()));
    let any = !woken.is_empty();
    let _deferring = Deferring::enter();
    for waker in woken.into_iter().rev() {
        waker.wake();
    }
    any
}

struct Drives {
    reactor: &'static Reactor,
    _home: reactor::Home,
}

impl Drives {
    fn enter(reactor: &'static Reactor) -> Self {
        reactor.enter_driver();
        Self {
            reactor,
            _home: reactor::Home::enter(reactor),
        }
    }
}

impl Drop for Drives {
    fn drop(&mut self) {
        self.reactor.exit_driver();
    }
}

struct Driving {
    _drives: Option<Drives>,
    was: bool,
}

impl Driving {
    fn enter(reactor: &'static Reactor, drives: bool) -> Self {
        Self {
            _drives: drives.then(|| Drives::enter(reactor)),
            was: BLOCKING_THREAD.with(|blocking| blocking.replace(true)),
        }
    }
}

impl Drop for Driving {
    fn drop(&mut self) {
        BLOCKING_THREAD.with(|blocking| blocking.set(self.was));
    }
}

#[derive(Debug)]
pub struct TryCurrentError;

impl fmt::Display for TryCurrentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(NO_RUNTIME)
    }
}

impl std::error::Error for TryCurrentError {}

#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl fmt::Debug for Handle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Handle")
    }
}

pub struct EnterGuard<'a> {
    previous: Option<Handle>,
    _handle: std::marker::PhantomData<&'a Handle>,
}

impl Drop for EnterGuard<'_> {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CONTEXT.with(|context| *context.borrow_mut() = previous);
    }
}

impl Handle {
    pub fn current() -> Self {
        Self::try_current().unwrap_or_else(|_| panic!("{NO_RUNTIME}"))
    }

    pub fn try_current() -> Result<Self, TryCurrentError> {
        CONTEXT
            .with(|context| context.borrow().clone())
            .ok_or(TryCurrentError)
    }

    pub fn enter(&self) -> EnterGuard<'_> {
        let previous = CONTEXT.with(|context| context.borrow_mut().replace(self.clone()));
        EnterGuard {
            previous,
            _handle: std::marker::PhantomData,
        }
    }

    #[track_caller]
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let task = Task::new(self.0.clone(), future);
        let runnable: Arc<dyn Runnable> = task.clone();
        self.0.register(Arc::downgrade(&runnable));
        self.0.place(runnable.as_ref());
        self.0.schedule(runnable);
        JoinHandle::new(task.clone(), task)
    }

    #[track_caller]
    pub fn spawn_blocking<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        blocking::spawn(Some(self), &self.0.blocking, work)
    }

    #[inline]
    #[track_caller]
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        let future: Pin<&mut dyn Future<Output = F::Output>> = std::pin::pin!(future);
        self.block_on_pinned(future)
    }

    #[track_caller]
    fn block_on_pinned<T>(&self, future: Pin<&mut dyn Future<Output = T>>) -> T {
        assert!(!BLOCKING_THREAD.with(Cell::get), "{NESTED}");
        let _context = self.enter();
        if self.0.kind == Kind::CurrentThread
            && let Some(consumer) = self.0.queue.hold()
        {
            return self.drive(future, consumer);
        }
        park_on(future)
    }

    fn drive<F: Future>(&self, future: F, consumer: Box<Consumer>) -> F::Output {
        let shared = &self.0;
        let slot = &shared.slots[0];
        slot.thread.store(Some(Arc::new(std::thread::current())));
        slot.state.store(RUNNING, Ordering::SeqCst);
        let main = Arc::new(Main {
            woken: AtomicBool::new(true),
            shared: Arc::downgrade(shared),
        });
        let waker = Waker::from(main.clone());
        let mut future = std::pin::pin!(future);
        let mut core = Core {
            shared,
            consumer: Some(consumer),
            searching: false,
        };
        let _driving = Driving::enter(slot.reactor, shared.drives);
        let mut ticks = 0;
        {
            loop {
                if main.woken.swap(false, Ordering::SeqCst) {
                    let _budget = Budget::enter();
                    if let Poll::Ready(output) =
                        future.as_mut().poll(&mut Context::from_waker(&waker))
                    {
                        return output;
                    }
                    ticks += 1;
                }
                if !shared.run_queue(
                    slot.reactor,
                    core.consumer.as_deref_mut(),
                    &mut ticks,
                    &mut core.searching,
                ) {
                    shared.idle(slot, Some(&main.woken), &mut core.searching);
                }
            }
        }
    }
}

struct Core<'a> {
    shared: &'a Shared,
    consumer: Option<Box<Consumer>>,
    searching: bool,
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        let slot = &self.shared.slots[0];
        slot.state.store(ABSENT, Ordering::SeqCst);
        slot.thread.store(None);
        if let Some(consumer) = self.consumer.take() {
            self.shared.queue.give_back(consumer);
        }
        self.shared.release(&mut self.searching, false);
        if self.shared.queue.len() > 0 {
            self.shared.notify();
        }
    }
}

struct Main {
    woken: AtomicBool,
    shared: Weak<Shared>,
}

impl Wake for Main {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::SeqCst);
        if let Some(shared) = self.shared.upgrade() {
            shared.notify();
        }
    }
}

struct Parked {
    thread: Thread,
    notified: AtomicBool,
    reactor: Option<&'static Reactor>,
}

impl Wake for Parked {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.notified.store(true, Ordering::Release);
        self.thread.unpark();
        if let Some(reactor) = self.reactor {
            reactor.wake();
        }
    }
}

fn park_on<F: Future>(future: F) -> F::Output {
    parked(reactor::home().ok(), future)
}

/// Drive a single future to completion synchronously while still polling the shared I/O reactor.
///
/// Unlike Handle::block_on, this may be called from inside an active runtime thread (for example
/// from a synchronous lazy-load callback on a native SQL/Postgres store) without deadlocking the
/// reactor when the current thread holds the driver slot.
pub fn block_on_io<F: Future>(future: F) -> F::Output {
    let reactor = if sim::mutated(Mutation::ForeignDrive) {
        reactor::shared()
    } else {
        reactor::home()
    };
    parked(reactor.ok(), future)
}

struct Blocked(Option<(Handle, usize)>);

impl Blocked {
    fn enter() -> Self {
        let Ok(handle) = Handle::try_current() else {
            return Self(None);
        };
        let Some(index) = handle.0.here() else {
            return Self(None);
        };
        if sim::mutated(Mutation::StrandsBlocked) {
            return Self(None);
        }
        let shared = &handle.0;
        shared.flush();
        shared.slots[index].blocked.store(true, Ordering::SeqCst);
        if shared.has_work() {
            shared.notify();
        }
        Self(Some((handle, index)))
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        if let Some((handle, index)) = &self.0 {
            handle.0.slots[*index]
                .blocked
                .store(false, Ordering::SeqCst);
        }
    }
}

fn parked<F: Future>(reactor: Option<&'static Reactor>, future: F) -> F::Output {
    let _drives = reactor.map(Drives::enter);
    let _blocked = Blocked::enter();
    let parked = Arc::new(Parked {
        thread: std::thread::current(),
        notified: AtomicBool::new(false),
        reactor,
    });
    let waker = Waker::from(parked.clone());
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        {
            let _budget = Budget::enter();
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
        }
        while !parked.notified.swap(false, Ordering::Acquire) {
            if let Some(reactor) = reactor {
                if reactor.try_turn(None, || parked.notified.load(Ordering::SeqCst), || {}) {
                    continue;
                }
                reactor.park_for_driver(|| parked.notified.load(Ordering::SeqCst));
            } else {
                std::thread::park();
            }
        }
    }
}

pub struct Builder {
    kind: Kind,
    workers: Option<usize>,
    name: Option<String>,
    max_blocking: usize,
    keep_alive: Duration,
    drives: bool,
}

impl Builder {
    #[must_use]
    pub const fn new_current_thread() -> Self {
        Self {
            kind: Kind::CurrentThread,
            workers: None,
            name: None,
            max_blocking: MAX_BLOCKING_THREADS,
            keep_alive: KEEP_ALIVE,
            drives: true,
        }
    }

    #[must_use]
    pub const fn new_multi_thread() -> Self {
        Self {
            kind: Kind::MultiThread,
            workers: None,
            name: None,
            max_blocking: MAX_BLOCKING_THREADS,
            keep_alive: KEEP_ALIVE,
            drives: true,
        }
    }

    pub fn worker_threads(&mut self, workers: usize) -> &mut Self {
        assert!(workers > 0, "Worker threads cannot be set to 0");
        self.workers = Some(workers);
        self
    }

    pub fn max_blocking_threads(&mut self, threads: usize) -> &mut Self {
        assert!(threads > 0, "Max blocking threads cannot be set to 0");
        self.max_blocking = threads;
        self
    }

    pub const fn thread_keep_alive(&mut self, keep_alive: Duration) -> &mut Self {
        self.keep_alive = keep_alive;
        self
    }

    pub fn thread_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    pub const fn drive_reactor(&mut self, drives: bool) -> &mut Self {
        self.drives = drives;
        self
    }

    pub const fn enable_all(&mut self) -> &mut Self {
        self
    }

    pub const fn enable_io(&mut self) -> &mut Self {
        self
    }

    pub const fn enable_time(&mut self) -> &mut Self {
        self
    }

    pub fn build(&mut self) -> io::Result<Runtime> {
        let workers = match self.kind {
            Kind::CurrentThread => 1,
            Kind::MultiThread => self.workers.unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
            }),
        };
        let initial = match self.kind {
            Kind::CurrentThread => ABSENT,
            Kind::MultiThread => RUNNING,
        };
        let mut reactors = Vec::with_capacity(workers);
        for _ in 0..workers {
            let reactor = if self.drives {
                reactor::lease()
            } else {
                reactor::shared()
            };
            match reactor {
                Ok(reactor) => reactors.push(reactor),
                Err(error) => {
                    if self.drives {
                        reactors.into_iter().for_each(reactor::give_back);
                    }
                    return Err(error);
                }
            }
        }
        let shared = Arc::new(Shared {
            queue: Queue::new(),
            locals: match self.kind {
                Kind::CurrentThread => Box::default(),
                Kind::MultiThread => (0..workers).map(|_| Ring::new(LOCAL_CAPACITY)).collect(),
            },
            slots: reactors
                .into_iter()
                .map(|reactor| Slot::new(initial, reactor))
                .collect(),
            kind: self.kind,
            shutdown: AtomicBool::new(false),
            owned: Queue::new(),
            registered: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            placed: AtomicUsize::new(0),
            searching: AtomicBool::new(false),
            waiter: SwapOption::new(None),
            blocking: Arc::new(Pool::new(
                self.max_blocking,
                self.keep_alive,
                self.name.clone(),
            )),
            drives: self.drives,
        });
        if self.kind == Kind::MultiThread {
            let name = self
                .name
                .clone()
                .unwrap_or_else(|| WORKER_THREAD.to_owned());
            for index in 0..workers {
                let held = if workers == 1 {
                    shared.queue.hold()
                } else {
                    None
                };
                let worker = shared.clone();
                shared.running.fetch_add(1, Ordering::SeqCst);
                let spawned = std::thread::Builder::new()
                    .name(name.clone())
                    .spawn(move || worker.work(index, held));
                match spawned {
                    Ok(handle) => shared.slots[index]
                        .thread
                        .store(Some(Arc::new(handle.thread().clone()))),
                    Err(error) => {
                        shared.running.fetch_sub(1, Ordering::SeqCst);
                        let runtime = Runtime {
                            handle: Handle(shared),
                            stopped: false,
                        };
                        runtime.shutdown(Some(Instant::now()));
                        return Err(error);
                    }
                }
            }
        }
        Ok(Runtime {
            handle: Handle(shared),
            stopped: false,
        })
    }
}

pub struct Runtime {
    handle: Handle,
    stopped: bool,
}

impl fmt::Debug for Runtime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Runtime")
    }
}

impl Runtime {
    pub fn new() -> io::Result<Self> {
        Builder::new_multi_thread().build()
    }

    #[must_use]
    pub const fn handle(&self) -> &Handle {
        &self.handle
    }

    pub fn enter(&self) -> EnterGuard<'_> {
        self.handle.enter()
    }

    #[track_caller]
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle.spawn(future)
    }

    #[track_caller]
    pub fn spawn_blocking<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.handle.spawn_blocking(work)
    }

    #[inline]
    #[track_caller]
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.handle.block_on(future)
    }

    pub fn shutdown_timeout(mut self, duration: Duration) {
        self.stopped = true;
        self.stop(Instant::now().checked_add(duration));
    }

    pub fn shutdown_background(mut self) {
        self.stopped = true;
        self.stop(Some(Instant::now()));
    }

    fn shutdown(mut self, deadline: Option<Instant>) {
        self.stopped = true;
        self.stop(deadline);
    }

    fn stop(&self, deadline: Option<Instant>) {
        let shared = &self.handle.0;
        shared.shutdown.store(true, Ordering::SeqCst);
        shared.waiter.store(Some(Arc::new(std::thread::current())));
        fence(Ordering::SeqCst);
        shared.notify_all();
        loop {
            if shared.running.load(Ordering::SeqCst) == 0 {
                break;
            }
            match deadline {
                None => std::thread::park(),
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    std::thread::park_timeout(deadline - now);
                }
            }
        }
        {
            let _context = self.handle.enter();
            shared.cancel_all();
        }
        shared.blocking.shutdown(deadline);
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            self.stop(None);
        }
    }
}

#[track_caller]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    Handle::current().spawn(future)
}

#[track_caller]
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    blocking::spawn_anywhere(work)
}
