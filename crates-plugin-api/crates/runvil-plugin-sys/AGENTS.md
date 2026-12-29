# runvil-plugin-sys

Declares the C ABI contract and raw Rust mirror for Plugins. It refuses any runtime dependencies, implementations, or unsafe code. Outside tests it stays `no_std` and defines only layout and constants. Its Cargo links key prevents a single binary from holding two contract versions.
