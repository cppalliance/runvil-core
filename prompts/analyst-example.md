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
    min_context: 40000
    fallback: default
---

Demonstrates model selection by declared role. The frontmatter `models:` key declares an `analyst` job with a context minimum and `fallback: default`, and the Host decides which model fills it. A prompt whose `analyst` model is too small is refused before it runs. A run starts on the `default` model, and a section that calls `models.use("analyst")` runs the completions after that call on the `analyst` job's model.

## Analyze

```lua
models.use("analyst")
```

Analyze the following input carefully and return a short factual summary with no preamble:

{{args.text}}

```lua
return models.infer(prose)
```
