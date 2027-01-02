---
name: review_effort
description: Ask for the highest supported review effort without switching the current model.
runvil: 0
models:
  reviewer:
    requires: [no-tools]
    fallback: default
---

## Review

Review the following draft for one important omission. Answer in one sentence.

```lua
local review = models.get("reviewer", { effort = "highest", max_tokens = 32768 })
context:user(prose .. "\n" .. (args.text or "Release the build once testing finishes."))
return models.loop(review)
```
