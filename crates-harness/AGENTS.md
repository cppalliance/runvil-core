# Harness

Crates that drive the Engine, manage effects, and record or replay prompt runs live here. They bridge deterministic prompt execution with caller-supplied services without owning storage formats or provider transports. Use shared Plugin installation and let the caller supply services and execution. Keep recording in the journal adapter and integration dependencies in tests for the ABI fixture.

- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
- Deliver every external observation to the Engine through a recorded effect and answer or archived startup metadata. Never supply side-channel recording callbacks or substitute live state during replay.
