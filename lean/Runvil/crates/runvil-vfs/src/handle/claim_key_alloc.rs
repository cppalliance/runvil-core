//! Allocation regression for unused copy and rename destination claim keys.
//! Run on Windows or macOS, where rooted real mounts fold claim keys.
//! Build from the repository root with a platform-appropriate output path.
//! cargo build --locked -p runvil-vfs
//! rustc --edition=2024 lean/Runvil/crates/runvil-vfs/src/handle/claim_key_alloc.rs \
//!   -L dependency=target/debug/deps --extern runvil_vfs=target/debug/librunvil_vfs.rlib \
//!   -o target/claim_key_alloc
//! target/claim_key_alloc

use runvil_vfs::{MemoryBackend, Origin, RealBackend, VfsError, VfsRef};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const SUFFIX_BYTES: usize = 65_537;
static COPIES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: SuffixCounter = SuffixCounter;

struct SuffixCounter;

// SAFETY: Requests are forwarded unchanged to System. Incrementing the
// atomic counter does not allocate.
unsafe impl GlobalAlloc for SuffixCounter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == SUFFIX_BYTES {
            COPIES.fetch_add(1, Relaxed);
        }
        // SAFETY: The caller supplies a valid layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: System allocated this block with the supplied layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    COPIES.store(0, Relaxed);
    let value = f();
    (value, COPIES.load(Relaxed))
}

fn main() -> Result<(), VfsError> {
    if !cfg!(any(windows, target_os = "macos")) {
        println!("Skipped, real mounts do not fold claim keys on this platform.");
        return Ok(());
    }

    // Only the stripped suffix has this exact size. Cross-mount refusals
    // avoid passing the large path to the operating system.
    let suffix = format!("/{}", "x".repeat(SUFFIX_BYTES - 1));
    let to = format!("/Real{suffix}");
    let (_, control) = measure(|| suffix.to_lowercase());
    assert_eq!(
        control, 1,
        "the counter must detect an unchanged lowercase copy"
    );
    let vfs = VfsRef::builder()
        .mount("/", MemoryBackend::new())
        .mount("/Real", RealBackend::rooted(".")?)
        .build();
    let (access, scope) = runvil_vfs::detail::acquire_scope(&vfs, Origin::new("claim key check"))?;

    let (copy, copied) = measure(|| access.copy("/missing", &to));
    let (rename, renamed) = measure(|| access.rename("/missing", &to));
    scope.end();
    let (closed, refused) = measure(|| access.copy("/missing", &to));
    assert!(matches!(copy, Err(VfsError::CrossMount { .. })));
    assert!(matches!(rename, Err(VfsError::CrossMount { .. })));
    assert!(matches!(closed, Err(VfsError::ScopeEnded { .. })));
    assert_eq!((copied, renamed, refused), (0, 0, 0));
    access.close()
}
