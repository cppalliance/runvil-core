# Harness

Crates that drive the Engine, manage effects, and record or replay prompt runs live here. They bridge deterministic prompt execution with caller-supplied services without owning storage formats or provider transports. Application binaries, credential stores, and reusable Host services stay out so the Harness remains executor-independent.

- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
- Deliver every external observation to the Engine through a recorded effect and answer or archived startup metadata. Never supply side-channel recording callbacks or substitute live state during replay.
