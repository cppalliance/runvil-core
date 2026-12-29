# runvil-harness-journal

Stores per-run Harness journals and drives replay and fork sessions over SQLite. It owns no prompt parsing or live effect execution and delegates those to the Harness. Inspection reports, token usage totals, and materialized files are derived from recorded entries alongside debugger stop conditions.
