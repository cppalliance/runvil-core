---
summary: Resolve, normalize or extract links locally without fetching their contents.
---
# urls

Declare `uses: [urls]` in frontmatter. This Pack installs the Lua table `urls`. All operations are local.

| Goal | Function | Success |
|---|---|---|
| Resolve a link against a page | `urls.resolve(base, ref)` | Absolute URI |
| Compare URLs or remove trackers | `urls.canonical(input)` | Comparison key |
| Normalize syntax and keep query and fragment | `urls.normalize(input)` | Normalized string |
| Collect unique keys in first-seen order | `urls.dedup(list [, opts])` | Array of strings |
| Extract and rewrite HTTP(S) URLs in prose or Markdown | `urls.extract(text [, opts])` | Array of strings, rewritten string |
| Check RFC 3986 syntax, including relative references | `urls.validate(input)` | `true` |
| Screen public HTTP(S) URLs without DNS | `urls.is_public_web(input)` | `true` |
| Read or edit components | `urls.parse(input)` | Parts table |
| Build a URL from parts | `urls.serialize(parts)` | Encoded string |

Pass UTF-8 strings for URLs. On invalid input the two checks return `false, err` and the other readers return `nil, err`. Wrong types, missing arguments, invalid UTF-8 strings, unknown options, sparse arrays and invalid serialization tables raise Lua errors.

## Resolve and compare links

```lua
local link, err = urls.resolve("https://Example.org/docs/index.html",
                               "../Guide?a=2&utm_source=feed#intro")
if not link then return err end
return urls.canonical(link)  -- https://example.org/Guide?a=2
```

**Resolve** discards the base fragment and applies RFC 3986 section 5.2. The base must be absolute. Errors identify the invalid base or reference and byte position, or explain why resolution failed, for example with an opaque `mailto:` base.

**Normalize** applies RFC 3986 section 6.2.2. It lowercases the scheme and host, decodes unreserved characters (`%7e` -> `~`), uppercases remaining escapes (`%2f` -> `%2F`), resolves dot segments and compresses IPv6 literals. It keeps explicit ports, fragments, query parameters and empty paths.

**Canonical** removes the fragment, normalizes, then removes HTTP port 80 and HTTPS port 443. Other ports stay. An empty HTTP(S) authority path becomes `/`. It drops empty query segments and tracking keys, omitting `?` when none remain. Remaining parameters keep their order. A relative reference can become empty (`?igshid=abc#top` -> `""`).

Tracking keys match after unreserved decoding, ignoring ASCII case. They include every `utm_` prefix and these exact names:

`fbclid`, `gclid`, `srsltid`, `msclkid`, `yclid`, `igshid`, `igsh`, `gbraid`, `wbraid`, `twclid`, `ttclid`, `li_fat_id`, `_hsenc`, `_hsmi`, `mkt_tok`, `mc_cid`, `mc_eid`. Keys such as `utm`, `fbclid_2` and bare flags survive.

## Deduplicate

`urls.dedup` returns **transformed strings**. Pass a contiguous 1-based array and optional boolean fields.

Pass lists from `args` or `var` directly.

```lua
return json.encode(urls.dedup(args.links))
```

| Option | Default | Effect |
|---|---|---|
| `canonicalize` | `true` | Use canonical keys. Set false for normalized keys. A boolean second argument sets this option alone. |
| `public_only` | `false` | Require `is_public_web` before transforming each entry. |
| `drop_invalid` | `false` | Skip invalid or rejected entries. Otherwise the first error includes its 1-based index. |

To keep the first original spelling, use a separate comparison key. This example accepts absolute URLs with a nonempty host. Declare the list in frontmatter.

```yaml
uses: [urls]
args:
  type: object
  properties:
    links: { type: array, items: { type: string } }
  required: [links]
```

```lua
local seen, originals = {}, json.array()
for _, url in ipairs(args.links) do
  local parts = urls.parse(url)
  if parts and parts.scheme and parts.host and parts.host ~= "" then
    local key = urls.canonical(url)
    if key and not seen[key] then
      seen[key] = true
      originals[#originals + 1] = url
    end
  end
end
return json.encode(originals)
```

## Extract from prose and Markdown

`urls.extract(text [, opts])` scans prose and Markdown for `http://` and `https://` URLs and returns two values: a 1-based array `found` of extracted URLs in first-seen order, and a `rewritten` string. Malformed tokens embedded in prose (such as `http://[::1`) stay verbatim in `rewritten` and stay out of `found`.

```lua
local found, rewritten = urls.extract("See [SEC](https://www.sec.gov/x)", {
  placeholder = "url:{n}:{host}",
})
-- found: { "https://www.sec.gov/x" }
-- rewritten: "See [SEC](url:1:www.sec.gov)"
```

