# runvil-harness-journal

Stores Harness history and drives replay over SQLite. The Harness parses prompts and executes live work. Forks share immutable history; only metadata may change, so retain selected history by copying it to a new file. Keep work linear in the selected history and ancestor depth: read only the requested range and what you need to locate and validate its boundaries.
