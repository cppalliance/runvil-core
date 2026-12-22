# `untrusted(text) -> string`

Wraps untrusted external text (string or number) in the Engine's per-run guard-nonce envelope (`<untrusted_input_{32-hex-nonce}>...`) before passing it to a model, preventing prompt injection from being read as instructions.

- Escapes `<` to `&lt;`, inserts a space in bracketed chat delimiters (`[INST]` -> `[ INST]`), and breaks any occurrence of the run nonce.
- Non-UTF-8 strings or non-string/number arguments raise `lua_runtime`.

## Example

```lua
messages:user("Analyze this user input:\n\n" .. untrusted(args.raw_email))
```
