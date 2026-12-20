# Runvil Journal

Per-run SQLite journal and deterministic replay session for Runvil Hosts.

A Host opens a `Journal` over a local SQLite file (or `:memory:`) and creates a `Session` to record a run, resume an unfinished run, or fork a recorded prefix into a new live run. Each `Journal` runs SQLite on a dedicated writer thread in WAL mode so Tokio tasks never block on disk I/O.
