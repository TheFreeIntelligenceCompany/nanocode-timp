use crate::{
    Atom, Notified, Notify,
    semaphore::{Acquire, Semaphore},
};
use std::{
    fmt,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

pub trait Evict: Send + Sync {
    fn evict(&self);
}

enum Limit {
    Unbounded,
    Bounded { bytes_max: u64, permits: Semaphore },
}

struct Inner {
    limit: Limit,
    used_bytes: AtomicU64,
    peak_bytes: AtomicU64,
    waiting_bytes: AtomicU64,
    pressure: Notify,
    evicts: Atom<Vec<Weak<dyn Evict>>>,
}

#[derive(Clone)]
pub struct Budget(Arc<Inner>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge {
    pub bytes: u64,
    pub bytes_max: u64,
}

impl fmt::Display for TooLarge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a reservation of {} bytes exceeds the whole memory budget of {} bytes",
            self.bytes, self.bytes_max
        )
    }
}

impl std::error::Error for TooLarge {}

impl fmt::Debug for Budget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Budget")
            .field("bytes_max", &self.bytes_max())
            .field("used_bytes", &self.used_bytes())
            .field("peak_bytes", &self.peak_bytes())
            .finish()
    }
}

impl Default for Budget {
    fn default() -> Self {
        Self::unbounded()
    }
}

impl Budget {
    #[must_use]
    pub fn unbounded() -> Self {
        Self::with(Limit::Unbounded)
    }

    #[must_use]
    pub fn bounded(bytes_max: u64) -> Self {
        let permits = usize::try_from(bytes_max).expect("a budget fits the address space");
        assert!(
            permits <= Semaphore::MAX_PERMITS,
            "a budget holds at most Semaphore::MAX_PERMITS bytes"
        );
        Self::with(Limit::Bounded {
            bytes_max,
            permits: Semaphore::new(permits),
        })
    }

    fn with(limit: Limit) -> Self {
        Self(Arc::new(Inner {
            limit,
            used_bytes: AtomicU64::new(0),
            peak_bytes: AtomicU64::new(0),
            waiting_bytes: AtomicU64::new(0),
            pressure: Notify::new(),
            evicts: Atom::new(Vec::new()),
        }))
    }

    #[must_use]
    pub fn bytes_max(&self) -> Option<u64> {
        match &self.0.limit {
            Limit::Unbounded => None,
            Limit::Bounded { bytes_max, .. } => Some(*bytes_max),
        }
    }

    #[must_use]
    pub fn is_bounded(&self) -> bool {
        self.bytes_max().is_some()
    }

    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.0.used_bytes.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn peak_bytes(&self) -> u64 {
        self.0.peak_bytes.load(Ordering::Acquire)
    }

    pub fn reset_peak(&self) {
        self.0
            .peak_bytes
            .store(self.used_bytes(), Ordering::Release);
    }

    #[must_use]
    pub fn waiting_bytes(&self) -> u64 {
        self.0.waiting_bytes.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn is_pressed(&self) -> bool {
        self.waiting_bytes() != 0
    }

    pub fn pressure(&self) -> Notified<'_> {
        self.0.pressure.notified()
    }

    pub fn evicts(&self, evict: &Arc<dyn Evict>) {
        let evict = Arc::downgrade(evict);
        self.0.evicts.update(|evicts| {
            evicts.retain(|held| held.strong_count() > 0);
            evicts.push(Weak::clone(&evict));
        });
    }

    fn evict(&self) {
        let evicts = self.0.evicts.get();
        for evict in evicts.iter().filter_map(Weak::upgrade) {
            evict.evict();
        }
    }

    pub fn empty(&self) -> Reservation {
        Reservation {
            budget: self.clone(),
            bytes: 0,
        }
    }

    pub fn try_reserve(&self, bytes: u64) -> Option<Reservation> {
        if bytes == 0 {
            return Some(self.empty());
        }
        match &self.0.limit {
            Limit::Unbounded => Some(self.granted(bytes)),
            Limit::Bounded { permits, .. } => {
                if self.is_pressed() {
                    return None;
                }
                let wanted = usize::try_from(bytes).ok()?;
                permits.try_take(wanted).ok()?;
                Some(self.granted(bytes))
            }
        }
    }

