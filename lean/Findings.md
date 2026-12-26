# Engine verification findings

**One reproducible defect in the public emitter.** No ordinary Engine run failed in testing. This log covers issues
identified while checking the [Engine contract](../crates-engine/runvil-engine/src/lib.rs).
The [synopsis](Synopsis.md) lists the functions covered. Passing proofs
and tests leave other paths open.

## Replay keys repeat at the per-task limit

**Reproduced in Rust. Low practical urgency.** A replay key
combines a task path with its position in that task's stream of events and
effects. [The allocator](../crates-engine/runvil-engine-types/src/emitter.rs)
uses saturating addition. [The key contract](../crates-engine/runvil-engine-types/src/ids.rs)
uses those positions for ordering and replay.

Counting from one, item 4,294,967,296 gets sequence 4,294,967,295.
Item 4,294,967,297 gets that same sequence. Every subsequent stamp for
the task repeats it. The key alone can no longer distinguish the items.
Other tasks cannot accelerate the collision. See
[`keys_repeat_iff`](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean).

The [reproducer](Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs) created one emitter
with `Emitter::root(EventSink::default(), false)` and repeatedly called
`stamp_effect()` on it. The release build checked every
preceding position without seeding or modifying private state. It printed

```text
Item 4294967296 = Provenance { task: TaskId(ChainId([0])), seq: 4294967295 }
Item 4294967297 = Provenance { task: TaskId(ChainId([0])), seq: 4294967295 }
Same replay key = true
```

The source assumes no run approaches the limit. One path to examine is
repeated [`Run::deliver`](../crates-engine/runvil-runtime/src/execute/run.rs)
before the first step. [Each call stamps an event and queues the text](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs).
[RunLimits](../crates-engine/runvil-runtime/src/execute/params.rs) contains
no cap on the number of these deliveries. The queue itself would be very
large. We have neither run that workload nor proved end-to-end reachability
or downstream data loss. The current behavior is defined saturation.
The defect is loss of uniqueness.

### Proposed stop rule

Permit 4,294,967,295 ordinary stamps per task, numbered 0 through
4,294,967,294. Before issuing the next ordinary stamp, fail the affected
run. Use the root's next key for one final failure event, then close
emission. The root can use 4,294,967,295 for that event even if it has
used its full ordinary allowance.

[Limit.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/Limit.lean) checks this proposal
against the extracted allocator. For every finite interleaving it proves
the exact acceptance limit, uniqueness of the complete key list and
that a failed trace cannot grow. The trace is a proof device. Runtime
enforcement needs no log of past keys.

**Rust still saturates.** Both event and effect allocation need the same
check under the buffer lock. A staged shutdown must prevent further ordinary
emissions, propagate exhaustion through the infallible stamping APIs and
preserve [scheduler teardown](../crates-engine/runvil-runtime/src/execute/scheduler.rs)
and outstanding reply handling. The proposed model assumes a single final
event. It does not verify those shutdown paths.

## Effect and round IDs require space for the next increment

**Proof precondition. No observed failure.** The two run-wide
[`u64` counters](../crates-engine/runvil-runtime/src/execute/scheduler/effects.rs)
use ordinary addition. At 18,446,744,073,709,551,615 a checked increment
cannot succeed. Wrapping arithmetic would take the next counter to zero.
[`counter_boundary`](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Issue.lean)
checks both interpretations. This is a separate limit from replay keys.
We have no evidence of a run exhausting either counter.

## Observations that do not establish defects

* A failed [delivery batch](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Messages.lean)
  still attempts later messages. It reports the first error and retains
  the resulting state. Retrying the whole batch could repeat work.
* The message event returned to the caller and the queued message both
  own text. [The delivery proof](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Deliver.lean)
  counts one explicit clone per incoming body, independent of the backlog.
  This serves two lifetimes. Allocation counts and peak memory remain unmeasured.
* Unsupported translations, opaque callbacks and unproved code are
  [coverage gaps](README.md). They provide no evidence of a runtime failure.

## Reproduce the emitter limit

The [Rust reproducer](Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs)
uses the public root emitter. It drops each stamp after checking it.
This optional test takes several minutes and runs outside the normal suite.
From the worktree root in Bash, use a temporary Cargo package.

```sh
mkdir -p lean/.tools
d=$(mktemp -d lean/.tools/replay.XXXXXXXX)
cp Cargo.lock "$d/"
cat > "$d/Cargo.toml" <<'EOF'
[workspace]
[package]
name = "replay-limit"
version = "0.1.0"
edition = "2024"
[dependencies]
runvil-engine-types = { path = "../../../crates-engine/runvil-engine-types" }
[[bin]]
name = "replay-limit"
path = "../../Runvil/crates-engine/runvil-engine-types/src/replay_limit.rs"
EOF
cargo run --release --manifest-path "$d/Cargo.toml"
```
