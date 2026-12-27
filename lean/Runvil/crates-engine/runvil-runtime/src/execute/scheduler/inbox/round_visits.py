"""Compile the actual inbox and effect searches with counted iterator visits."""
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = next(p.parent for p in Path(__file__).resolve().parents if (p / "lakefile.toml").exists())
DIR = ROOT / "crates-engine/runvil-runtime/src/execute/scheduler"

PROBE = r"""
#![allow(dead_code)]
use std::cell::Cell;
use std::ops::Index;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct ChainIndex(u32);
impl ChainIndex {
    fn index(self) -> usize { self.0 as usize }
}
type EffectId = u64;
type TaskId = u32;
struct Chain { task: TaskId }
struct Chains(Vec<Chain>);
impl Chains {
    fn iter(&self) -> impl Iterator<Item=(ChainIndex,&Chain)> {
        (0..).map(ChainIndex).zip(&self.0)
    }
}
impl Index<ChainIndex> for Chains {
    type Output = Chain;
    fn index(&self, id: ChainIndex) -> &Chain { &self.0[id.index()] }
}
enum Continuation { Chat {}, ToolVfs }
struct Pending { chain: ChainIndex, resume: Continuation }
struct Map {
    rows: Vec<(EffectId, Option<Pending>)>,
    visits: Cell<usize>,
}
impl Map {
    fn iter(&self) -> impl Iterator<Item=(&EffectId,&Option<Pending>)> {
        self.rows.iter().map(|(k,v)| {self.visits.set(self.visits.get()+1); (k,v)})
    }
}
struct EffectTable { outstanding: Map }
impl EffectTable { EFFECT_QUERY }
struct Scheduler { chains: Chains, effects: EffectTable }
impl Scheduler { INBOX_QUERY }
fn chat(i: u32) -> Option<Pending> { Some(Pending{chain:ChainIndex(i),resume:Continuation::Chat{}}) }
fn main() {
    let chains = Chains((0..1024).map(|i| Chain{task:i%2}).collect());
    let rows = (0..1024).map(|i| (i as u64, if i%2==0 { None }
        else {Some(Pending{chain:ChainIndex(i),resume:Continuation::ToolVfs})})).collect();
    let mut s = Scheduler { chains, effects: EffectTable{outstanding:Map{rows,visits:Cell::new(0)}} };
    assert_eq!(s.inbox_round(&0), None);
    let probes = s.effects.outstanding.visits.replace(0);
    assert!(probes <= 1024, "{probes} effect visits for 1024 outstanding rows");
    s.effects.outstanding.rows.extend([(1024, chat(0)), (1025, chat(11)), (1026, chat(3))]);
    for _ in 0..2 {
        assert_eq!(s.inbox_round(&1), Some((ChainIndex(3),1026)));
        assert!(s.effects.outstanding.visits.replace(0) <= 1027);
        s.effects.outstanding.rows.reverse();
    }
}
"""


def method(file, name):
    src = (DIR / f"{file}.rs").read_text(encoding="utf8")
    body, = re.findall(rf"^    (?:pub\(super\) )?fn {name}\(.*?^    }}", src, re.M | re.S)
    return body.replace("pub(super) ", "").replace("super::EffectId", "EffectId")


if __name__ == "__main__":
    code = PROBE.replace("EFFECT_QUERY", method("effects", "awaited_chats"))
    code = code.replace("INBOX_QUERY", method("inbox", "inbox_round"))
    with tempfile.TemporaryDirectory() as folder:
        src = Path(folder) / "round.rs"
        src.write_text(code, encoding="utf8")
        exe = src.with_suffix(".exe")
        subprocess.run(["rustc", "--edition=2024", "-O", str(src), "-o", str(exe)], check=True)
        subprocess.run([str(exe)], check=True)
        print("Round selection and visit bounds passed.")
