use std::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

pub struct Ring<T> {
    head: AtomicU64,
    tail: AtomicU32,
    owned: AtomicBool,
    buffer: Box<[UnsafeCell<MaybeUninit<T>>]>,
    mask: u32,
}

unsafe impl<T: Send> Send for Ring<T> {}
unsafe impl<T: Send> Sync for Ring<T> {}

pub struct Owner {
    ring: usize,
}

const fn unpack(head: u64) -> (u32, u32) {
    ((head >> 32) as u32, head as u32)
}

const fn pack(steal: u32, real: u32) -> u64 {
    ((steal as u64) << 32) | real as u64
}

impl<T> Ring<T> {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        assert!(
            capacity.is_power_of_two() && capacity <= 1 << 31,
            "a ring holds a power of two below 2^31 values"
        );
        Self {
            head: AtomicU64::new(0),
            tail: AtomicU32::new(0),
            owned: AtomicBool::new(false),
            buffer: (0..capacity)
                .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
                .collect(),
            mask: (capacity - 1) as u32,
        }
    }

    fn address(&self) -> usize {
        ptr::from_ref(self).addr()
    }

    const fn capacity(&self) -> u32 {
        self.mask + 1
    }

    fn check(&self, owner: &Owner) {
        assert_eq!(
            owner.ring,
            self.address(),
            "an owner pushes and pops only its own ring"
        );
    }

    pub fn owner(&self) -> Option<Owner> {
        (!self.owned.swap(true, Ordering::AcqRel)).then(|| Owner {
            ring: self.address(),
        })
    }

    pub fn len(&self) -> usize {
        let (_, real) = unpack(self.head.load(Ordering::Acquire));
        self.tail.load(Ordering::Acquire).wrapping_sub(real) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn write(&self, position: u32, value: T) {
        unsafe { (*self.buffer[(position & self.mask) as usize].get()).write(value) };
    }

    fn read(&self, position: u32) -> T {
        unsafe { (*self.buffer[(position & self.mask) as usize].get()).assume_init_read() }
    }

    pub fn push(&self, owner: &mut Owner, value: T) -> Result<(), T> {
        self.check(owner);
        let (steal, _) = unpack(self.head.load(Ordering::Acquire));
        let tail = self.tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(steal) >= self.capacity() {
            return Err(value);
        }
        self.write(tail, value);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    pub fn pop(&self, owner: &mut Owner) -> Option<T> {
        self.check(owner);
        let mut head = self.head.load(Ordering::Acquire);
        let position = loop {
            let (steal, real) = unpack(head);
            if real == self.tail.load(Ordering::Relaxed) {
                return None;
            }
            let next_real = real.wrapping_add(1);
            let next = if steal == real {
                pack(next_real, next_real)
            } else {
                assert_ne!(steal, next_real, "a stealer never claims past the tail");
                pack(steal, next_real)
            };
            match self
                .head
                .compare_exchange(head, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break real,
                Err(actual) => head = actual,
            }
        };
        Some(self.read(position))
    }

    fn claim(&self, half: bool) -> Option<(u32, u32)> {
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            let (steal, real) = unpack(head);
            if steal != real {
                return None;
            }
            let available = self.tail.load(Ordering::Acquire).wrapping_sub(real);
            let count = if half {
                available - available / 2
            } else {
                available.min(1)
            };
            if count == 0 {
                return None;
            }
            let next = pack(steal, real.wrapping_add(count));
            match self
                .head
                .compare_exchange(head, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some((real, count)),
                Err(actual) => head = actual,
            }
        }
    }

    fn finish(&self, first: u32, count: u32) {
        let mut head = pack(first, first.wrapping_add(count));
        loop {
            let (steal, real) = unpack(head);
            assert_ne!(steal, real, "only the claiming stealer finishes a steal");
            match self.head.compare_exchange(
                head,
                pack(real, real),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => head = actual,
            }
        }
    }

    pub fn steal(&self) -> Option<T> {
        let (first, count) = self.claim(false)?;
        let value = self.read(first);
        self.finish(first, count);
        Some(value)
    }

    pub fn steal_into(&self, destination: &Self, owner: &mut Owner) -> Option<T> {
        destination.check(owner);
        assert_eq!(
            self.capacity(),
            destination.capacity(),
            "stealing moves values between rings of one capacity"
        );
        let tail = destination.tail.load(Ordering::Relaxed);
        let (steal, _) = unpack(destination.head.load(Ordering::Acquire));
        if tail.wrapping_sub(steal) > destination.capacity() / 2 {
            return None;
        }
        let (first, count) = self.claim(true)?;
        for offset in 0..count {
            destination.write(
                tail.wrapping_add(offset),
                self.read(first.wrapping_add(offset)),
            );
        }
        self.finish(first, count);
        let last = count - 1;
        let value = destination.read(tail.wrapping_add(last));
        if last > 0 {
            destination
                .tail
                .store(tail.wrapping_add(last), Ordering::Release);
        }
        Some(value)
    }
}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        let (_, real) = unpack(*self.head.get_mut());
        let tail = *self.tail.get_mut();
        let mut position = real;
        while position != tail {
            drop(self.read(position));
            position = position.wrapping_add(1);
        }
    }
}
