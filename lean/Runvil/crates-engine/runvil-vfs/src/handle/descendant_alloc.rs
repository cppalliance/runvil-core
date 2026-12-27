//! Compare complete recursive removes on MemoryBackend before and after a change.
//! Build from the repository root with the same Rust version for both runs.
//! rustc --edition 2024 -O --crate-name runvil_vfs --crate-type rlib \
//!   crates-engine/runvil-vfs/src/lib.rs -o target/librunvil_vfs.rlib
//! rustc --edition 2024 -O lean/Runvil/crates-engine/runvil-vfs/src/handle/descendant_alloc.rs \
//!   --extern runvil_vfs=target/librunvil_vfs.rlib -o target/descendant_alloc
//! target/descendant_alloc
//!
//! Excludes fixture creation. Includes backend, claims and policy work. Bytes
//! sum request sizes, including the new size at each reallocation. Counts are
//! observations for this build, not peak memory or a portable threshold.

use runvil_vfs::{MemoryBackend, Origin, VfsError, VfsPath, VfsRef};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static REALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

struct Meter;

#[global_allocator]
static COUNTER: Meter = Meter;

// SAFETY: Forward every request unchanged to System. The atomic increments
// neither allocate nor panic.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(layout.size(), Relaxed);
        // SAFETY: The caller supplied a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: System allocated this block with the given layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        REALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size, Relaxed);
        // SAFETY: The original block came from System and the caller
        // supplied the layout and a valid new size.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

fn main() -> Result<(), VfsError> {
    println!(
        "path handle {} bytes, index {} bytes",
        size_of::<VfsPath>(),
        size_of::<usize>()
    );
    for (width, depth) in [(8192, 0), (512, 1), (1, 512)] {
        let access = VfsRef::new(MemoryBackend::new()).acquire(Origin::new("walk"))?;
        for i in 0..width {
            access.write(&format!("/tree/f{i:06}{}", "/a".repeat(depth)), b"x")?;
        }

        ALLOCS.store(0, Relaxed);
        REALLOCS.store(0, Relaxed);
        BYTES.store(0, Relaxed);
        access.remove("/tree", true)?;
        let (allocs, reallocs, bytes) = (
            ALLOCS.load(Relaxed),
            REALLOCS.load(Relaxed),
            BYTES.load(Relaxed),
        );
        println!(
            "{width} files at depth {depth}, {allocs} allocs, {reallocs} reallocs, {bytes} requested bytes"
        );
        access.close()?;
    }
    Ok(())
}
