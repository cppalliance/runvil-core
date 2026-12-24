# Runvil Journal

Per-run SQLite journal and deterministic replay session for Runvil Hosts.

A Host opens a `Journal` over a local SQLite file (or `:memory:`) and creates a `Session` to record a run, resume an unfinished run, or fork a recorded prefix into a new live run. Each `Journal` opens file-backed SQLite connections in WAL mode with `synchronous = NORMAL` and serializes reader and writer access with async locks.

On a shared `Host`, pass `setup.pack_wrapper(session.pack_wrapper())` to `Harness::new`, then call `session.bind_control(harness.control())?` before running it. This keeps Pack calls and renders in the journal for that execution.

`Session::harness` takes an unwrapped standalone registry and handles both steps. `Session::wrap_packs` is an alternative for a registry dedicated to one session. Combining the two wraps each Pack twice.
