#[cfg(unix)]
mod class;
mod counted;
#[cfg(unix)]
mod local;
#[cfg(unix)]
mod os;
#[cfg(unix)]
mod segment;
#[cfg(unix)]
mod stats;

use core::alloc::{GlobalAlloc, Layout};
#[cfg(unix)]
use core::ptr::NonNull;

pub use counted::{Count, Counted};
#[cfg(unix)]
pub use local::Census;

/// Tests that read the process-wide heap counters, or move many pages, run one at a time.
#[cfg(all(test, unix))]
static HEAP_TESTS: HeapTests = HeapTests(core::sync::atomic::AtomicBool::new(false));

#[cfg(all(test, unix))]
struct HeapTests(core::sync::atomic::AtomicBool);

#[cfg(all(test, unix))]
struct Alone(&'static HeapTests);

#[cfg(all(test, unix))]
impl HeapTests {
    fn alone(&'static self) -> Alone {
        use core::sync::atomic::Ordering;
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::thread::yield_now();
        }
        Alone(self)
    }
}

#[cfg(all(test, unix))]
impl Drop for Alone {
    fn drop(&mut self) {
        self.0.0.store(false, core::sync::atomic::Ordering::Release);
    }
}

pub struct Heap;

#[cfg(unix)]
pub use stats::Stats;

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub allocated: usize,
    pub retained: usize,
}

impl Heap {
    /// The process heap's allocated and retained bytes, when Heap is the global allocator.
    /// Zero on targets where Heap forwards to the system allocator.
    pub fn stats() -> Stats {
        #[cfg(all(unix, not(target_vendor = "apple")))]
        {
            stats::stats()
        }
        #[cfg(any(not(unix), target_vendor = "apple"))]
        {
            Stats::default()
        }
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        local::THREAD.with(|state| unsafe { state.allocate(layout, local::Exit::Watched) })
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        local::THREAD.with(|state| unsafe { state.allocate_zeroed(layout, local::Exit::Watched) })
    }

    #[inline]
    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        local::THREAD.with(|state| unsafe { state.deallocate(pointer) });
    }

    #[inline]
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, bytes_new: usize) -> *mut u8 {
        local::THREAD.with(|state| unsafe {
            state.reallocate(pointer, layout, bytes_new, local::Exit::Watched)
        })
    }
}

#[cfg(any(not(unix), target_vendor = "apple"))]
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { std::alloc::System.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { std::alloc::System.dealloc(pointer, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, bytes_new: usize) -> *mut u8 {
        unsafe { std::alloc::System.realloc(pointer, layout, bytes_new) }
    }
}

#[cfg(unix)]
pub struct Local {
    state: local::State,
}

#[cfg(unix)]
impl Local {
    pub const fn new() -> Self {
        Self {
            state: local::State::new(),
        }
    }

    pub fn allocate(&self, layout: Layout) -> Option<Allocation> {
        let pointer = unsafe { self.state.allocate(layout, local::Exit::Unwatched) };
        NonNull::new(pointer).map(|pointer| Allocation { pointer, layout })
    }

    pub fn allocate_zeroed(&self, layout: Layout) -> Option<Allocation> {
        let pointer = unsafe { self.state.allocate_zeroed(layout, local::Exit::Unwatched) };
        NonNull::new(pointer).map(|pointer| Allocation { pointer, layout })
    }

    pub fn deallocate(&self, allocation: Allocation) {
        unsafe { self.state.deallocate(allocation.pointer.as_ptr()) }
    }

    pub fn reallocate(
        &self,
        allocation: Allocation,
        bytes_new: usize,
    ) -> Result<Allocation, Allocation> {
        let Ok(layout) = Layout::from_size_align(bytes_new, allocation.layout.align()) else {
            return Err(allocation);
        };
        let pointer = unsafe {
            self.state.reallocate(
                allocation.pointer.as_ptr(),
                allocation.layout,
                bytes_new,
                local::Exit::Unwatched,
            )
        };
        NonNull::new(pointer)
            .map(|pointer| Allocation { pointer, layout })
            .ok_or(allocation)
    }

    pub fn abandon(&self) {
        self.state.abandon();
    }

    pub fn adopt_abandoned(&self) -> usize {
        self.state.adopt_abandoned()
    }

    pub fn census(&self) -> Census {
        self.state.census()
    }
}

#[cfg(unix)]
pub struct Allocation {
    pointer: NonNull<u8>,
    layout: Layout,
}

#[cfg(unix)]
impl Allocation {
    pub fn address(&self) -> usize {
        self.pointer.as_ptr().addr()
    }

    pub const fn layout(&self) -> Layout {
        self.layout
    }

    pub const fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.pointer.as_ptr(), self.layout.size()) }
    }

    pub const fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.pointer.as_ptr(), self.layout.size()) }
    }
}

#[cfg(unix)]
impl Default for Local {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl Drop for Local {
    fn drop(&mut self) {
        self.state.abandon();
    }
}

#[cfg(unix)]
pub const fn is_small(layout: Layout) -> bool {
    class::small_bytes(layout.size(), layout.align()).is_some()
}
