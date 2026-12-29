---
summary: Pass a result between sequential sections without ending the chain early.
keywords: [multi-stage prompt, fallthrough]
---
# Build a pipeline

Suppose one section selects the labels to publish and the next formats them. Save the selection in `var` and let the first block finish. A local variable would disappear when the next section starts its Lua VM. A `return` would end the chain before formatting.

````markdown
---
runvil: 0
name: labels
description: Format the nonempty labels in input order.
args:
  type: object
  properties:
    labels: { type: array, items: { type: string } }
  required: [labels]
---

## Select

```lua
var.labels = json.array()
for _, label in ipairs(args.labels) do
  if label ~= "" then
    var.labels[#var.labels + 1] = label
  end
end
```

## Format

```lua
return table.concat(var.labels, ", ")
```
````

With `{"labels":["red","","blue"]}`, expect `red, blue`. With `{"labels":[]}`, expect an empty string. Change the separator in Format to test a presentation edit without touching Select.

For independent work per item, see `guide/practices`. For a helper that returns to the current stage, see `reference/call`.
