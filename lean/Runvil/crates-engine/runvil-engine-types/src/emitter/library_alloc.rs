//! Standalone debug-build regression for library path copies.
//! Run outside the parallel test harness so only this emitter is counted.
//! From the repository root (using a platform-appropriate output path)
//! cargo build -p runvil-engine-types --locked --features test-support
//! rustc --edition=2024 lean/Runvil/crates-engine/runvil-engine-types/src/emitter/library_alloc.rs \
//!   -L dependency=target/debug/deps --extern runvil_engine_types=target/debug/librunvil_engine_types.rlib \
//!   -o target/library_alloc
//! target/library_alloc

use runvil_engine_types::emitter::{Emitter, EventSink, LibraryLoad};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

const PATH_BYTES: usize = 65_537;
static COPIES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: PathCounter = PathCounter;

struct PathCounter;

// SAFETY: Forward every allocation and deallocation unchanged to System.
// The only extra operation is a nonallocating atomic counter increment.
unsafe impl GlobalAlloc for PathCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == PATH_BYTES {
            COPIES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: All blocks were allocated by System with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn main() {
    let sink = EventSink::default();
    let emitter = Emitter::root(sink.clone(), false);
    let path = "x".repeat(PATH_BYTES);
    let report = |phase| {
        COPIES.store(0, Ordering::Relaxed);
        emitter.library_load("Main", &path, phase);
        COPIES.load(Ordering::Relaxed)
    };
    assert_eq!(report(LibraryLoad::Started), 1);
    sink.set_next_stamp(emitter.task().clone(), u32::MAX);
    let at_limit = report(LibraryLoad::Succeeded);
    let closed = report(LibraryLoad::Failed);
    assert_eq!((at_limit, closed), (0, 0));
    assert_eq!(sink.take().len(), 2);
}
