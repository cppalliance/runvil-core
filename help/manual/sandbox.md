---
summary: Check which Lua libraries are available and how replay changes iteration and randomness.
---
# Lua 5.5 Sandbox

Runvil loads `string`, `table`, `math` and `utf8`. The sandbox omits `io`, `os`, `package`, `debug` and `coroutine`.

To keep replay deterministic, Runvil changes these Lua functions.

- By default, `pairs` and `next` visit positive integer keys first in ascending order, then booleans, other numbers and strings. A custom `__pairs` overrides the order for `pairs`.
- `table.sort` uses a stable merge sort so equal elements keep their input order. On tables with default length, `table.sort` and `table.concat` measure from index 1 up to the first nil.
- `math.random` starts from the run seed and section entry ID (`sys.id`).
- `tostring` and `string.format` omit memory addresses. The `%p` format raises an error.
- `setmetatable` rejects `__gc` and `__mode`, and attached metatables reject setting either field.
