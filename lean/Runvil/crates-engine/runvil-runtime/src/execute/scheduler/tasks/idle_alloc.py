"""Run with python idle_alloc.py. Use the current selector over an arena
of two-component stand-in IDs and a shared owner. Counts are allocation
and reallocation requests after setup, not peak or production byte bounds.
"""
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = next(p.parent for p in Path(__file__).resolve().parents if (p / "lakefile.toml").exists())
TASKS = ROOT / "crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs"

PROBE = r"""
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

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};
type TaskId = Vec<u32>;
type ChainIndex = u32;
#[allow(dead_code)]
enum EntryState {
    Running,
    Idle { since: u64 },
}
impl EntryState {
    fn is_live(&self) -> bool {
        true
    }
}
struct Entry {
    state: EntryState,
    owner: ChainIndex,
}
struct Arena {
    entries: BTreeMap<TaskId, Entry>,
}
impl Arena {
    SELECTOR
}
fn main() {
    let n: u32 = 8192;
    let a = Arena {
        entries: (0..n)
            .map(|i| {
                (
                    vec![0, i],
                    Entry {
                        state: EntryState::Idle { since: i as u64 },
                        owner: 0,
                    },
                )
            })
            .collect(),
    };
    let except = vec![0, n - 1];
    let root = vec![0];
    for count in [n, n - 1] {
        ALLOCS.store(0, Relaxed);
        REALLOCS.store(0, Relaxed);
        BYTES.store(0, Relaxed);
        let result = std::hint::black_box(&a).idle_longest_past(
            NonZeroUsize::new(count as usize).unwrap(),
            &except,
            |_| Cow::Borrowed(&root),
        );
        let summary = (
            ALLOCS.load(Relaxed),
            REALLOCS.load(Relaxed),
            BYTES.load(Relaxed),
        );
        if count == n {
            assert_eq!(result, None);
            assert_eq!(summary, (0, 0, 0));
        } else {
            assert_eq!(result, Some(vec![0, 0]));
            assert!(summary.0 > 0, "positive control failed");
        }
        println!("{count} -> {result:?} {summary:?}");
    }
}
"""


def main():
    selector, = re.findall(r"^    pub\(super\) fn idle_longest_past\b.*?^    }",
                           TASKS.read_text(encoding="utf-8"), flags=re.M | re.S)
    with tempfile.TemporaryDirectory() as tmp:
        source = Path(tmp) / "idle_alloc.rs"
        source.write_text(PROBE.replace("SELECTOR", selector.replace("pub(super) fn", "fn")), encoding="utf-8")
        subprocess.run(["rustc", "--edition=2024", "-O", source], cwd=tmp, check=True)
        subprocess.run([str(Path(tmp) / "idle_alloc")], cwd=tmp, check=True)


if __name__ == "__main__":
    main()
