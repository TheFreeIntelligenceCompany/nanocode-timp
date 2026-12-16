//! The engine's scheduler: virtual processes and helper tasks are futures in a slab,
//! polled by [`crate::Shell::step`] on the embedder's thread (D1050).
//!
//! Every task has its own `Waker`. Waking it (from the engine thread, or from a host
//! thread that finished an operation) puts the task id on a shared queue and, unless a
//! step is running and will see the queue anyway, wakes the embedder's waker. So only
//! tasks that were woken are polled, and the embedder parks while nothing can run.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

pub(crate) type LocalBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Control bits (ARCH.md "Control").
pub(crate) const CANCEL: u32 = 1;
pub(crate) const PAUSE: u32 = 2;

/// What crosses threads: the wake queue, the embedder's waker and the control word.
pub(crate) struct Shared {
    woken: Mutex<Vec<usize>>,
    outer: Mutex<Option<Waker>>,
    /// A step is running: it drains the queue before it returns, so a wake need not
    /// wake the embedder.
    in_step: AtomicBool,
    pub(crate) control: AtomicU32,
    /// Signals sent to the shell and not delivered yet (bit n = signal n, D1284).
    pub(crate) signals: std::sync::atomic::AtomicU64,
    pub(crate) exceeded: AtomicBool,
}

impl Shared {
    pub(crate) fn new() -> Shared {
        Shared {
            woken: Mutex::new(Vec::new()),
            outer: Mutex::new(None),
            in_step: AtomicBool::new(false),
            control: AtomicU32::new(0),
            signals: std::sync::atomic::AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
        }
    }

