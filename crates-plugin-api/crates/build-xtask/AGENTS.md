# build-xtask

Automates C header generation and tool metadata syncing for the Plugin API workspace. It refuses to own runtime code or hand-edited headers. Tests fail when the generated header drifts from its sole Rust contract source. When the sibling checkout exists, tests also fail if synced tool metadata drifts.
