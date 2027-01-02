---
name: review_portable
description: Prefer xhigh for a review and accept high when the model lacks that level.
runvil: 0
models:
  reviewer:
    requires: [no-tools]
    min_context: 16384
    fallback: default
---

## Review

Give one practical way to verify the following claim. Answer in one sentence.

```lua
local base = models.get("reviewer", { max_tokens = 4096 })
local ok, review = pcall(models.get, base, { effort = "xhigh" })
if not ok then
    local err = review
    if type(err) == "table" and err.reason == "unsupported_setting" and err.name == "effort" then
        review = models.get(base, { effort = "high" })
    else
        error(err)
    end
end
return models.infer(review, prose .. "\n" .. (args.text or "The patch makes startup faster."))
```
