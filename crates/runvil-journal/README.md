# Runvil Journal

Per-run SQLite journal and deterministic replay session for Runvil Hosts.

A Host opens a `Journal` over a local SQLite file (or `:memory:`) and creates a `Session` to record a run, resume an unfinished run, or fork a recorded prefix into a new live run. Each `Journal` opens file-backed SQLite connections in WAL mode with `synchronous = NORMAL` and serializes reader and writer access with async locks.
