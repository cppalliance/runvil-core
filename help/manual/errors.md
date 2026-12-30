---
summary: Decide which failures Lua can catch and which stop the whole run.
---
# Errors & Catchability

- Caught Engine errors are Lua tables `{ kind, code, message, ... }` (`tostring(err)` returns `message`).
- `pcall`/`xpcall` catch plain Lua errors, synchronous Engine callbacks, and suspending Engine errors, **except** run-fatal errors (`canceled`, `determinism`, `stalled`, `stamp_limit_exceeded`), which never catch.
- Model setup happens outside Lua. If the Harness cannot prepare the broker or fetch the catalog, the run fails before inference, even when `models.infer` or `models.loop` is inside `pcall`. Once setup succeeds, Lua can catch an inference error such as a provider timeout.
- Each task has 4,294,967,295 replay positions for events and effects combined. The next request stops the entire run with `stamp_limit_exceeded` so replay keys stay unique.
