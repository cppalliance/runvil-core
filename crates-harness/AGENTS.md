# Harness

Crates that drive the Engine, manage effects, and record or replay prompt runs live here. They bridge deterministic prompt execution with caller-supplied services without owning storage formats or provider transports. Check fresh assignments against the entry prompt before preparing a run. Use shared Plugin installation and let the caller supply services and execution. Keep archive formats in the journal adapter and integration dependencies in tests for the ABI fixture.

- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
- Record in order before continuing. Verify the recorded prefix before checking live assignments. Rebind outstanding renders and inference requests before dispatch. Keep the original request separate from the live attempt.
- Deliver every external observation to the Engine through a recorded effect and answer or archived startup metadata. Never supply side-channel recording callbacks or substitute live state during replay.
