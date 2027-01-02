# Plugin Runtime

Share Plugin installation, loading, attachments and per-call resources between the Host and Harness. Keep prompt execution, service policy and executor choices with callers. A Host must be able to supply search resources without linking a loader.

- Keep loader access behind installation. Confine unsafe ABI work to the loader.
- Release locks before invoking Plugin code. A callback can wake its caller synchronously.
