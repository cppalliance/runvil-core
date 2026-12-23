//! Process-wide Rust allocator instrumentation for the standalone benchmark.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counter;
#[global_allocator]
static ALLOCATOR: Counter = Counter;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static RESIZES: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: This delegates all operations to System with unchanged arguments.
// Accounting uses only non-allocating atomics.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(layout.size(), Relaxed);
        // SAFETY: The caller supplies a valid allocation layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(layout.size(), Relaxed);
        // SAFETY: The caller supplies a valid allocation layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: All allocations were obtained from System.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        RESIZES.fetch_add(1, Relaxed);
        BYTES.fetch_add(size.saturating_sub(layout.size()), Relaxed);
        // SAFETY: The same allocation, layout and requested size reach System.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

pub fn reset() {
    for counter in [&CALLS, &RESIZES, &BYTES] {
        counter.store(0, Relaxed);
    }
}

pub fn read() -> [usize; 3] {
    [
        CALLS.load(Relaxed),
        RESIZES.load(Relaxed),
        BYTES.load(Relaxed),
    ]
}
