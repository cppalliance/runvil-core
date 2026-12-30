# runvil-harness-journal

Stores Harness history and drives replay over SQLite. The Harness handles prompt parsing and live execution. Append to immutable history, update only metadata, and share earlier records across forks so replay stays linear in history size and ancestor depth. For selective retention, copy to a new database or discard the whole file.
