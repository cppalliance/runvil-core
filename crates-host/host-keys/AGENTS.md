# `host-keys`

Stores and resolves provider credentials, custom endpoints, role assignments, and external server settings. Refuses to perform network I/O, choose credential sources, or depend on any async runtime, HTTP client, Engine, or Harness. Secrets live in separate accounts from compressed settings so damaged settings reset without losing keys. Saved server secrets are withheld when destinations change, and retained model or search keys require explicit Host approval before moving.
