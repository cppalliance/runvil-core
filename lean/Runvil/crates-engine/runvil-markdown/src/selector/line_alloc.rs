//! Allocation regression for ambiguous Markdown lookups. Run from the
//! repository root, using a platform-appropriate output path.
//! cargo build --locked -p runvil-markdown
//! rustc --edition=2024 lean/Runvil/crates-engine/runvil-markdown/src/selector/line_alloc.rs \
//!   -L dependency=target/debug/deps --extern runvil_markdown=target/debug/librunvil_markdown.rlib \
//!   -o target/line_alloc
//! target/line_alloc

use runvil_markdown::{Path, pick};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static GROWTH: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: Counter = Counter;

struct Counter;

// SAFETY: All requests are forwarded unchanged. Atomic increments do not allocate.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: System allocated the block with the supplied layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        GROWTH.fetch_add(1, Relaxed);
        // SAFETY: System allocated the block, and the caller supplies a valid size.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn measure(f: impl FnOnce() -> String) -> (usize, usize) {
    ALLOCS.store(0, Relaxed);
    GROWTH.store(0, Relaxed);
    let message = f();
    let counts = (ALLOCS.load(Relaxed), GROWTH.load(Relaxed));
    assert!(!message.is_empty());
    counts
}

fn main() {
    let mut lines: Vec<_> = (1..=8192).map(Some).collect();
    let mut samples = Vec::new();
    for unknown in [false, true] {
        if unknown {
            lines.push(None);
        }
        let path = measure(|| Path::ambiguous("//Items", &lines));
        let selector = measure(|| pick("p", "root", &lines, None).unwrap_err());
        println!("unknown={unknown}, (alloc, realloc) path={path:?} selector={selector:?}");
        samples.extend([path, selector]);
    }
    // Each final diagnostic owns its output buffer. Count fresh allocations
    // separately from growth of an existing buffer.
    assert!(samples.iter().all(|&(fresh, _)| fresh == 1));
}
