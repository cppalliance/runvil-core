# Engine verification findings

**No failing ordinary run has been reproduced.** This log covers issues
identified while checking the [Engine contract](../crates-engine/runvil-engine/src/lib.rs).
The [synopsis](Synopsis.md) lists the functions covered. Passing proofs
and tests leave other paths open.

## Replay keys can repeat at the per-task limit

**Confirmed arithmetic behavior. Low practical urgency.** A replay key
combines a task path with its position in that task's stream of events and
effects. [The allocator](../crates-engine/runvil-engine-types/src/emitter.rs)
uses saturating addition. [The key contract](../crates-engine/runvil-engine-types/src/ids.rs)
uses those positions for ordering and replay.

Counting from one, item 4,294,967,296 gets sequence 4,294,967,295.
Item 4,294,967,297 gets that same sequence. Every subsequent stamp for
the task repeats it. The key alone can no longer distinguish the items.
Other tasks cannot accelerate the collision. See
[`keys_repeat_iff`](Runvil/crates-engine/runvil-engine-types/src/Emitter.lean).

The source assumes no run approaches the limit. One path to examine is
repeated [`Run::deliver`](../crates-engine/runvil-runtime/src/execute/run.rs)
before the first step. [Each call stamps an event and queues the text](../crates-engine/runvil-runtime/src/execute/scheduler/inbox.rs).
[RunLimits](../crates-engine/runvil-runtime/src/execute/params.rs) contains
no cap on the number of these deliveries. The queue itself would be very
large. We have neither run that workload nor proved end-to-end reachability
or downstream data loss. If unique keys are mandatory for every accepted
input, enforce a limit before reuse or define an exhaustion error.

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
  own text. A copy serves those two lifetimes. No unnecessary allocation
  or leak was demonstrated.
* Unsupported translations, opaque callbacks and unproved code are
  [coverage gaps](README.md). They provide no evidence of a runtime failure.
