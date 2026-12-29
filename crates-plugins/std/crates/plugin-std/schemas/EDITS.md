# Definition edits

Each file in this directory except `dir.json` is Cursor's definition of the tool named by its `wire_name`, snapshot on 2026-10-27. Everything in such a file is Cursor's text except the edits below, each made because the line describes behavior this Pack does not have. `dir.json` is this crate's own.

## read.json

- Replaced the opening claims about access to any file and assumptions about supplied paths. Read operates on text and PDFs in the run's filesystem. Missing files fail. The opening now also explains PDF conversion.
- Distinguished the size message for an oversized selection from whole-file refusals.
- Removed `Image Support` and the paragraph explaining how images are returned. This build reads text and PDFs (converted to Markdown via `pdfmd`), not images.
- Removed `Results are returned using cat -n format, with line numbers starting at 1`. The description now states the format Read really uses: a six-wide right-aligned number and a pipe on every 10th line (with no prefix on lines in between) and `... N lines not shown ...` markers for omitted lines, where the number and the pipe are metadata and not part of the file.
- Removed `Any lines longer than 2000 characters will be truncated`. Read never truncates individual lines; instead, any request whose selected content exceeds `{char_cap}` characters is refused with the file's byte size, matching Cursor's actual behavior.
- Documented mounted paths, link boundaries and binary refusals. Whole files and PDFs are limited to `{file_ceiling}` bytes. Explicit text ranges use bounded reads and retain the character limit. Both placeholders come from the constants the code enforces.
- The `offset` and `limit` types are `integer`, where Cursor's were `number`, because a line count is whole.
- The `offset` text now says that 1 is the first line, that 0 reads as 1, and that a negative value counts back from the end with -1 as the last line.

## write.json

- Cursor's `Write` description, which is about creating or overwriting a file. Reworded to name `StrReplace` for targeted changes and to require a read before overwriting, matching Cursor's own guidance. The parameters, their types, and the `required` list are Cursor's.
- The reason the text gives for that read is that the model then knows what the write replaces. The text does not say that the read protects a change, because a write also replaces a change that another task made after the read.
- Added a `Usage` list that states what Write does: the directories on the way to the file are created, `contents` is written exactly as given and holds at most `{write_limit}` bytes, a path that names a directory fails, and the calls in one response that change files run one after another in the order listed. The placeholder is filled when the definition is built, from the SDK's limit on one write, which the code enforces, so the text and the limit cannot drift apart.

## replace.json

- Cursor's `StrReplace` definition. The wording is ours; the parameters, their types, and the `required` list are Cursor's.
- Added a `Usage` list that states what StrReplace does: `old_string` is matched exactly, and the line number and the pipe that Read shows are not part of the file; a call fails with the count when `old_string` does not occur exactly once, and with `replace_all` the call needs at least one occurrence; where occurrences overlap, a call without `replace_all` fails and a call with it replaces the ones that do not overlap, from the start of the file; only UTF-8 text is edited, a file over `{file_ceiling}` bytes is refused, and so is an edit that would leave the file with more than `{write_limit}` bytes; and the calls in one response that change files run one after another in the order listed. The two placeholders are filled when the definition is built, from the constants the code enforces, so the text and the limits cannot drift apart.

## rm.json

- Cursor's `Delete` description and schema, with two additions to the description.
- `The path is a directory` joined the list of failures, because Delete removes a file and refuses a directory.
- Added a `Usage` list that states that a link is deleted as a link, so what it leads to stays, and that the calls in one response that change files run one after another in the order listed.

## glob.json

- The `target_directory` description's default, `Cursor workspace root`, became `the run's filesystem root`.

## dir.json

- This file is new. It is not a Cursor snapshot, so none of its text is Cursor's. Cursor's counterpart, `LS`, is deprecated and gated behind a setting, so the wire name is `ListDir` rather than Cursor's. The two parameters, `target_directory` and `ignore_globs`, keep the names `LS` uses.
- The description states what this Pack's tool does: a bullet tree with directories ending in `/`, one byte-ordered list for files and directories, a breadth-first walk that stops at `{body_cap}` bytes with a note, `.git` skipped and every other dotfile listed, links listed and not entered, an entry whose name holds a control character left out and counted in a note, and `ignore_globs` matching at any depth. The placeholder is filled when the definition is built, from the constant the code enforces, so the text and the limit cannot drift apart.
- Dropped from `LS`: the extension-count summaries, the 5-second timeout, the terminal-log special case, and the `Error listing directory:` prefix.

## grep.json

- The parameter set is now Cursor's bundle schema plus `literal`: `pattern`, `path`, `glob`, `output_mode`, `-B`, `-A`, `-C`, `-i`, `type`, `head_limit`, `offset`, `multiline`, and `literal`, in that order. The hyphenated names are kept and no alias is added.
- Deleted `-n` and `context`. `-n` is gone because Grep always shows line numbers, and a call that still passes `-n: true` is accepted while any other `-n` value is refused. `-C` now takes the text `context` had, "Number of lines to show before and after each match. Requires output_mode: "content", ignored otherwise.", and `context` is refused as an undeclared key.
- Added `literal`, a boolean that defaults to false: the pattern is matched as plain text, so a pattern such as `foo(` needs no escape.
- `output_mode` keeps Cursor's default, `content`, and Cursor's enum. Its text does not mention `-n`.
- `head_limit` has no default and `"minimum": 0`. Cursor's text says it defaults to 250 and that 0 is unlimited, and this one says that 0 means no limit and so does leaving it out. Its text says it counts matching lines in `content` mode, files in `files_with_matches`, and file rows in `count`.
- `path` reads `File or directory to search in, as an absolute path. Defaults to the run's filesystem root.`, where Cursor's text says `Cursor workspace root`.
- `glob` reads `Glob pattern to filter files, for example "*.js" or "**/*.tsx". Only * and ** are special, and matching is case-sensitive. A pattern that does not start with "/" is matched at any depth. A pattern that starts with "/" is a full path.`, because `{ts,tsx}` and the other shell forms are not special in this Pack's matcher.
- The description is new and states what this Pack's Grep does: Rust regex syntax with no look-around and no back-references, and how to escape or set `literal`; path order, the order Glob uses; output that stops at `{body_cap}` bytes; at most 100000 files considered; a file over `{file_ceiling}` bytes not searched; binary files, symbolic links, over-size files, and unreadable entries skipped and counted in the result; only entries named `.git` skipped, with `.gitignore` rules not applied, so `target/` and `node_modules/` are searched when they lie under `path`; the `N:` and `N-` line prefixes and that `N` is the number Read shows; a line over 1000 bytes shown as a window around its first match; and that paths are absolute and work as the `path` argument of the other file tools. The two placeholders are filled when the definition is built, from the constants the code enforces, so the text and the limits cannot drift apart.
- The description names neither `rg` nor the `Shell` tool.