    pub(crate) fn set_waker(&self, waker: Waker) {
        *self.outer.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    pub(crate) fn wake_outer(&self) {
        let w = self.outer.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(w) = w {
            w.wake();
        }
    }

    /// Holds the wake queue and the embedder's waker across a fork: no host thread is
    /// inside either then, so the copy can use both.
    pub(crate) fn hold(&self) -> impl Sized + '_ {
        (
            self.woken.lock().unwrap_or_else(|e| e.into_inner()),
            self.outer.lock().unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn push(&self, id: usize) {
        self.woken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
        if !self.in_step.load(Ordering::SeqCst) {
            self.wake_outer();
        }
    }

    fn take(&self, into: &mut Vec<usize>) {
        into.append(&mut self.woken.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

struct TaskWaker {
    id: usize,
    shared: Arc<Shared>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.shared.push(self.id);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.shared.push(self.id);
    }
}

struct Slot {
    fut: Option<LocalBoxFuture<'static, ()>>,
    waker: Waker,
    queued: bool,
    /// Taken out for polling (the slot is not free).
    busy: bool,
    bytes: usize,
}

pub(crate) struct Sched {
    slots: RefCell<Vec<Option<Slot>>>,
    free: RefCell<Vec<usize>>,
    ready: RefCell<VecDeque<usize>>,
    pub(crate) shared: Arc<Shared>,
    budget: Cell<u32>,
    /// The commands and loop iterations run since the scheduler was made.
    spent: Cell<u64>,
    out_of_budget: Cell<bool>,
    /// Waits of the shell's own vproc that a signal ends (D1903).
    signal_waiters: RefCell<Vec<Waker>>,
    children: Cell<u32>,
    pub(crate) chld_trap: Cell<bool>,
    held: Cell<u64>,
    memory: Rc<Memory>,
    stack_base: Cell<usize>,
    stack: Cell<usize>,
}

pub struct Memory {
    held: Cell<u64>,
    limit: u64,
}

impl Memory {
    pub fn new(limit: u64) -> Rc<Memory> {
        Rc::new(Memory {
            held: Cell::new(0),
            limit,
        })
    }

    pub fn held(&self) -> u64 {
        self.held.get()
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }
}

/// What [`Sched::run`] stopped on.
pub(crate) enum RunEnd {
    /// No task is ready.
    Blocked,
    /// The budget is spent.
    Yield,
    /// The control word asks for attention.
    Control,
    /// `done()` returned true.
    Done,
}

impl Sched {
    pub(crate) fn new(shared: Arc<Shared>, memory: Rc<Memory>) -> Sched {
        Sched {
            slots: RefCell::new(Vec::new()),
            free: RefCell::new(Vec::new()),
            ready: RefCell::new(VecDeque::new()),
            shared,
            budget: Cell::new(0),
            spent: Cell::new(0),
            out_of_budget: Cell::new(false),
            signal_waiters: RefCell::new(Vec::new()),
            children: Cell::new(0),
            chld_trap: Cell::new(false),
            held: Cell::new(0),
            memory,
            stack_base: Cell::new(0),
            stack: Cell::new(0),
        }
    }

    /// Starts a task; it is polled on the next round. Returns its id.
    pub(crate) fn spawn_task(&self, fut: LocalBoxFuture<'static, ()>) -> usize {
        let bytes = size_of_val(&*fut);
        self.take(bytes);
        let id = match self.free.borrow_mut().pop() {
            Some(id) => id,
            None => {
                let mut slots = self.slots.borrow_mut();
                slots.push(None);
                slots.len() - 1
            }
        };
        let waker = Waker::from(Arc::new(TaskWaker {
            id,
            shared: self.shared.clone(),
        }));
        self.slots.borrow_mut()[id] = Some(Slot {
            fut: Some(fut),
            waker,
            queued: true,
            busy: false,
            bytes,
        });
        self.ready.borrow_mut().push_back(id);
        id
    }

    /// Drops task `id` now, as a cancel would (its host resources are released by
    /// `Drop`); false if it is the task being polled or gone. The id must still be the
    /// task the caller means (ids are reused once a task ends).
    pub(crate) fn drop_task(&self, id: usize) -> bool {
        let fut = {
            let mut slots = self.slots.borrow_mut();
            match slots.get_mut(id) {
                Some(Some(slot)) if !slot.busy => {
                    let fut = slot.fut.take();
                    self.release(slot.bytes);
                    slots[id] = None;
                    self.free.borrow_mut().push(id);
                    fut
                }
                _ => return false,
            }
        };
        drop(fut);
        true
    }

    /// Whether task `id` exists (not yet ended or dropped).
    pub(crate) fn has_task(&self, id: usize) -> bool {
        matches!(self.slots.borrow().get(id), Some(Some(_)))
    }

    /// Starts a task and returns a handle to await its result. Dropping the handle
    /// detaches the task.
    pub(crate) fn spawn<T: 'static>(&self, fut: impl Future<Output = T> + 'static) -> Join<T> {
        self.spawn_with_id(fut).1
    }

    /// [`Self::spawn`], also returning the task's id for [`Self::drop_task`]: the id is
    /// the task's while its handle is not done.
    pub(crate) fn spawn_with_id<T: 'static>(
        &self,
        fut: impl Future<Output = T> + 'static,
    ) -> (usize, Join<T>) {
        let state = Rc::new(RefCell::new(JoinState {
            result: None,
            waker: None,
        }));
        let st = state.clone();
        let id = self.spawn_task(Box::pin(async move {
            let r = fut.await;
            let waker = {
                let mut s = st.borrow_mut();
                s.result = Some(r);
                s.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }));
        (id, Join { state })
    }

    /// Whether a task other than the one being polled is ready to run, or was woken.
    pub(crate) fn has_ready(&self) -> bool {
        !self.ready.borrow().is_empty()
            || !self
                .shared
                .woken
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    /// The number of live tasks.
    /// Whether signals are pending (D1284).
    pub(crate) fn has_signals(&self) -> bool {
        self.shared.signals.load(Ordering::Relaxed) != 0
    }

    /// Sends signal `sig` to the shell from inside (`kill $$`, D1284).
    pub(crate) fn raise(&self, sig: i32) {
        if (1..64).contains(&sig) {
            self.shared.signals.fetch_or(1u64 << sig, Ordering::SeqCst);
        }
    }

    /// The pending signals, left pending (D1903).
    pub(crate) fn peek_signals(&self) -> u64 {
        self.shared.signals.load(Ordering::SeqCst)
    }

    /// Wakes `w` when a signal is sent to the shell (D1903).
    pub(crate) fn on_signal(&self, w: &Waker) {
        let mut ws = self.signal_waiters.borrow_mut();
        if !ws.iter().any(|x| x.will_wake(w)) {
            ws.push(w.clone());
        }
    }

    /// Drops the waits a signal would end: those of a script that is over (a shell
    /// that runs script after script would otherwise look through all of them at
    /// every wait).
    pub(crate) fn forget_signal_waiters(&self) {
        self.signal_waiters.borrow_mut().clear();
    }

    pub(crate) fn wake_signal_waiters(&self) {
        let ws: Vec<Waker> = self.signal_waiters.borrow_mut().drain(..).collect();
        for w in ws {
            w.wake();
        }
    }

    /// Takes the pending signals (D1284).
    pub(crate) fn child_ended(&self) {
        if !self.chld_trap.get() {
            return;
        }
        self.children.set(self.children.get() + 1);
        self.raise(crate::host::SIGCHLD);
        self.wake_signal_waiters();
    }

    pub(crate) fn take_children(&self) -> u32 {
        self.children.replace(0)
    }

    pub(crate) fn take_signals(&self) -> u64 {
        if self.shared.signals.load(Ordering::SeqCst) == 0 {
            return 0;
        }
        self.shared.signals.swap(0, Ordering::SeqCst)
    }

    pub(crate) fn task_count(&self) -> usize {
        self.slots.borrow().iter().filter(|s| s.is_some()).count()
    }

    /// Drops every task: the cancel path. Dropping a task drops the host resources it
    /// holds (processes are abandoned, files closed).
    pub(crate) fn drop_all(&self) {
        // Futures may wake or touch the scheduler while they are dropped: take them out
        // first, then drop them outside the borrow. Dropping can't spawn (no task runs).
        let futs: Vec<_> = {
            let mut slots = self.slots.borrow_mut();
            let futs = slots
                .iter_mut()
                .filter_map(|s| s.take())
                .filter_map(|s| {
                    self.release(s.bytes);
                    s.fut
                })
                .collect();
            slots.clear();
            futs
        };
        self.free.borrow_mut().clear();
        self.ready.borrow_mut().clear();
        drop(futs);
        let mut ignored = Vec::new();
        self.shared.take(&mut ignored);
    }

    /// Forgets every task but the one being polled, without dropping it: in a forked
    /// copy of the shell the others are the parent's (a dropped task would signal the
    /// parent's externals and close what it holds in an order the parent chose).
    pub(crate) fn forget_others(&self) {
        let mut slots = self.slots.borrow_mut();
        let mut free = self.free.borrow_mut();
        free.clear();
        for (id, slot) in slots.iter_mut().enumerate() {
            if slot.as_ref().is_some_and(|s| s.busy) {
                continue;
            }
            if let Some(s) = slot.as_ref() {
                self.release(s.bytes);
            }
            std::mem::forget(slot.take());
            free.push(id);
        }
        self.ready.borrow_mut().clear();
        std::mem::forget(std::mem::take(&mut *self.signal_waiters.borrow_mut()));
        let mut ignored = Vec::new();
        self.shared.take(&mut ignored);
    }

    fn collect_woken(&self) {
        let mut woken = Vec::new();
        self.shared.take(&mut woken);
        let mut slots = self.slots.borrow_mut();
        let mut ready = self.ready.borrow_mut();
        for id in woken {
            if let Some(Some(slot)) = slots.get_mut(id)
                && !slot.queued
            {
                slot.queued = true;
                ready.push_back(id);
            }
        }
    }

    /// Polls ready tasks until none is ready, the budget is spent, the control word is
    /// set or `done()` holds.
    pub(crate) fn run(&self, budget: u32, done: &dyn Fn() -> bool) -> RunEnd {
        self.budget.set(budget);
        self.out_of_budget.set(false);
        self.shared.in_step.store(true, Ordering::SeqCst);
        let mark = 0u8;
        let outer = self.stack_base.get();
        if outer == 0 {
            self.stack_base.set((&raw const mark).addr());
        }
        let end = loop {
            if self.shared.control.load(Ordering::SeqCst) != 0 {
                break RunEnd::Control;
            }
            self.collect_woken();
            let next = self.ready.borrow_mut().pop_front();
            let Some(id) = next else {
                // Nothing ready. A host thread may have woken a task after the last
                // look; once in_step is clear, later wakes go to the embedder.
                self.shared.in_step.store(false, Ordering::SeqCst);
                self.collect_woken();
                if self.ready.borrow().is_empty() {
                    break RunEnd::Blocked;
                }
                self.shared.in_step.store(true, Ordering::SeqCst);
                continue;
            };
            let taken = {
                let mut slots = self.slots.borrow_mut();
                match slots.get_mut(id) {
                    Some(Some(slot)) => {
                        slot.queued = false;
                        slot.busy = true;
                        slot.fut.take().map(|f| (f, slot.waker.clone()))
                    }
                    _ => None,
                }
            };
            let Some((mut fut, waker)) = taken else {
                continue;
            };
            let mut cx = Context::from_waker(&waker);
            let poll = fut.as_mut().poll(&mut cx);
            {
                let mut slots = self.slots.borrow_mut();
                match poll {
                    Poll::Ready(()) => {
                        if let Some(Some(slot)) = slots.get(id) {
                            self.release(slot.bytes);
                        }
                        slots[id] = None;
                        self.free.borrow_mut().push(id);
                    }
                    Poll::Pending => {
                        if let Some(Some(slot)) = slots.get_mut(id) {
                            slot.busy = false;
                            slot.fut = Some(fut);
                        }
                    }
                }
            }
            if done() {
                break RunEnd::Done;
            }
            if self.out_of_budget.get() {
                break RunEnd::Yield;
            }
        };
        self.shared.in_step.store(false, Ordering::SeqCst);
        if outer == 0 {
            self.stack_base.set(0);
            self.release(self.stack.replace(0));
        }
        end
    }

    fn stack_level(&self) {
        let mark = 0u8;
        let base = self.stack_base.get();
        if base == 0 {
            return;
        }
        let used = base.abs_diff((&raw const mark).addr());
        let high = self.stack.get();
        if used > high {
            self.stack.set(used);
            self.take(used - high);
            if STACK.is_some_and(|stack| used > stack) {
                self.exceed();
            }
        }
    }

    /// The commands and loop iterations run so far (`Shell::spent`).
    pub(crate) fn spent(&self) -> u64 {
        self.spent.get()
    }

    /// Takes one unit of budget; false when it is spent (the caller yields). `counted`:
    /// a command or a loop iteration, which `spent` counts; a utility's own safepoints
    /// (`UtilCtx::check`) only yield.
    pub(crate) fn pass(&self) -> bool {
        let b = self.budget.get();
        if b == 0 || self.shared.control.load(Ordering::SeqCst) != 0 {
            return false;
        }
        self.budget.set(b - 1);
        self.spent.set(self.spent.get() + 1);
        true
    }

    pub(crate) fn budget(&self) -> u32 {
        self.budget.get()
    }

    pub(crate) fn charge(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.spent.set(self.spent.get().saturating_add(bytes));
        self.budget
            .set(u32::try_from(u64::from(self.budget.get()).saturating_sub(bytes)).unwrap_or(0));
    }

    pub(crate) fn hold(&self, bytes: usize) -> bool {
        let bytes = u64::try_from(bytes).ok();
        let total = bytes.and_then(|bytes| self.memory.held.get().checked_add(bytes));
        match (bytes, total) {
            (Some(bytes), Some(total)) if total <= self.memory.limit => {
                self.memory.held.set(total);
                self.held.set(self.held.get() + bytes);
                true
            }
            _ => {
                self.exceed();
                false
            }
        }
    }

    pub(crate) fn take(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        let total = self.memory.held.get().saturating_add(bytes);
        self.memory.held.set(total);
        self.held.set(self.held.get().saturating_add(bytes));
        if total > self.memory.limit {
            self.exceed();
        }
    }

    pub(crate) fn release(&self, bytes: usize) {
        let bytes = u64::try_from(bytes).expect("held bytes fit in u64");
        let held = self.held.get();
        assert!(bytes <= held, "released more memory than was held");
        self.held.set(held - bytes);
        let total = self.memory.held.get();
        assert!(bytes <= total, "released more memory than the budget holds");
        self.memory.held.set(total - bytes);
    }

    pub(crate) fn headroom(&self) -> u64 {
        self.memory.limit.saturating_sub(self.memory.held.get())
    }

    pub(crate) fn memory(&self) -> Rc<Memory> {
        self.memory.clone()
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.shared.exceeded.load(Ordering::SeqCst)
    }

    fn exceed(&self) {
        self.shared.exceeded.store(true, Ordering::SeqCst);
        self.shared.control.fetch_or(CANCEL, Ordering::SeqCst);
    }

    /// Gives back the unit the last `pass` took, for a command that will take it again.
    pub(crate) fn refund(&self) {
        self.budget.set(self.budget.get() + 1);
        self.spent.set(self.spent.get() - 1);
    }

    fn take_budget(&self, counted: bool) -> bool {
        let b = self.budget.get();
        if b == 0 {
            self.out_of_budget.set(true);
            false
        } else {
            self.budget.set(b - 1);
            if counted {
                self.spent.set(self.spent.get() + 1);
            }
            true
        }
    }
}

const WORD: usize = size_of::<usize>();

pub(crate) fn heap(bytes: usize) -> usize {
    match bytes {
        0 => 0,
        bytes => bytes
            .saturating_add(WORD)
            .next_multiple_of(2 * WORD)
            .max(4 * WORD),
    }
}

#[cfg(any(unix, windows))]
const STACK: Option<usize> = Some(
    crate::ShellConfig::DEFAULT_MAX_DEPTH as usize * crate::ShellConfig::STACK_PER_LEVEL,
);
#[cfg(not(any(unix, windows)))]
const STACK: Option<usize> = None;

pub(crate) fn held<'a, T, F: Future<Output = T> + 'a>(
    sched: &Rc<Sched>,
    make: impl FnOnce(Lease) -> F,
) -> LocalBoxFuture<'a, T> {
    let lease = Lease::new(sched);
    lease.set(heap(size_of::<F>()));
    Box::pin(make(lease))
}

pub(crate) struct Lease {
    sched: Rc<Sched>,
    bytes: Cell<usize>,
}

impl Lease {
    pub(crate) fn new(sched: &Rc<Sched>) -> Lease {
        Lease {
            sched: sched.clone(),
            bytes: Cell::new(0),
        }
    }

    pub(crate) fn of(sched: &Rc<Sched>, bytes: usize) -> Option<Lease> {
        let lease = Lease::new(sched);
        lease.grow(bytes).then_some(lease)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.bytes.get()
    }

    pub(crate) fn grow(&self, bytes: usize) -> bool {
        if !self.sched.hold(bytes) {
            return false;
        }
        self.bytes.set(self.bytes.get() + bytes);
        true
    }

    pub(crate) fn set(&self, bytes: usize) {
        let was = self.bytes.replace(bytes);
        if bytes > was {
            self.sched.take(bytes - was);
        } else {
            self.sched.release(was - bytes);
        }
    }
}

impl core::fmt::Debug for Lease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Lease")
            .field("bytes", &self.bytes.get())
            .finish()
    }
}

impl Clone for Lease {
    fn clone(&self) -> Lease {
        self.sched.take(self.bytes.get());
        Lease {
            sched: self.sched.clone(),
            bytes: Cell::new(self.bytes.get()),
        }
    }
}

impl Drop for Sched {
    fn drop(&mut self) {
        let total = self.memory.held.get();
        assert!(self.held.get() <= total, "a shell held more than its budget holds");
        self.memory.held.set(total - self.held.get());
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.sched.release(self.bytes.get());
    }
}

struct JoinState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

/// The result of a spawned task.
pub(crate) struct Join<T> {
    state: Rc<RefCell<JoinState<T>>>,
}

impl<T> Join<T> {
    pub(crate) fn is_done(&self) -> bool {
        self.state.borrow().result.is_some()
    }

