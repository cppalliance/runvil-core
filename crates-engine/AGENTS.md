# Engine

- In Engine crates, say "the caller", never Host; mention Harness only to assign responsibility.
- Report every failure through the universal error type, with each new error code in its own hundreds family.
- JSON that reaches a recorder or replay comparison round-trips exactly with sorted keys and finite numbers.
