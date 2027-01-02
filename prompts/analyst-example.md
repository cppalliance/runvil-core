---
name: analyst_example
description: Demonstrate frontmatter model roles and models.use for careful model selection.
runvil: 0
args:
  type: object
  properties:
    text: { type: string, description: The text to analyze }
  required: [text]
models:
  analyst:
    requires: [no-tools]
    min_context: 40000
    fallback: default
---

The analyst needs text output and a context window of at least 40000 tokens. If the caller leaves the role unassigned, Runvil checks the default model against those same requirements before the prompt runs. Calling `models.use("analyst")` selects the analyst for the following inference.

## Analyze

```lua
models.use("analyst")
```

Analyze the following input carefully and return a short factual summary with no preamble:

{{args.text}}

```lua
return models.infer(prose)
```
