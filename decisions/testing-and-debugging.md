# Testing and debugging: design decisions

## Control effects rather than scheduling threads

The owner's rule: "tokio is not allowed anywhere in the engine". Tests need only the serial driver, because the Engine leaves the order and the timing of effects to whoever answers them.

A test can postpone replies, vary their order and answer timers immediately. The script must fail both on an unexpected round and on unused replies: a missing model call is as significant as an extra one. An empty script proves that execution stayed offline. Repeating replies are useful for benchmarks, where the number of iterations is deliberately variable.

## Keep test dependencies local

A shared test crate would have to depend on every implementation it exercises. Local helpers keep those boundaries intact. Benches and sibling tests need an explicit test feature because they compile the library without its unit-test configuration.

A re-export made for a test grows a public surface that is hard to shrink later, because removing a public item breaks the crates that depend on it. The owner's rule: "I want ZERO public API surface growth just for tests."

The facade re-exports items of the internal crates, so those crates test behavior. The facade's suite contains a test only when it checks something beyond what an internal test or the facade's checked-in API listing covers. The owner's rule: "If it's not doing us any good, we should remove it, because all that does is create a tax on the vibe coding."

A public scripted broker would be test API that only the Harness's own tests use, so the Harness leaves it out. `OfflineBroker` is public because Hosts use it, and the tests use it because it is there.

## Determinism depends on what the test controls

The Engine crates name and remove their temp folders through their own test support because the `tempfile` crate depends on the entropy crates `fastrand` and `getrandom`, and the Engine crates exclude entropy crates even as transitive dependencies.

Some async tests run with tokio's clock paused: including tests of the Harness runner and model client. A test that uses a real socket, a subprocess, or an operating-system thread waits in real time, because paused time with real sockets fires the timeouts of the code under test early.

Inspect the tools actually sent in a model request. A source scan can find a declaration even when the prompt never offers that tool.

## Exercise the real boundary

Whole prompt fixtures catch interactions between constructs that isolated examples miss. Parsing every valid fixture also catches documents silently omitted by hand-written test lists.

The `test-support` feature of `runvil-plugin` exports a helper for one test call, which owns a tool id, a fresh in-memory file system, and an origin, and lends a `ToolContext`. The files of that context perform each request on that file system themselves and answer it at once, and they are a test's one way to it. The Rust Plugin `plugin-mcp` uses it. It exists because the dependency rules refuse a `plugin-*` crate that names the facade or the file-system crate.

Exercise both linked and dynamic entry points. Count loads, attachments, executions and Pack instances separately: a shared load can hide duplicate starts or a missing cleanup. Retaining a report must not keep the library loaded.

## Debug without changing replay

A fork inherits the prompt's logical start so it observes the same time. Wall time excludes editing between runs. Breakpoints target live records and wait for a safe boundary across tasks. Inspect the prefix before cancellation cleanup, not the last recorded event. See [journal replay](harness-and-host.md#a-journal-session-uses-the-ordinary-harness).

Model debug events are opt-in because a failure summary can expose the full prompt even when the broker returned no exchange. Keep operational diagnostics in tracing so the Host chooses how to collect them without changing the replay record.
