[![CI](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](LICENSE)

# Runvil Core

The Rust libraries that power [Runvil](https://github.com/cppalliance/runvil) applications and prompt runners.

- **`runvil-host`** gives an application everything needed to host models, credentials, virtual filesystems, and Rust or C Plugins in its own Rust loop, with zero Engine, Lua VM, or prompt Harness dependencies.
- **`runvil-engine`** parses Runvil Markdown prompts and steps their deterministic Lua and task state machine, emitting outside work as effects.
- **`runvil-harness`** drives `runvil-engine` prompt runs on any async executor over a `PluginSet` and an `InferenceBroker`, recording events, effects, and answers.

For a model call on its own, use `runvil_host::client::Model` or build a `runvil_host::client::Client` for an endpoint to list models first. Call `model.infer("...")` for prompt text or `model.infer(&messages).tools(&tools)` for a conversation, then read `reply.visible_text()` for the answer. See [shared inference](docs/inference.md) for reasoning controls, deployment limits, streaming, tool turns, and replay.

For Lua prompt authoring, start with [models](docs/engine/models.md). The bundled prompts demonstrate [one review at the highest supported effort](prompts/review-effort.md), [selective fallback](prompts/review-portable.md), and [a native thinking budget followed by a reset](prompts/budgeted-draft.md).

For local dictation and transcription, use [runvil-speech](crates-speech/README.md). An application can link it independently and pass text to a prompt or editor. The [batch](crates-speech/runvil-speech/examples/batch.rs) and [live](crates-speech/runvil-speech/examples/live.rs) examples take a speech cache directory and a recording.

## Crates

The workspace is grouped into five flat top-level directories with directory-scoped guardrails:

| Directory / Crate | What it is |
|---|---|
| `crates-host/` (`runvil-host`, `host-plugins`, `host-plugin-loader`, `host-resources`, `host-providers`, `host-client`, `host-keys`, `host-mcp-registry`) | Engine-independent Host services behind the `runvil-host` facade: `PluginSet` installation, `AttachedPlugins` and `PluginRun` scopes, `Client` and `Model` for Anthropic, Google Gemini, and OpenAI-compatible endpoints, `Broker`, `KeyStore`, `RegistryClient`, `provide_web_search`, and `vfs` / `plugin` re-exports. |
| `crates-engine/` (`runvil-engine`, `runvil-runtime`, `runvil-lua`, `runvil-prompt`, `runvil-markdown`, `runvil-engine-types`) | Deterministic Engine crates under one `crates-engine/clippy.toml` (zero `tokio`, `reqwest`, or OS entropy). Outside crates import only `runvil-engine`. |
| `crates-harness/` (`runvil-harness`, `harness-runner`, `harness-test-plugin`) | Executor-independent prompt Harness crates (zero normal `tokio`, HTTP client, or keyring dependencies). A prompt Host imports `runvil-harness`. |
| `crates-speech/` (`runvil-speech`, `speech-engine`, `speech-whisper`, `speech-whisper-ffi`, `speech-assets`) | Batch WAV transcription and live revisioned hypotheses with local Whisper and Silero. Applications import `runvil-speech`. |
| `crates/` (`runvil-types`, `runvil-vfs`, `runvil-prelude`, `runvil-plugin`, `runvil-journal`, `plugin-mcp`, `plugin-lexical`, `build-xtask`) | Shared leaf vocabulary (`runvil-types`), virtual filesystem (`runvil-vfs`, `std` + `serde`), VM-free native prelude and Rust Plugin contracts (`runvil-prelude`, `runvil-plugin`), SQLite prompt run journal (`runvil-journal`), built-in MCP client Plugin (`plugin-mcp`), `lexical` native-prelude Plugin (`plugin-lexical`), and workspace structural checks (`build-xtask`). |

## Using `runvil-host` in an application

No crate here is published to crates.io. Pin `runvil-host` and `runvil-types` at one git commit:

```toml
[dependencies]
runvil-host = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-types = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
```

Install Plugins once in a `PluginSet`, attach per workspace or Host configuration, and start a `PluginRun` per job or conversation:

```rust
use runvil_host::{HostResources, PluginSet};

let (set, reports) = PluginSet::builder().with_plugin(entry).build();
let attached = set.attach();
let mut run = attached.begin_run(HostResources::new());
let search = run.pack("acme/search").await?;
```

## Running prompts with `runvil-harness`

A prompt runner adds `runvil-harness` alongside `runvil-host` and `runvil-types`, passing `Arc::new(tokio::time::sleep)` as the run timer on Tokio:

```toml
[dependencies]
runvil-harness = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-host = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-types = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
```

```rust
use std::sync::Arc;
use runvil_harness::harness::MemoryRecorder;
use runvil_harness::{Harness, RunSetup};
use runvil_host::client::Model;

let broker = Arc::new(Model::from_endpoint(endpoint, model)?);
let setup = RunSetup::new(
    Arc::new(MemoryRecorder::new()),
    broker.clone(),
    Arc::new(tokio::time::sleep),
);
let report = Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

`run().await?` checks whether the recorder and history accepted the run. `report.result?` checks how the prompt ended, including model failures and cancellation. For multiple models and roles, pass a configured `runvil_host::client::Broker`. For offline work, pass `Arc::new(runvil_types::OfflineBroker)`. When `session.replay_ready()?` is true, `session.setup_deferred(services, Arc::new(tokio::time::sleep))?` postpones broker lookup until live work needs a model; see [journal replay](decisions/harness-and-host.md#a-journal-session-uses-the-ordinary-harness).

Library and linked C Plugins follow [runvil-plugin-api](https://github.com/cppalliance/runvil-plugin-api), pinned here as `runvil-plugin-sys`. Because `runvil-plugin-sys` sets `links`, a Host or Plugin crate that also names `runvil-plugin-sdk` pins that same commit.

Examples:

- `cargo run -p runvil-harness --example run-prompt` runs one prompt through the Harness.
- `cargo run -p runvil-engine --example greeter` steps a run directly on the Engine.

## Downstream migration

- Replace `runvil` imports and manifest entries with `runvil-harness` (`runvil_harness`).
- Replace `runvil-client`, `runvil-providers`, `runvil-keys`, `runvil-mcp-registry`, `harness-plugin-loader`, and `harness-client` dependencies with `runvil-host` (`runvil_host::client`, `runvil_host::providers`, `runvil_host::keys`, `runvil_host::mcp_registry`, `runvil_host::plugins`, `runvil_host::plugin`, `runvil_host::vfs`, and `runvil_host::provide_web_search`).
- Import `ToolCallOrigin` and `is_reserved_pack_id` directly from `runvil_types`.
- Replace `Arc::new(TokioTimer)` with `Arc::new(tokio::time::sleep)`.
- Replace `set.help(&scopes)` before Host attachment with `runvil_harness::help(&set, &scopes)`, or query `set.pack_catalog(pack)`, `set.pack_help(pack)`, and `set.tool_help(pack, tool)` directly on `PluginSet`.

## Contributing

Run `cargo xtask verify` for workspace tests, Lean proofs, and shared traces.
Use `cargo xtask verify --full` to also compare the proofs' inputs with compiled Rust and replay them in a fresh kernel. See [verification setup](lean/README.md#run-the-checks).

Every change must pass the formatting, lint, and test checks that CI runs. [AGENTS.md](AGENTS.md) explains the project's terms and conventions and how to run those checks locally.

## License

Distributed under the [Boost Software License 1.0](LICENSE).
