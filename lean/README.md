# Checking Runvil with Lean

[Progress and next steps](Progress.md)

Suppose a run withdraws three effects during cancellation. The Harness can
answer them in any order with `EffectAnswer::Dropped`. After two answers,
`run.step()` can still return `Step::Pending` with empty output queues.
The third ID is still owed. A duplicate answer cannot pay that debt.

The [Engine API](../crates-engine/runvil-engine/src/lib.rs) describes this
contract. [Drain.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Drain.lean) checks how five extracted operations
work together. After `orphan_all`, the first `take_step` returns the original
issue queue and every outstanding ID exactly once in increasing order.
For any finite sequence of `Scheduler::resume` calls, which use `arrive`,
a second `take_step` returns two empty queues. The decided result stays
unchanged and `all_answered` returns true exactly when every original ID has
received a reply. [Step.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Step.lean)
connects those calls to the extracted `step` and `end` decisions. Starting
in the ending phase with outstanding work, the second step returns `Done`
exactly when the replies cover every original ID. The trace assumes only
replies intervene between those steps.
[Run.lean](Runvil/crates-engine/runvil-runtime/src/execute/Run.lean)
lifts this result to the public `Run::step` and `Run::resume` wrappers.
The [Rust regression test](../crates-engine/runvil-runtime/src/execute/tests/parallel_tool_calls-withdrawn.rs)
exercises the public loop with partial answers.

See the [findings log](Findings.md) for counter limits and their practical impact.
See the [file-by-file synopsis](Synopsis.md) for the exact scope of each
proof, Rust source, adapter and supporting file.

[History.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/History.lean) follows arbitrary finite sequences
of successful extracted calls. Joining the effects returned by successive
polls with the remaining queue reconstructs every issued record in order,
including its payload and provenance. After an effect is answered, another
reply cannot resume its continuation. After withdrawal, its tool access
cannot be used to queue a new file operation.

[ApplyAnswer.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/ApplyAnswer.lean) connects `resume`
to the extracted answer handler. For example, a file receipt removes the
tool’s file request without delivering a second Lua reply. A determinism
failure reaches the scheduler’s error path. The decisions of the storage,
model, tool and timer callbacks are parameters to these proofs.

[Join.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Join.lean) checks a caller waiting
on several tasks. An invalid entry anywhere in the list prevents consumption
of an earlier result. A valid wait selects in caller order. A ready task
beats even a canceled timeout. Only when no task is ready does the scheduler
check the separate timer ID. A pending timer follows all tasks in the parked
list and the nonempty task wait releases the caller’s slot.

[Start.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Start.lean) checks the startup gate.
For example, if the root declares version zero but a linked prompt omits
its version, startup returns the missing declaration error for that prompt,
even if the context also has a refusal. The proof covers the root and the
values returned by `linked()`. It assumes the parsed metadata and tracks
error constructor arguments without checking the rendered message.

[Deliver.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Deliver.lean) tracks the text owned by
the returned event and the text kept for the next step. The proof counts
explicit payload clones and copied UTF-8 bytes for accepted deliveries.
Refused deliveries retain the original text without cloning it.
Adding a second clone or
queuing the copy in place of the original breaks the proof. Heap usage,
vector growth and the work inside callbacks need separate evidence.

[Messages.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Messages.lean) checks a delivery batch.
If the handler fails on the second of three messages, the third is still
attempted on the state left by the second. The first failure is returned.
A failed batch can therefore have applied work.
[Routing.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/inbox/Routing.lean) checks the individual
delivery callback separately. It gives readers priority over chats.
Interrupting a chat withdraws its effect even if the answer slot refuses
the arrival. A refused answer adds no ready turn.

[Limit.lean](Runvil/crates-engine/runvil-engine-types/src/emitter/Limit.lean) proves that the extracted Rust
stamp guard implements the per-task limit, including one distinct failure
key and permanent closure. [Finished.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Finished.lean)
checks that exhaustion wins over success or cancellation at the final
result gate. The [regression tests](../crates-engine/runvil-runtime/src/execute/tests/provenance-exhaustion.rs)
exercise the surrounding run loop and withdrawal behavior.

## Run the checks

