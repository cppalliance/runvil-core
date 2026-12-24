# Prompt loader

This crate loads a Markdown prompt into a ready-to-run tree of frontmatter, sections, and compiled Lua code, and it reports each failure with a classified error. Every Lua fence in the body compiles here, so a loaded prompt cannot fail on a syntax error partway through a run. The frontmatter's `args` key declares the one JSON object a caller passes the prompt, and the crate checks a caller's arguments against that declaration for the executor. The `title` and `annotations` keys describe the prompt for publishing it as a tool, and the Engine reads neither. The crate does no execution.

`Prompt::source()` returns the exact UTF-8 text the finder supplied, including frontmatter, a leading BOM, line endings and trailing whitespace. To save the parsed program, collect `file()` and `source()` from the entry and every prompt in its `linked()` iterator. This includes transitive links even when execution never reaches them.
