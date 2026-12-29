# `host-resources`

Holds dynamic per-call JSON resources that a Host offers to Plugins under two-segment vendor/name keys. Refuses to enforce per-Plugin access rights or depend on any async runtime, HTTP client, Engine crate, or Harness crate. Resource names identify values rather than permissions, so every Plugin sees the entire snapshot. Debug formatting lists only registered names and never reads or prints values.
