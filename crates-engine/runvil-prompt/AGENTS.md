# runvil-prompt

Loads and validates prompt files with their frontmatter, nested Markdown sections, linked prompts, and compiled Lua blocks. It refuses to execute runs, manage scheduling, or perform outside work. Every Lua fence and reachable linked prompt compiles at load time, so no finder is queried after parsing returns. Thematic breaks reset the pending prose buffer without affecting control flow, and text after the final Lua fence is ignored.