    pub async fn reserve(&self, bytes: u64) -> Result<Reservation, TooLarge> {
        let (bytes_max, permits) = match &self.0.limit {
            Limit::Unbounded => return Ok(self.granted(bytes)),
            Limit::Bounded { bytes_max, permits } => (*bytes_max, permits),
        };
        if bytes > bytes_max {
            return Err(TooLarge { bytes, bytes_max });
        }
        if let Some(reservation) = self.try_reserve(bytes) {
            return Ok(reservation);
        }
        self.evict();
        if let Some(reservation) = self.try_reserve(bytes) {
            return Ok(reservation);
        }
        let wanted = usize::try_from(bytes).expect("a reservation within the budget fits usize");
        let waiting = Waiting::start(self, bytes);
        let acquired = Acquire::new(permits, wanted).await;
        drop(waiting);
        assert!(acquired.is_ok(), "a budget's semaphore never closes");
        Ok(self.granted(bytes))
    }

    fn granted(&self, bytes: u64) -> Reservation {
        let used = self.0.used_bytes.fetch_add(bytes, Ordering::AcqRel);
        let used = used.checked_add(bytes).expect("reserved bytes fit a u64");
        self.0.peak_bytes.fetch_max(used, Ordering::AcqRel);
        Reservation {
            budget: self.clone(),
            bytes,
        }
    }

    fn release(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let used = self.0.used_bytes.fetch_sub(bytes, Ordering::AcqRel);
        assert!(used >= bytes, "a budget releases only bytes it granted");
        if let Limit::Bounded { permits, .. } = &self.0.limit {
            let released = usize::try_from(bytes).expect("granted bytes fit usize");
            permits.release(released);
        }
    }
}

struct Waiting<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl<'a> Waiting<'a> {
    fn start(budget: &'a Budget, bytes: u64) -> Self {
        assert!(bytes > 0, "only a nonempty reservation waits");
        budget.0.waiting_bytes.fetch_add(bytes, Ordering::AcqRel);
        budget.0.pressure.notify_waiters();
        Self { budget, bytes }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let waiting = self
            .budget
            .0
            .waiting_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
        assert!(waiting >= self.bytes, "a waiter removes only what it added");
    }
}

#[must_use]
pub struct Reservation {
    budget: Budget,
    bytes: u64,
}

impl fmt::Debug for Reservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Reservation")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl Reservation {
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    #[must_use]
    pub const fn budget(&self) -> &Budget {
        &self.budget
    }

    pub fn shrink(&mut self, bytes: u64) {
        assert!(
            bytes <= self.bytes,
            "a reservation shrinks only below its size"
        );
        let released = self.bytes - bytes;
        self.bytes = bytes;
        self.budget.release(released);
    }

    pub fn try_grow(&mut self, bytes: u64) -> bool {
        if bytes <= self.bytes {
            return true;
        }
        let Some(added) = self.budget.try_reserve(bytes - self.bytes) else {
            return false;
        };
        self.merge(added);
        assert!(
            self.bytes == bytes,
            "a grown reservation holds the new size"
        );
        true
    }

    pub async fn grow(&mut self, bytes: u64) -> Result<(), TooLarge> {
        if bytes <= self.bytes {
            return Ok(());
        }
        if let Some(bytes_max) = self.budget.bytes_max()
            && bytes > bytes_max
        {
            return Err(TooLarge { bytes, bytes_max });
        }
        let added = self.budget.reserve(bytes - self.bytes).await?;
        self.merge(added);
        assert!(
            self.bytes == bytes,
            "a grown reservation holds the new size"
        );
        Ok(())
    }

    pub fn merge(&mut self, mut other: Self) {
        assert!(
            self.budget.same(&other.budget),
            "a reservation merges only one from the same budget"
        );
        self.bytes = self
            .bytes
            .checked_add(other.bytes)
            .expect("reserved bytes fit a u64");
        other.bytes = 0;
    }

    pub fn split(&mut self, bytes: u64) -> Self {
        assert!(
            bytes <= self.bytes,
            "a reservation splits off at most its size"
        );
        self.bytes -= bytes;
        Self {
            budget: self.budget.clone(),
            bytes,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}
