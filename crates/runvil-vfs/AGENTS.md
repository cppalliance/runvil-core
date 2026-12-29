# runvil-vfs

This crate provides the synchronous virtual filesystem and editor mode policy over it. It refuses to depend on JSON format, async, or runtime crates, leaving formatting to the caller. Backends and access handles stay synchronous, and editor modes gate mutations without blocking reads. Public handle constructors skip claims checks by default.
