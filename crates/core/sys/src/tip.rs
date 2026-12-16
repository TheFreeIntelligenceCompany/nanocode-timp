use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Spine<T> {
    items: NonNull<T>,
    capacity: usize,
    filled: AtomicUsize,
    claimed: AtomicUsize,
}

unsafe impl<T: Send + Sync> Send for Spine<T> {}
unsafe impl<T: Send + Sync> Sync for Spine<T> {}

impl<T> Spine<T> {
    fn of(items: Vec<T>) -> Self {
        assert!(size_of::<T>() > 0, "a tip vector holds sized items");
        let mut items = ManuallyDrop::new(items);
        let filled = items.len();
        Self {
            items: NonNull::new(items.as_mut_ptr()).expect("a vector's buffer is not null"),
            capacity: items.capacity(),
            filled: AtomicUsize::new(filled),
            claimed: AtomicUsize::new(filled),
        }
    }

    fn take(&mut self, len: usize) -> Vec<T> {
        let filled = std::mem::take(self.filled.get_mut());
        *self.claimed.get_mut() = 0;
        let capacity = std::mem::take(&mut self.capacity);
        let items = std::mem::replace(&mut self.items, NonNull::dangling());
        let mut taken = unsafe { Vec::from_raw_parts(items.as_ptr(), filled, capacity) };
        taken.truncate(len);
        taken
    }
}

impl<T> Drop for Spine<T> {
    fn drop(&mut self) {
        drop(self.take(0));
    }
}

pub struct TipVec<T> {
    spine: Arc<Spine<T>>,
    len: usize,
}

impl<T> Clone for TipVec<T> {
    fn clone(&self) -> Self {
        Self {
            spine: Arc::clone(&self.spine),
            len: self.len,
        }
    }
}

impl<T> Default for TipVec<T> {
    fn default() -> Self {
        Self::from_vec(Vec::new())
    }
}

impl<T> TipVec<T> {
    #[must_use]
    pub fn from_vec(items: Vec<T>) -> Self {
        let len = items.len();
        Self {
            spine: Arc::new(Spine::of(items)),
            len,
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        unsafe { std::slice::from_raw_parts(self.spine.items.as_ptr(), self.len) }
    }

    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }

    fn append_in_place(&mut self, item: T, same: impl Fn(&T, &T) -> bool) -> Result<(), T> {
        let spine = &*self.spine;
        let len = self.len;
        if len < spine.filled.load(Ordering::Acquire) {
            let held = unsafe { &*spine.items.as_ptr().add(len) };
            if same(held, &item) {
                self.len += 1;
                return Ok(());
            }
            return Err(item);
        }
        if len == spine.capacity
            || spine
                .claimed
                .compare_exchange(len, len + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return Err(item);
        }
        unsafe { spine.items.as_ptr().add(len).write(item) };
        spine.filled.store(len + 1, Ordering::Release);
        self.len += 1;
        Ok(())
    }
}

impl<T: Clone> TipVec<T> {
    #[must_use]
    pub fn into_vec(self) -> Vec<T> {
        let len = self.len;
        match Arc::try_unwrap(self.spine) {
            Ok(mut spine) => spine.take(len),
            Err(spine) => {
                let shared = Self { spine, len };
                let mut items = Vec::with_capacity(grown(len, 0));
                items.extend_from_slice(shared.as_slice());
                items
            }
        }
    }

    fn rebuild(&mut self, more: usize, change: impl FnOnce(&mut Vec<T>)) {
        let len = self.len;
        let mut items = match Arc::get_mut(&mut self.spine) {
            Some(spine) => spine.take(len),
            None => {
                let mut items = Vec::with_capacity(grown(len, more));
                items.extend_from_slice(self.as_slice());
                items
            }
        };
        change(&mut items);
        *self = Self::from_vec(items);
    }

    pub fn push_with(&mut self, item: T, same: impl Fn(&T, &T) -> bool) {
        if let Err(item) = self.append_in_place(item, same) {
            self.rebuild(1, |items| items.push(item));
        }
    }

    pub fn pop(&mut self) -> Option<T> {
        let last = self.as_slice().last()?.clone();
        self.len -= 1;
        Some(last)
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        if Arc::get_mut(&mut self.spine).is_none() {
            self.rebuild(0, |_| {});
        }
        let len = self.len;
        let spine = Arc::get_mut(&mut self.spine).expect("a rebuilt tip vector is unique");
        unsafe { std::slice::from_raw_parts_mut(spine.items.as_ptr(), len) }
    }
}

const fn grown(len: usize, more: usize) -> usize {
    let wanted = len + more;
    if wanted < 4 {
        4
    } else if wanted <= 4096 {
        wanted.next_power_of_two()
    } else if wanted <= 16384 {
        let step = wanted >> 3;
        let step = if step < 1024 { 1024 } else { step };
        (wanted + step + 1023) & !1023
    } else {
        let step = wanted >> 4;
        let step = if step < 1024 { 1024 } else { step };
        (wanted + step + 1023) & !1023
    }
}
