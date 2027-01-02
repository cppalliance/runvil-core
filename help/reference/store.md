---
summary: Share in-memory files across tasks in one prompt, separate from tool files.
---
# `store`

An in-memory filesystem shared by sections, calls and tasks in one prompt. Each `execute` starts with an empty store. Tools such as `std/read` use a separate filesystem. All eight store operations suspend.

Use relative UTF-8 paths up to 1,024 bytes with `/` separators. Avoid leading slashes, `.` or `..` segments, backslashes, control characters and Windows device names. The journal can save and inspect a virtual file such as `CONIN$.txt`, but export to disk rejects that name on every platform.

## Read and edit

- `store.write(path, text)` overwrites. `store.append(path, text)` adds UTF-8 text at the end. Both create missing files and parents.
- `store.read(path)` preserves all line endings, including the last. `store.read(path, start [, end])` selects 1-based inclusive lines, keeping internal separators and dropping the final line terminator. Starting past the end returns `""`.
- `store.read_numbered(path [, start [, end]])` prefixes lines with right-aligned numbers like `2| text`.
- `store.str_replace(path, old, new)` requires one non-overlapping match for nonempty `old` or raises `anchor`.
- `store.delete(path)` removes a file or empty directory. Missing paths are harmless. A nonempty directory raises `directory_not_empty`.
- `store.exists(path)` tests for a file or directory.

## Find files

`store.glob(pattern)` returns paths in lexical order. The 1,024-byte limit counts the pattern as written, including a trailing slash. Use `*` within a segment or `**` as a whole segment for zero or more levels. A trailing slash selects only directories and is omitted from results. Other patterns select only files.

`*.rs` selects root files, `**/*.rs` includes nested files and `**/*.{rs,toml}` includes both extensions. Use separate patterns for paths such as `src/a` and `tests/b` instead of `{src/a,tests/b}`. Migration: `?` now matches one byte, `[ab]` matches either letter and braces select alternatives. Use `[?]`, `[[]`, `[{]` and `[*]` for literal punctuation. Use `*` instead of `?` for a name that may contain multibyte characters.

## Parallel writes

Give each fanout worker a distinct path. Lua strings use concatenation or formatting for variables.

```lua
local path = "out/" .. sys.index .. ".md"
store.write(path, item)
return path
```

For string items, collect these paths from `r.text` in fanout result order. A glob would put `10.md` before `2.md`. Reading, listing or writing a sibling's path while its writes are unordered causes an uncatchable `determinism` error.
