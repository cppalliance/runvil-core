[![CI](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](LICENSE)

# Runvil Core

The Rust libraries that run [Runvil](https://github.com/cppalliance/runvil) prompts. A Runvil prompt is one Markdown file: prose for the model and Lua for the logic.

The Engine parses a prompt and steps through it. Whenever the run needs a model reply, a tool's result, a timer, or a file, the Engine asks its caller for one and waits. The Harness answers each of those requests and records the run. A Host is any application that runs prompts through the Harness.

## Crates

The workspace is grouped into five flat top-level directories with directory-scoped guardrails:

| Directory / Crate | What it is |
|---|---|
| `crates-engine/` (`runvil-engine`, `runvil-plugin`, `runvil-runtime`, `runvil-lua`, `runvil-prompt`, `runvil-markdown`, `runvil-vfs`, `runvil-engine-types`) | Deterministic Engine crates under one `crates-engine/clippy.toml` (zero `tokio`, `reqwest`, or OS entropy). Outside crates import only `runvil-engine` and `runvil-plugin`. |
| `crates-harness/` (`runvil`, `harness-runner`, `harness-plugin-loader`, `harness-test-plugin`) | Runtime-agnostic Harness crates (zero normal `tokio`). Outside crates import only `runvil`, the single facade crate a Host depends on. |
| `crates-client/` (`runvil-providers`, `runvil-client`, `harness-client`) | Direct cloud inference (`DirectClient` / `DirectBroker` for Anthropic, Google Gemini, and OpenAI-compatible endpoints), optional Runvil Gateway transport (`GatewayClient` / `GatewayBroker`), and `TokioTimer`. |
| [`crates-speech/`](crates-speech/README.md) | Local speech-to-text, a Realtime WebSocket client, managed Whisper and Silero assets, and the `cargo xtask` tools. |
| `crates/` (`runvil-types`, `runvil-journal`, `plugin-mcp`, `plugin-lexical`, `build-xtask`) | Shared universal `Error` / model / broker vocabulary (`runvil-types`), the SQLite run journal (`runvil-journal`), the built-in MCP client Plugin (`plugin-mcp`), the `lexical` native-prelude Plugin (`plugin-lexical`), and workspace structural checks (`build-xtask`). |

## Using it from a Host

No crate here is published to crates.io. A Host names the crates it uses by git, all at one commit:

```toml
[dependencies]
runvil = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
harness-client = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
```

The Harness loads library Plugins through the C contract in [runvil-plugin-api](https://github.com/cppalliance/runvil-plugin-api), which this workspace pins by commit as `runvil-plugin-sys`. That crate sets `links`, so Cargo refuses two commits of the contract in one build. A Host whose build also names `runvil-plugin-sdk`, or a Plugin built on it, pins that same commit.

Two examples show the whole path in one file each:

- `cargo run -p runvil --example run-prompt` runs one prompt through the Harness, as a Host does.
- `cargo run -p runvil-engine --example greeter` steps a run directly on the Engine.

## Contributing

Every change must pass the formatting, lint, and test checks that CI runs. [AGENTS.md](AGENTS.md) explains the project's terms and conventions and how to run those checks locally.

## License

Distributed under the [Boost Software License 1.0](LICENSE).
