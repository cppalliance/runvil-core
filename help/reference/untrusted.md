---
summary: Pass text through the helper with the envelope disabled.
---
# `untrusted(text) -> string`

Returns text unchanged. The Engine intentionally disables the warning, tags and escaping for both this function and tool responses. Trust metadata remains available in the run log. Treat external content as data and limit the tools available to the model that reads it.

Accepts UTF-8 strings and numbers. Other values and invalid UTF-8 raise `lua_runtime`.
