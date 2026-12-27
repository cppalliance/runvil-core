//! Standalone debug-build regression for mount cache key copies.
//! From the repository root, using a platform-appropriate output path
//! cargo build --locked -p runvil-vfs
//! rustc --edition=2024 lean/Runvil/crates-engine/runvil-vfs/src/router/mount_alloc.rs \
//!   -L dependency=target/debug/deps --extern runvil_vfs=target/debug/librunvil_vfs.rlib \
//!   -o target/mount_alloc
//! target/mount_alloc

use runvil_vfs::{AcquireContext, ExecId, MemoryBackend, Origin, Vfs, VfsAccess, VfsError, VfsRef};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

const KEY_BYTES: usize = 65_537;
static COPIES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: KeyCounter = KeyCounter;

struct KeyCounter;

// SAFETY: All allocations and deallocations are forwarded unchanged to
// System. The only extra operation is a nonallocating atomic increment.
unsafe impl GlobalAlloc for KeyCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == KEY_BYTES {
            COPIES.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: The caller provides a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: System allocated this block with the supplied layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[derive(Default)]
struct RefuseFirst {
    refused: bool,
    memory: MemoryBackend,
}

impl Vfs for RefuseFirst {
    fn acquire(&mut self, cx: &AcquireContext) -> Result<Box<dyn VfsAccess>, VfsError> {
        if !self.refused {
            self.refused = true;
            return Err(VfsError::Backend {
                message: "retry".into(),
            });
        }
        self.memory.acquire(cx)
    }

    fn release(&mut self, id: ExecId) -> Result<(), VfsError> {
        self.memory.release(id)
    }
}

fn main() -> Result<(), VfsError> {
    let prefix = format!("/{}", "m".repeat(KEY_BYTES - 1));
    let path = format!("{prefix}/file");
    let access = VfsRef::builder()
        .mount(&prefix, RefuseFirst::default())
        .build()
        .acquire(Origin::new("mount copy check"))?;
    let probe = || {
        COPIES.store(0, Ordering::Relaxed);
        let result = access.exists(&path);
        (result, COPIES.load(Ordering::Relaxed))
    };
    let (failure, refused) = probe();
    assert!(matches!(failure, Err(VfsError::Backend { .. })));
    let (first, acquired) = probe();
    let (second, hit) = probe();
    assert!(!first?);
    assert!(!second?);
    assert_eq!((refused, acquired, hit), (0, 1, 0));
    access.close()
}
