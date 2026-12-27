"""Compile the two Rust reply methods with counted path clones and stand-in services."""
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = next(p.parent for p in Path(__file__).resolve().parents if (p / "lakefile.toml").exists())
DIR = ROOT / "crates-engine/runvil-runtime/src/execute/scheduler"

PROBE = r"""
#![allow(dead_code)]
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
static WORDS: AtomicUsize = AtomicUsize::new(0);
#[derive(PartialEq)]
struct TaskId(Vec<u32>);
impl Clone for TaskId {
    fn clone(&self) -> Self {
        WORDS.fetch_add(self.0.len(), Relaxed);
        Self(self.0.clone())
    }
}
fn main_task() -> &'static TaskId {
    static MAIN: TaskId = TaskId(Vec::new());
    &MAIN
}
type ChainIndex = usize;
type Result<T> = std::result::Result<T, &'static str>;
mod error {
    pub fn make_lua_runtime_error(_: &str) -> &'static str { "main" }
    pub fn make_internal_error(_: &str) -> &'static str { "missing" }
}
enum Answer { JoinAny(TaskId), Reply(String) }
struct Chain { task: TaskId, waits: bool }
impl Chain {
    fn end_wait_for(&mut self, task: &TaskId) -> bool {
        assert_eq!(task.0.len(), 64);
        std::mem::take(&mut self.waits)
    }
}
struct Chains([Chain; 2]);
impl std::ops::Deref for Chains {
    type Target = [Chain; 2];
    fn deref(&self) -> &Self::Target { &self.0 }
}
impl std::ops::DerefMut for Chains {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.0 }
}
impl Chains {
    fn end_wait_for_chain(&mut self, owner: usize, child: usize) -> bool {
        assert_eq!((owner, child), (0, 1));
        let [a, b] = &mut self.0;
        a.end_wait_for(&b.task)
    }
}
struct Tasks(Option<usize>, bool);
impl Tasks {
    fn reply(&mut self, _: &TaskId, _: String, _: Option<&()>) -> Option<usize> { self.0 }
    fn idle(&mut self, _: &TaskId) { self.1 = true; }
}
struct Inbox(bool);
impl Inbox {
    fn pop(&mut self, _: &TaskId) -> Option<String> { self.0.then(String::new) }
}
struct Scheduler {
    chains: Chains, tasks: Tasks, scope: Option<()>, inboxes: Inbox,
    fail: bool, deliveries: usize, parked: bool,
}
impl Scheduler {
    fn answer_inline(&mut self, _: usize, answer: Result<Answer>) -> Result<()> { answer.map(drop) }
    fn deliver(&mut self, task: TaskId) -> TaskId {
        self.deliveries += 1;
        assert!(task == self.chains[1].task);
        task
    }
    fn wake_from_wait(&mut self, _: usize, _: Result<Answer>) -> Result<()> {
        if self.fail { Err("wake") } else { Ok(()) }
    }
    fn park_on_inbox(&mut self, _: usize) { self.parked = true; }
    fn close_past_idle_cap(&mut self, id: ChainIndex) { assert!(self.parked); assert_eq!(id, 1); }
    METHODS
}
fn main() {
    for mask in 0..32 {
        let (main, missing, waits, fail, queued) =
            (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0, mask & 8 != 0, mask & 16 != 0);
        let mut s = Scheduler {
            chains: Chains([Chain { task: TaskId(vec![]), waits },
                            Chain { task: TaskId(vec![1; 64]), waits: false }]),
            tasks: Tasks((!missing).then_some(0), false), scope: None, inboxes: Inbox(queued),
            fail, deliveries: 0, parked: false,
        };
        WORDS.store(0, Relaxed);
        let result = s.dispatch_reply(usize::from(!main), String::new());
        let delivered = !main && !missing && waits;
        let idle = !main && !missing && !(delivered && fail) && !queued;
        assert_eq!(result.is_ok(), !main && !missing && !(delivered && fail));
        assert_eq!(s.deliveries, usize::from(delivered));
        assert_eq!((s.parked, s.tasks.1), (idle, idle));
        assert_eq!(WORDS.load(Relaxed), s.deliveries * 64, "mask {mask}");
    }
}
"""

if __name__ == "__main__":
    methods = []
    for file, label in [("inbox", "dispatch_reply"), ("tasks", "wake_waiter")]:
        src = (DIR / f"{file}.rs").read_text(encoding="utf8")
        method, = re.findall(rf"^    pub\(super\) fn {label}\(.*?^    }}", src, flags=re.M | re.S)
        methods.append(method.replace("pub(super) fn", "fn"))
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "reply.rs"
        path.write_text(PROBE.replace("METHODS", "\n".join(methods)), encoding="utf8")
        binary = path.with_suffix(".exe")
        subprocess.run(["rustc", "--edition=2024", "-O", str(path), "-o", str(binary)], check=True)
        subprocess.run([str(binary)], check=True)
        print("32 reply copy cases passed.")
