---
name: budgeted_draft
description: Use a native reasoning budget for drafting and restore normal reasoning for editing.
runvil: 0
models:
  drafter:
    requires: [no-tools]
    fallback: default
---

## Draft

Write a short announcement of a maintenance window. Include start time and duration.

```lua
local draft = models.get("drafter", { thinking_budget = 4096, max_tokens = 12288 })
local text = models.infer(draft, prose .. "\n" .. (args.text or "Monday, 12:00 UTC, 20 minutes."))
local edit = models.get(draft, { thinking = "default" })
return models.infer(edit, "Shorten this to one sentence, keeping both times:\n" .. text)
```
