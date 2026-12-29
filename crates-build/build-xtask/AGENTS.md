# build-xtask

Runs workspace automation for tidy checks, verification, and public API surface checks. It refuses to depend on product crates or ship as a published package. Its architecture checks run as unit tests, while the tidy command prints the same report on demand. Public API checks read rustdoc JSON on a pinned nightly toolchain; those fixtures stay ignored on stable.
