# Virtual filesystem

This crate is Runvil's virtual filesystem: canonical paths, the claims that order concurrent access to a store, the mount router, memory and real-filesystem backends, the store, the file operations as values, and the policy gate on edits. Its library depends only on `std` and `serde`, sitting at the bottom of the dependency stack while keeping format crates such as `serde_json` in callers. The real-filesystem backend keeps every path and every followed link inside its root.
