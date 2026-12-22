# `store`

Isolated per-prompt in-memory virtual filesystem shared across fall-through, `jump`, `call`, `tasks.spawn`, and `tasks.fanout` (`execute` allocates a fresh empty `store`). Separate from tool VFS (`--workdir`, `std/*`, `bash/shell`).

## Functions (All 8 Suspend)

- `store.write(path, contents) -> nil` - Creates or overwrites UTF-8 file and missing parent directories.
- `store.append(path, contents) -> nil` - Appends UTF-8 text, creating file and missing parent directories if absent.
- `store.read(path [, start [, end]]) -> string` - Reads full file (preserving internal `\r\n`, stripping only one trailing newline) or inclusive 1-based line range `start..=end`.
- `store.read_numbered(path [, start [, end]]) -> string` - Formats 1-based line range as right-aligned `N| text` lines.
- `store.str_replace(path, old, new) -> nil` - Replaces non-empty `old` occurring **exactly once** (non-overlapping), else fails `anchor`.
- `store.delete(path) -> nil` - Removes a file or empty directory (no-op if absent; non-empty dir fails `directory_not_empty`).
- `store.exists(path) -> bool` - `true` when `path` is an existing file or directory.
- `store.glob(pattern) -> string[]` - Sorted list of matching relative paths (`*` segment and `**` whole-segment wildcards only; trailing `/` matches directories only).

## Paths & Parallel Determinism

- Relative UTF-8 `/` paths `<= 1,024` bytes (no leading `/`, `.`, `..`, `\`, control chars, or Windows device names).
- Concurrent `tasks.spawn` / `tasks.fanout` arms must write disjoint paths (`out/{{ sys.index }}.md`) and never read/glob overlapping paths written by unordered sibling arms, or the Engine aborts immediately with an uncatchable `determinism` error.