    pub(crate) fn try_take(&self) -> Option<T> {
        self.state.borrow_mut().result.take()
    }
}

impl<T> Clone for Join<T> {
    fn clone(&self) -> Self {
        Join {
            state: self.state.clone(),
        }
    }
}

impl<T> Future for Join<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut s = self.state.borrow_mut();
        match s.result.take() {
            Some(r) => Poll::Ready(r),
            None => {
                s.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// A safepoint (before every command and loop iteration): yields when the step's
/// budget is spent or the control word is set, so that `step` can return or act.
pub(crate) fn safepoint(sched: &Sched) -> impl Future<Output = ()> + '_ {
    pause(sched, true)
}

/// A safepoint inside a utility's own loop: it yields like [`safepoint`], and is not
/// counted as a command (`Shell::spent`).
pub(crate) fn checkpoint(sched: &Sched) -> impl Future<Output = ()> + '_ {
    pause(sched, false)
}

fn pause(sched: &Sched, counted: bool) -> impl Future<Output = ()> + '_ {
    let mut yielded = false;
    std::future::poll_fn(move |cx| {
        if yielded {
            return Poll::Ready(());
        }
        sched.stack_level();
        if sched.shared.control.load(Ordering::SeqCst) != 0 || !sched.take_budget(counted) {
            yielded = true;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        Poll::Ready(())
    })
}

impl Lease {
    pub(crate) fn reserve<T>(&self, v: &mut Vec<T>, additional: usize) -> bool {
        let size = size_of::<T>().max(1);
        let Some(need) = v.len().checked_add(additional) else {
            return self.grow(usize::MAX);
        };
        if need <= v.capacity() {
            return true;
        }
        let room = usize::try_from(self.sched.headroom())
            .unwrap_or(usize::MAX)
            .saturating_sub(heap(1) + WORD)
            / size;
        let floor = (heap(size) - WORD) / size;
        let cap = need.max(v.capacity().saturating_mul(2).max(floor).min(room));
        let Some(bytes) = cap.checked_mul(size) else {
            return self.grow(usize::MAX);
        };
        let old = heap(v.capacity() * size);
        if !self.grow(heap(bytes)) {
            return false;
        }
        v.reserve_exact(cap - v.len());
        let before = self.bytes() - heap(bytes);
        self.set(before - old.min(before) + heap(v.capacity() * size));
        true
    }
}
