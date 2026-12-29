# hello-plugin

Demonstrates a minimal safe-Rust Plugin offering one Pack and one tool. It refuses unsafe code, Engine internals, and Host-specific logic. It builds as both a dynamic library and a Rust library. Static Hosts must disable the default export feature so linked Plugins never collide on the exported entry symbol.
