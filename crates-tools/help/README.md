# Preview Runvil help

From the repository root, build the CLI and its private lookup Plugin:

```powershell
cargo build --locked --manifest-path crates-tools/help/Cargo.toml --workspace
./target/debug/runvil-help
./target/debug/runvil-help plugins
./target/debug/runvil-help manual/sections reference/var
```

Edit a [help page](../../help/) and repeat the query. Each invocation loads the current files. Set `RUNVIL_HELP_DIR` to preview a different complete tree. The Agent embeds its pages at build time, so rebuild the Agent to ship the edits.

The CLI renders Markdown on stdout. Read stderr for a correction when a topic fails (exit 1) or a page, directory or argument needs fixing (exit 2). A query containing an unknown topic fails as a whole.

For a [controlled comparison](optimizer/README.md), build the Agent with `cargo build --locked --manifest-path crates-apps/agent/Cargo.toml --bin runvil`. Run `python crates-tools/help/tests/optimizer.py` for a local rehearsal using scripted responses, or follow the optimizer instructions to run with configured providers.
