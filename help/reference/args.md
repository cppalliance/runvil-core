---
summary: Read validated caller input and distinguish an omitted field from explicit null.
---
# `args`

`args` is the validated input object for this prompt. Without an `args:` declaration, the prompt accepts an optional string named `text`. The CLI maps plain `--input` to the sole string field when there is one, otherwise to `text`. Pass a JSON object for structured input.

## Declaring input

Add this block to the YAML frontmatter to accept `{"links":["a","b"]}` with an optional limit.

```yaml
args:
  type: object
  properties:
    links:
      type: array
      items: { type: string }
    limit: { type: integer, default: 2 }
  required: [links]
```

- Objects reject undeclared fields by default. Set `additionalProperties: true` on an object to accept extras.
- An omitted field takes its `default`, even when required. Without a default, a missing required field fails validation and an omitted optional field reads as `nil`.
- An explicit `null` counts as omission only for optional fields. In the example, `{"links":["a"],"limit":null}` uses `2`. Required fields reject `null` even when they have a default.
- Declare defaults on properties. The root and array `items` reject defaults. Every array needs `items`. Only `string` and `integer` accept `enum`.

## Reading input

```lua
local selected = json.array()
for i = 1, math.min(args.limit, #args.links) do
  selected[i] = args.links[i]
end
return json.encode(selected)
```

Use `#`, `pairs`, `ipairs`, `next`, `json.encode`, or prose substitution (`{{args}}`, `{{args.limit}}`). Reassigning `args` or changing a nested value raises. Put results in locals or `var`.
