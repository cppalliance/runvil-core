[![CI](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](LICENSE)

# Runvil Core

The Rust libraries that run [Runvil](https://github.com/cppalliance/runvil) prompts. A Runvil prompt is one Markdown file: prose for the model and Lua for the logic.

The Engine parses a prompt and steps through it. Whenever the run needs a model reply, a tool's result, a timer, or a file, the Engine asks its caller for one and waits. The Harness answers each of those requests and records the run. A Host is any application that runs prompts through the Harness.

For a model call on its own, use `runvil_client::Model` or build a `runvil_client::Client` for an endpoint to list models first. Call `model.infer("...")` for prompt text or `model.infer(&messages).tools(&tools)` for a conversation, then read `reply.visible_text()` for the answer. See [shared inference](docs/inference.md) for reasoning controls, deployment limits, streaming, tool turns and replay.

For Lua, start with [models](docs/engine/models.md). The bundled prompts demonstrate [one review at the highest supported effort](prompts/review-effort.md), [selective fallback](prompts/review-portable.md) and [a native thinking budget followed by a reset](prompts/budgeted-draft.md).

For local dictation and transcription, use [runvil-speech](crates-speech/README.md). An application can link it independently and pass text to a prompt or editor. The [batch](crates-speech/runvil-speech/examples/batch.rs) and [live](crates-speech/runvil-speech/examples/live.rs) examples take a speech cache directory and a recording.

## Crates

The workspace is grouped into five flat top-level directories with directory-scoped guardrails:

| Directory / Crate | What it is |
|---|---|
| `crates-engine/` (`runvil-engine`, `runvil-runtime`, `runvil-lua`, `runvil-prompt`, `runvil-markdown`, `runvil-engine-types`) | Deterministic Engine crates under one `crates-engine/clippy.toml` (zero `tokio`, `reqwest`, or OS entropy). Outside crates import only `runvil-engine`. |
| `crates-harness/` (`runvil-harness`, `harness-runner`, `harness-plugin-loader`, `harness-test-plugin`) | Runtime-agnostic Harness crates (zero normal `tokio`). A Host uses the `runvil-harness` facade to run prompts. |
| `crates-client/` (`runvil-providers`, `runvil-client`, `harness-client`) | `Client` and `Model` for Anthropic, Google Gemini and OpenAI-compatible endpoints, `Broker` for configured models and roles, and `TokioTimer`. |
| `crates-speech/` (`runvil-speech`, `speech-engine`, `speech-whisper`, `speech-whisper-ffi`, `speech-assets`) | Batch WAV transcription and live revisioned hypotheses with local Whisper and Silero. Applications import `runvil-speech`. |
| `crates/` (`runvil-types`, `runvil-vfs`, `runvil-prelude`, `runvil-plugin`, `runvil-journal`, `plugin-mcp`, `plugin-lexical`, `build-xtask`) | Shared types for errors, models, tools and inference (`runvil-types`), the std-only virtual filesystem (`runvil-vfs`), the VM-independent native prelude and Rust Plugin contracts (`runvil-prelude`, `runvil-plugin`), the SQLite run journal (`runvil-journal`), the built-in MCP client Plugin (`plugin-mcp`), the `lexical` native-prelude Plugin (`plugin-lexical`), and workspace structural checks (`build-xtask`). |

## Using it from a Host

No crate here is published to crates.io. A Host names the crates it uses by git, all at one commit. If you name a shared item such as `Error` or `ModelId`, depend directly on `runvil-types` and import it from `runvil_types`:

```toml
[dependencies]
runvil-harness = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-types = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
harness-client = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
```

Configure a client once and share it across runs. Given an `Endpoint`, its upstream model name, a Host and a parsed prompt, a Host on Tokio can run the prompt like this:

```rust
use std::sync::Arc;
use harness_client::{Model, TokioTimer};
use runvil_harness::harness::MemoryRecorder;
use runvil_harness::{Harness, RunSetup};

let broker = Arc::new(Model::from_endpoint(endpoint, model)?);
let setup = RunSetup::new(
    Arc::new(MemoryRecorder::new()),
    broker.clone(),
    Arc::new(TokioTimer),
);
let report = Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

`run().await?` checks whether the recorder and history accepted the run. `report.result?` checks how the prompt ended, including model failures and cancellation.

The direct client lists its configured model, so it becomes the default automatically. For multiple models and roles, pass a configured `Broker` in the same slot. For offline work, pass `Arc::new(runvil_types::OfflineBroker)`. All three implement `runvil_types::InferenceBroker`. When `session.replay_ready()?` is true, `session.setup_deferred(services, timer)?` postpones broker lookup until live work needs a model. See [client configuration](crates-client/harness-client/README.md) and [journal replay](decisions/harness-and-host.md#a-journal-session-uses-the-ordinary-harness).

The Harness loads library Plugins through the C contract in [runvil-plugin-api](https://github.com/cppalliance/runvil-plugin-api), which this workspace pins by commit as `runvil-plugin-sys`. That crate sets `links`, so Cargo refuses two commits of the contract in one build. A Host whose build also names `runvil-plugin-sdk`, or a Plugin built on it, pins that same commit.

Two examples show the whole path in one file each:

- `cargo run -p runvil-harness --example run-prompt` runs one prompt through the Harness, as a Host does.
- `cargo run -p runvil-engine --example greeter` steps a run directly on the Engine.

## Contributing

Run `cargo xtask verify` for workspace tests, Lean proofs and shared traces.
Use `cargo xtask verify --full` to also compare the proofs' inputs with compiled Rust and replay them in a fresh kernel. See [verification setup](lean/README.md#run-the-checks).

Every change must pass the formatting, lint, and test checks that CI runs. [AGENTS.md](AGENTS.md) explains the project's terms and conventions and how to run those checks locally.

## License

Distributed under the [Boost Software License 1.0](LICENSE).
