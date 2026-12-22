# `json`

Built-in deterministic JSON encoding, decoding, and array/null helpers.

- **`json.encode(value [, opts]) -> string`:** Compact sorted-key JSON. Whole floats in `[-2^63, 2^63)` encode as integers. Optional `{ debug = true }` substitutes readable placeholders for cycles, depth overflows, non-finite numbers, and unreadable views while still enforcing option and budget checks.
- **`json.encode_lines(list [, opts]) -> string`:** Encodes a marked/contiguous list as `\n`-terminated JSON Lines (`""` if empty).
- **`json.decode(text) -> value`:** Parses UTF-8 JSON (up to 8,388,608 bytes and depth 127). Arrays come back marked as lists; JSON `null` decodes to `json.null`.
- **`json.decode_lines(text) -> list`:** Parses whitespace-separated JSON values (including JSONL) into a marked list.
- **`json.array([table]) -> table`:** Creates a new marked empty list (encoding as `[]` rather than `{}`), or marks `table` in place (refuses tables with another metatable).
- **`json.null`:** Truthy lightuserdata representing JSON `null` (`v == json.null` is true; `type(json.null)` is `"userdata"`).

## Example

```lua
local payload = json.decode(raw_text)
local items = json.array()
items[1] = payload.title or json.null
var.out = json.encode({ items = items })
```