Install [cargo-nextest](https://nexte.st/docs/installation/) and
[Elan](https://lean-lang.org/getting-started/) or put the pinned
[Lean toolchain](lean-toolchain) on PATH alongside cargo-nextest.
From the repository root run

```sh
cargo xtask verify
cargo xtask verify --full
```

The first command runs all workspace tests with all features, builds the
proofs incrementally and runs the shared traces. The second also checks
[Rust extraction](#check-the-link-to-rust) before the Lean build and
replays the proofs in a fresh kernel afterward. On Windows only extraction
runs in the default WSL distribution. Install its prerequisites there.
Both commands stop at the first failure. Fix the reported step and rerun
the same command. Neither command updates checked-in proof definitions.

For just the Lean checks, run the following from `lean/`. The Lean project
has no external package dependencies.

```sh
lake build
lake test
```

The build checks the theorems and [audits their dependencies](Runvil.lean).
It also checks that every public theorem with a source declaration in the
imported Runvil modules appears in the audit. Structure projections and
generated equations without source declarations are excluded.
It rejects unexpected axioms, including `sorryAx`, and treats warnings as
errors. Only `propext`, `Classical.choice` and `Quot.sound` are allowed.
The test replays the shared effect trace. To replay the proof dependencies
in a fresh Lean kernel or to run both Rust regression tests, use

```sh
lake env leanchecker --fresh Runvil
cargo nextest run --locked -p runvil-runtime -E 'test(effect_table_matches_the_shared_lean_trace) | test(the_step_that_decides_the_run_withdraws_every_outstanding_effect)'
```

### Check the link to Rust

On x86-64 Linux or Ubuntu under WSL, with rustup, a native toolchain,
Python 3.11 or later, curl, tar and zstd installed, run

```sh
bash check-extraction.sh
```

The script installs `nightly-2026-11-25` alongside the default Rust toolchain
and checks the SHA-256 digest of [cargo-hax 0.5.1](https://github.com/pereq-dev/hax/releases/tag/cargo-hax-v0.5.1).
hax manages Charon and Aeneas. Each adapter selects functions from the
locked Rust workspace. When lifecycle function pointers block Aeneas,
[StepChain.lean](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/StepChain.lean) uses the compiled
Charon control flow directly. Its adapter maps calls to observations and
checks local data sources. VM results and callee behavior remain inputs.
The runner compares the adapted output with the
checked-in definitions. CI runs this comparison before the Lean build.
With the pinned tools on PATH, `python3 -B extract.py` skips the bootstrap.
The JSON publication check uses Python's `tomllib` and the locked vendored
Lua sources in Cargo's registry cache populated by the build.

To inspect one change, run `bash check-extraction.sh --only resume`.
After an intentional Rust change, add `--write` to update the generated
definitions, review the diff and run the checks again. A failed check
without `--write` leaves the proof files unchanged. With `--write`, earlier
adapters may have written their files before a later failure.

## Can a Rust change leave a proof out of date?

Yes. The [CI filter](../.github/workflows/ci.yml) skips Lean on Rust-only
changes. Run `cargo xtask verify --full` after an Engine change. A comparison
can show a generated diff or stop at a guard that needs review. Neither
`--write` nor fresh kernel replay updates a handwritten assumption.

Two checks in temporary Rust copies illustrate the boundary.

* Swapping the withdrawn and unknown reply branches changed the extracted
  [resume](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/Resume.lean)
  definition and broke both routing proofs.
* Adding a Windows-only map clone to `SlotCounts::count_at` left the Linux
  [counter extraction](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Sparse.lean)
  unchanged. The [Windows allocation probe](Findings.md) with 4,096 blocked
  nested spawns went from 84 to 688,212 requested bytes. This was a deliberate
  test change, absent from the checked-in Rust.

For a rewrite, trace the changed helpers through the [synopsis](Synopsis.md).
Check the caller's guarantee on affected platforms, including features and
callbacks outside extraction. Try a violation in a temporary copy and identify
which comparison, proof or Rust test catches it.

## Read the evidence

* **Extracted definitions** come from Rust via hax, Charon, Aeneas and local
  Python adapters. Lean checks theorems about those adapted definitions.
  The compiler, translators, adapters and contracts for library operations
  remain trusted. The adapters model successful allocation, map iteration
  and updates, vector operations and opaque payloads. The Markdown and VFS
  proofs use 64-bit `usize`.
* **Handwritten models** describe effect histories, admission and scheduler
  behavior. Some theorems explicitly connect them to extracted definitions,
  including `issue_refines`, `arrive_refines` and `poll_refines`. Model-only
  results depend on the Rust code following the modeled transitions.
* **Tests** check examples against real Rust. [Trace.lean](Trace.lean)
  and the Rust unit test read [the same input](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/traces.txt).
  A line such as `step 0,1 1 false` expects issues 0 and 1, withdrawal 1
  and at least one answer pending. Use `-` for an empty queue.

[Counter capacity](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Capacity.lean)
uses extracted stamp and chain limits to discharge the table's arithmetic
preconditions. [Provenance](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/Provenance.lean)
matches grants to effects under serialized calls, stable chain ownership
and the checked writer routes. After the first exhaustion, further polls
can only drain the existing backlog in order. The round bound requires the
same history at the ready loop. A Harness that never answers can keep a run
pending indefinitely.

The startup proof combines the extracted role list and version checks with
a model of the requirements gates. Source checks flag edits for review.
The ready loop covers every finite execution with independent cancellation
reads. It leaves individual chain execution, task settlement, shared
emitter operations, scope closure and other callbacks as inputs. The teardown
proof projects chain state onto unread messages and access handles. Its
[join pass](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/TeardownJoins.lean)
covers calls through the scope handle. [Clock retention](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/TeardownClocks.lean)
checks direct owners under serialized joins, given the handle upgrade results.
For the Plugin registry, hax supplies the
built-in names. A separate adapter checks and translates the insertion body
directly because Aeneas cannot handle the factory trait object. The Lua VM,
external I/O and the remaining callback implementations still need coverage.

## Add another crate

Mirror the source path under `Runvil/`, including the crate group, crate
name and `src`. For example, `crates-engine/runvil-markdown/src/selector.rs`
maps to [Selector.lean](Runvil/crates-engine/runvil-markdown/src/Selector.lean).
A source file with several proofs can have a directory named for its stem,
as with [effects/](Runvil/crates-engine/runvil-runtime/src/execute/scheduler/effects/). Quote hyphenated names in imports.

```lean
import Runvil.«crates-engine».«runvil-markdown».src.Selector
```

Put an `extract_*.py` adapter beside its target when extracting Rust.
[extract.py](extract.py) discovers it and derives the Rust crate from its
path. Register the module and its public guarantees in [Runvil.lean](Runvil.lean)
and add a row to the [synopsis](Synopsis.md).
