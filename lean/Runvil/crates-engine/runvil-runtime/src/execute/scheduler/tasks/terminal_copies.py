"""Exercise the compiled settlement methods with metered Vec-backed task IDs.
Run with python terminal_copies.py. The arena supplies already-owned paths.
Count explicit cloned components only, excluding provenance and the allocator.
"""
from pathlib import Path
import subprocess
import tempfile

ROOT = next(p.parent for p in Path(__file__).resolve().parents if (p / "lakefile.toml").exists())
SOURCE = ROOT / "crates-engine/runvil-runtime/src/execute/scheduler/tasks.rs"

PROBE = r"""
#![allow(dead_code, unused_imports)]
use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static WORDS: AtomicUsize = AtomicUsize::new(0);
static EVENTS: AtomicUsize = AtomicUsize::new(0);
struct TaskId(Vec<u32>);

impl Clone for TaskId {
    fn clone(&self) -> Self {
        WORDS.fetch_add(self.0.len(), Relaxed);
        Self(self.0.clone())
    }
}

type ChainIndex = usize;
type AbandonReason = u8;
type Provenance = u8;
enum TaskBacking { Chain { chain: usize }, Effect(u64) }
enum Abandoned { Timer(u64), Task { task: TaskId, idle: bool, backing: TaskBacking } }
enum Event { TaskAbandoned { section: String, provenance: u8, task: TaskId, reason: u8 } }
struct Tasks(Vec<Abandoned>);
impl Tasks {
    fn abandon_live(&mut self, _: usize) -> Vec<Abandoned> { std::mem::take(&mut self.0) }
    fn target_of(&self, _: &TaskId) -> Option<&str> { Some("target") }
}

struct Stub(bool);
impl Stub {
    fn emitter(&self) -> &Self { self }
    fn emit(&self, name: &str, build: impl FnOnce(String, Provenance) -> Event) {
        if self.0 {
            let Event::TaskAbandoned { task, .. } = build(name.into(), 1);
            assert_eq!(task.0[0] as usize, EVENTS.fetch_add(1, Relaxed));
        }
    }
    fn discard(&self, _: &TaskId) {}
    fn is_queued(&self, _: usize) -> bool { self.0 }
}
struct Chain { task: TaskId, ctx: Stub }
struct Scheduler { tasks: Tasks, admission: Stub, inboxes: Stub, chains: Vec<Chain> }
impl Scheduler {
    fn abort_subtree(&mut self, _: usize) {}
    fn abort_effect(&mut self, _: u64) {}
    METHODS
}

fn check(collect: bool, idle: bool, issued: bool, queued: bool) {
    const N: usize = 4096;
    const WIDTH: usize = 64;
    let mut s = Scheduler {
        tasks: Tasks((0..N).map(|i| Abandoned::Task {
            task: TaskId(vec![i as u32; WIDTH]), idle, backing: TaskBacking::Chain { chain: 0 },
        }).collect()),
        admission: Stub(queued), inboxes: Stub(false),
        chains: vec![Chain { task: TaskId(vec![0]), ctx: Stub(issued) }],
    };
    WORDS.store(0, Relaxed);
    EVENTS.store(0, Relaxed);
    let leaked = s.finish_owned_tasks(0, 1, collect);
    let events = if issued && !queued { N } else { 0 };
    assert_eq!(EVENTS.load(Relaxed), events);
    assert_eq!(leaked.len(), if collect && !idle { N } else { 0 });
    assert_eq!(WORDS.load(Relaxed), if collect && !idle { events * WIDTH } else { 0 });
}

fn main() {
    for mask in 0..16 {
        check(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0);
    }
}
"""

if __name__ == "__main__":
    src = SOURCE.read_text(encoding="utf8")
    methods = src[src.index("    fn finish_owned_tasks("):src.index("    /// Ends every live task in the arena")]
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "probe.rs"
        path.write_text(PROBE.replace("METHODS", methods.replace("pub(super) fn", "fn")), encoding="utf8")
        binary = path.with_suffix(".exe")
        subprocess.run(["rustc", "--edition=2024", "-O", str(path), "-o", str(binary)], check=True)
        subprocess.run([str(binary)], check=True)
        print("16 terminal copy cases passed.")
