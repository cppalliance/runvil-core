# runvil-plugin-urls

The `urls` Plugin for runvil, built as a dynamic library (`cdylib`) and linkable `rlib`. It depends only on `runvil-plugin-sdk` (`cppalliance/runvil-plugin-api`) and `fluent-uri`, and never on an Engine, Harness, or Host crate.

## Definitions

- **Engine**: the `runvil-*` crates that parse a prompt and step a run.
- **Harness**: the crates that step the Engine and load Plugins.
- **Host**: an application that runs prompts through the Harness, such as Workshop.
- **Pack**: `runvil/urls`, which installs a native Lua prelude (`urls`) and offers no tools.
- **Plugin**: the `urls` entry point exporting `runvil_plugin` when the `dll` feature is enabled.

## Rules

- Production code writes no `unsafe` (`unsafe_code = "deny"`). Only the test-only in-memory `RvLua` fake in `src/lua-tests.rs` may opt out with `#[expect(unsafe_code, reason = "...")]`.
- No process-global state (`clippy.toml` bans `std::panic::set_hook`), no threads, and no panics across the C boundary.
- Error messages are concise, factual, and self-contained for a model or Lua author to read.
- Behavior changes ship with tests in the same commit.
- Whenever the `urls` native Lua prelude changes (functions, options, fields, errors, or behavior), update `docs/plugin-urls.md` in the same change (max 128 KiB, Markdown headings starting at `#`).

## Verification

- Format: `cargo fmt --all --check`
- Lint: `cargo clippy --locked --workspace --all-targets --all-features` with `CARGO_BUILD_WARNINGS=deny`
- Tests: `cargo test --locked --workspace --all-features`
- Docs: `cargo doc --locked --workspace --no-deps --all-features --document-private-items` with `RUSTDOCFLAGS="-D warnings"`
- Release library: `cargo build --locked -p plugin-urls --release`
