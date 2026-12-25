---
name: review_effort
description: Ask for the highest supported review effort without switching the current model.
runvil: 0
---

## Review

Review the following draft for one important omission. Answer in one sentence.

```lua
local review = models.get("strong", { effort = "highest", max_tokens = 32768 })
messages:user(prose .. "\n" .. (args.text or "Release the build once testing finishes."))
models.loop(review)
return messages[#messages].content
```