| Option | Default | Effect |
|---|---|---|
| `canonicalize` | `true` | Apply canonicalization. Set false for lossless syntax normalization. |
| `dedup` | `true` | Emit identical post-transform URLs once in `found` and reuse the same `{n}` index. |
| `public_only` | `false` | Require `is_public_web`. Rejected non-public URLs are omitted from `found` and stripped from `rewritten` (or their enclosing Markdown link collapses to its anchor when `strip_markdown_links` is true). |
| `placeholder` | `""` | Replacement template written for each admitted URL span. Supports `{n}` (1-based index in `found`) and `{host}` (lowercased ASCII host of the transformed URL); other braces pass through untouched. |
| `strip_markdown_links` | `false` | Collapse inline Markdown links `[anchor](url)` with HTTP(S) destinations (including angle-bracketed destinations and optional titles) to `anchor` and remove bare URLs. Cannot be combined with a non-empty `placeholder`. |

Scanning preserves balanced parentheses and IPv6 brackets, keeps trailing periods inside delimited Markdown links and angle-bracketed destinations, and trims trailing sentence punctuation only on bare prose URLs followed by whitespace or end-of-string. Images (`![alt](url)`) are not unwrapped as Markdown links. Non-string text, non-table options, non-string or unknown option keys, wrong option types, non-UTF-8 strings, and combining `strip_markdown_links = true` with a non-empty `placeholder` raise a Lua error prefixed with `urls.extract:`.

## Validate and filter

`urls.validate` accepts URI references, including `""`, `/docs` and `//example.org/x`. Syntax errors identify the byte position. A syntactically valid reference can still fail component decoding or public-web checks.

`urls.is_public_web` checks these conditions in order and returns the first rejection reason.

1. At most 2,048 Unicode characters and valid RFC 3986 syntax.
2. Scheme `http` or `https` (ASCII case-insensitive), an authority and no userinfo, even empty `@`.
3. Port absent, empty, 80 or 443, then a nonempty host.
4. No IP literals, including IPvFuture. After unreserved decoding and ASCII lowercasing, the check rejects dotted, octal, decimal, hexadecimal and shorthand IPv4 forms, including a numeric or hexadecimal final label and an optional trailing dot.
5. After removing one trailing root dot, a domain of 1-253 bytes with at least two labels. Each label has 1-63 ASCII letters, digits or hyphens, with no leading or trailing hyphen. Punycode is accepted.
6. The final label must be outside this reserved set: `localhost`, `local`, `internal`, `intranet`, `lan`, `corp`, `home`, `localdomain`, `onion`, `invalid`, `test`, `example`, `arpa`.

## Parse and serialize

`urls.parse` returns a plain table. It returns `nil, err` for invalid syntax, a port outside 0-65535 or percent escapes decoding to invalid UTF-8. `urls.serialize` raises for malformed parts, including an out-of-range port, unknown fields or non-string field names.

```lua
local parts, err = urls.parse("https://alice@example.org:8443/a%2Fb?q=a%20b#top")
if not parts then return err end
parts.username, parts.password, parts.port, parts.fragment = nil, nil, nil, nil
return urls.serialize(parts)  -- https://example.org/a%2Fb?q=a+b
```

Serialization rebuilds encoded text from decoded values. You can save parts in `var` and call `urls.serialize(var.parts)` later. Escapes use uppercase hex. Preserve the original string when spelling matters, especially for signed queries.

### Fields

Absent components are `nil`. Parsing always supplies `path_absolute` and `segments`.

| Field | Parsing and serialization |
|---|---|
| `scheme` | Valid RFC scheme, lowercased. Absent on relative references. |
| `username`, `password` | Split userinfo at the first colon and percent-decode. A username colon encodes as `%3A`. Password colons stay literal. A lone password emits `:password@`. Both require a host. |
| `host` | Preserves case. A decoded registered name, IPv4 address, or bracketed IPv6 or IPvFuture literal. An empty authority gives `""`. Serialization validates bracketed literals and encodes other hosts as registered names. |
| `host_is_reg_name` | Set to true when a registered name starts with an escaped bracket (`%5B`). This keeps the bracket escaped. Clear the flag if replacing that name with an IP literal. |
| `port` | Integer 0-65535 requiring a host. An empty port parses as absent. |
| `path_absolute` | Whether the encoded path starts with `/`. When building parts, defaults to true only with a host and nonempty segments, which also require true. |
| `segments` | Array of decoded path strings. Embedded slashes encode as `%2F`. |
| `params` | Ordered array of `{ key = string, value = string? }` when `?` appears. |
| `fragment` | Decoded string. An empty string emits a trailing `#`. |

### Path and query details

- Empty path and root both give `{}` for segments. The flag distinguishes them. Otherwise parsing removes one leading `/./`, `./` or `/`, splits on slashes, then decodes. Thus `/a//b/` gives `{ "a", "", "b", "" }`, `./` gives `{ "" }`, and `.` gives `{ "." }`.
- Serialization prefixes `/./` or `./` when the first segment is empty or is a dot followed by more segments. In an unprefixed relative path without scheme or host, a colon in the first segment becomes `%3A`.
- Queries split on `&`, then the first `=`. A bare `flag` omits `value`, while `flag=` has `value = ""`. Spaces use `+`. Literal `+`, `&` and `=` inside fields use `%2B`, `%26` and `%3D`. Empty `params` omits the query. One entry with `key = ""` and no value emits a bare `?`.
