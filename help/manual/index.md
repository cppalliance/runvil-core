---
summary: Understand how a prompt declares its inputs, executes sections and handles errors.
---
# Runvil Prompt Language Reference

Each prompt declares the siblings it may execute in `prompts:`. The Host supplies their names and sources. The entry prompt and all linked prompts share one merged `models:` map: shared role names take the largest `min_context`, must agree on `thinking` and `fallback`, and are checked before execution starts.

A Runvil prompt is a single Markdown file with YAML frontmatter (an opening `---` ... `---` header, a trailing `yaml` fence, or both) and sections of prose and `lua` fenced blocks.

Start with `manual/frontmatter` for declarations and `manual/sections` for execution order. Use `manual/fences` to separate Lua from prose, `manual/sandbox` for deterministic Lua behavior and `manual/errors` for catchable failures.

Look up a built-in by name in `reference`, for example `reference/var`. For a worked prompt, see `guide/practices`.
