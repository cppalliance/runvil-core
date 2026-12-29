# harness-runner

Drives one prompt run inside a single future, stepping the Engine, performing effects, and recording loop order. It owns no async runtime and refuses to spawn tasks or read files inside the run future. Performers and streaming callbacks run inline on the caller's executor, so blocking stalls every effect and callbacks must never re-enter the Harness. Built-in Packs are reserved and duplicate Pack identifiers are rejected when building the Plugin set.
