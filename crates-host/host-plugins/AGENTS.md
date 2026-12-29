# `host-plugins`

Manages Plugin installation, model-independent catalog queries, Host attachments, and lazy per-Plugin execution scopes. Refuses to depend on any async runtime, HTTP client, keyring, Engine crate, or Harness crate. Ordinary attachment isolates individual Plugin refusals, while selected attachment validates names and fails as a unit. Each execution starts a Plugin run lazily when that Plugin's first Pack opens.
