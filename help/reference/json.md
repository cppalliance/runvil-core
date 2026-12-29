---
summary: Encode or decode JSON and JSON Lines while preserving arrays and null values.
---
# `json`

Use string keys for objects or consecutive integer keys starting at 1 for lists. `json.encode` rejects holes and mixed keys. To preserve a missing value use `json.null`, which is truthy. Test it with `v == json.null`.

```lua
var.rows = json.array()
var.slots = {"A", json.null, "B"}
-- In this or a later section
return json.encode({rows = var.rows, slots = var.slots})
-- {"rows":[],"slots":["A",null,"B"]}
```

## Encode and decode

- `json.array()` creates an empty list (`[]`). An ordinary empty table encodes as `{}`. `json.array(t)` marks a table in place unless it has another metatable.
- `json.encode(value [, opts])` produces compact JSON with sorted keys. Whole floats in `[-2^63, 2^63)` encode as integers. For diagnostics, `{debug = true}` substitutes placeholders for cycles, depth overflow, non-finite numbers and unreadable views. Option and budget checks still apply.
- `json.decode(text)` accepts UTF-8 JSON up to 8,388,608 bytes and depth 127. Arrays become marked lists and null becomes `json.null` (a userdata value).

## JSON Lines

- `json.encode_lines(list [, opts])` ends each encoded item with `\n`. An empty list gives `""`.
- `json.decode_lines(text)` accepts any whitespace between values. Even `"1 2"` gives a marked list of two numbers.
