[![CI](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml/badge.svg)](https://github.com/cppalliance/runvil-core/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-BSL--1.0-blue.svg)](LICENSE)

# Runvil Core

The Rust libraries that power [Runvil](https://github.com/cppalliance/runvil) applications and prompt runners.

- **`runvil-host`** gives an application everything needed to host models, credentials, virtual filesystems, and linked and dynamically loaded Plugins in its own Rust loop, with zero Engine, Lua VM, or prompt Harness dependencies.
- **`runvil-context`** gives the Engine and standalone Rust applications the same conversation snapshots, inference requests, token budgets and compaction rules.
- **`runvil-engine`** parses Runvil Markdown prompts and steps their deterministic Lua and task state machine, emitting outside work as effects.
- **`runvil-harness`** drives `runvil-engine` prompt runs on any async executor over a `PluginSet` and an `InferenceBroker`, recording events, effects, and answers.

For a model call on its own, use `runvil_host::client::Model` or build a `runvil_host::client::Client` for an endpoint to list models first. Call `model.infer("...")` for prompt text. For a conversation, take a snapshot with `let sent = history.project()?;` and call `model.infer(&sent).tools(&tools).await?`. Read `reply.visible_text()` for the answer. See [models](help/reference/models.md) and [models and conversations](decisions/models-and-conversations.md) for reasoning controls, deployment limits, streaming, tool turns, and replay.

For Lua prompt authoring, start with [models](help/reference/models.md). The bundled prompts demonstrate [one review at the highest supported effort](prompts/review-effort.md), [selective fallback](prompts/review-portable.md), and [a native thinking budget followed by a reset](prompts/budgeted-draft.md).

For local dictation and transcription, use [runvil-speech](crates-speech/README.md). An application can link it independently and pass text to a prompt or editor. The [batch](crates-speech/runvil-speech/examples/batch.rs) and [live](crates-speech/runvil-speech/examples/live.rs) examples take a speech cache directory and a recording.

## Crates

The workspace is grouped into five flat top-level directories with directory-scoped guardrails:

| Directory / Crate | What it is |
|---|---|
| `crates-host/` (`runvil-host`, `host-plugins`, `host-plugin-loader`, `host-resources`, `host-providers`, `host-client`, `host-keys`, `host-mcp-registry`) | Engine-independent Host services behind the `runvil-host` facade: `PluginSet` installation, `AttachedPlugins` and `PluginRun` scopes, `Client` and `Model` for Anthropic, Google Gemini, and OpenAI-compatible endpoints, `Broker`, `KeyStore`, `RegistryClient`, `provide_web_search`, and `vfs` / `plugin` re-exports. |
| `crates-engine/` (`runvil-engine`, `runvil-runtime`, `runvil-lua`, `runvil-prompt`, `runvil-markdown`, `runvil-engine-types`) | Deterministic Engine crates under one `crates-engine/clippy.toml` (zero `tokio`, `reqwest`, or OS entropy). Outside crates import only `runvil-engine`. |
| `crates-harness/` (`runvil-harness`, `harness-runner`, `harness-test-plugin`, `runvil-harness-journal`) | Executor-independent prompt Harness and optional [prompt recording and replay](crates-harness/runvil-harness-journal/README.md). Recording runs synchronously on the thread polling the Harness. |
| `crates-speech/` (`runvil-speech`, `speech-engine`, `speech-whisper`, `speech-whisper-ffi`, `speech-assets`) | Batch WAV transcription and live revisioned hypotheses with local Whisper and Silero. Applications import `runvil-speech`. |
| `crates/` (`runvil-types`, `runvil-context`, `runvil-tools`, `runvil-vfs`, `runvil-prelude`, `runvil-plugin`, `runvil-help-pages`, `runvil-journal`, `runvil-scheduler`) | Shared vocabulary, conversation management, tool discovery, virtual filesystem, native preludes, Pack runtime types, help pages, [memory and SQLite journals](crates/runvil-journal/README.md), and [keyed future scheduling](crates/runvil-scheduler/README.md). |

## Using `runvil-host` in an application

Pin `runvil-host`, `runvil-context` and `runvil-types` at one git commit:

```toml
[dependencies]
runvil-host = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-context = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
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

A prompt runner adds `runvil-harness` to the same dependencies, passing `Arc::new(tokio::time::sleep)` as the run timer on Tokio:

```toml
[dependencies]
runvil-harness = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-host = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-context = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
runvil-types = { version = "0.3.0", git = "https://github.com/cppalliance/runvil-core", rev = "<commit>" }
```

```rust
use std::sync::Arc;
use runvil_harness::harness::MemoryRecorder;
use runvil_harness::{Harness, Host, RunSetup};
use runvil_host::client::Model;

let host = Host::from_plugins(set).with_prompts(finder).build();
let prompt = host.parse(entry_name)?;
let broker = Arc::new(Model::from_endpoint(endpoint, model)?);
let setup = RunSetup::new(
    Arc::new(MemoryRecorder::new()),
    broker.clone(),
    Arc::new(tokio::time::sleep),
);
let report = Harness::new(host, prompt, setup).run().await?;
let text = report.result?;
```

`run().await?` checks the prompt version and whether the recorder and history accepted the run. `report.result?` checks how the run ended, including model setup failures and cancellation. For multiple models and roles, pass a configured `runvil_host::client::Broker`. For offline work, pass `Arc::new(runvil_context::OfflineBroker)`.

To continue an interrupted prompt, fork the recording into a child. Use `session.setup(broker, timer)` for live work or `session.setup_offline(reason, timer)` for playback without credentials. Replay restores the archived catalog and its recorded replacements. See [journal replay](decisions/harness-and-host.md#a-journal-session-uses-the-ordinary-harness).

All installed Plugins follow [runvil-plugin-api](https://github.com/cppalliance/runvil-plugin-api), pinned here as `runvil-plugin-sys`. Because `runvil-plugin-sys` sets `links`, a Host or Plugin crate that also names `runvil-plugin-sdk` pins that same commit.

Examples:

- `cargo run -p runvil-harness --example run-prompt` runs one prompt through the Harness.
- `cargo run -p runvil-engine --example greeter` steps a run directly on the Engine.

## Downstream migration

- Replace `Message` with `runvil_context::SharedItem`. Import `InferenceRequest`, `InferenceResponse`, `InferenceBroker`, `OfflineBroker`, `validate_history`, `validate_tool_offers` and `chat_has_tools` from `runvil_context`. Keep model settings, protocol types, usage and errors in `runvil_types`.
- For [conversation turns](decisions/models-and-conversations.md), replace `Vec<Message>` with `Conversation`, pass a borrowed `Projection` to `Model::infer` and commit each complete reply with `append_exchange`. Start with fresh databases and journals for the new record format.
- For Rust Plugins, pass `runvil_plugin_sdk::entry::<Example>` to `with_plugin`. Use `Host::builder(finder)` for private installation or `Host::from_plugins(set)` to reuse a set. Standalone loaders live in `runvil_host::plugins`.
- Import prompt `Journal`, `Launch` and `Session` from `runvil_harness_journal`. Use `runvil_journal` for independent Host facts.
- Install the [standalone MCP client](help/plugins/mcp/index.md) and declare `uses: [mcp]`. Prompts calling `mcp/get_dynamic_tools` or `mcp/call_dynamic_tool` must change. List with `mcp:servers()` and `mcp:tools(server)`, inspect with `mcp:describe(server, name)` and invoke with `tools.call(mcp:tool(server, name), args)`. Engine discovery uses model-visible names, so the old server-specific calls cannot be aliases.
- Replace `runvil` imports and manifest entries with `runvil-harness` (`runvil_harness`).
- Replace `runvil-client`, `runvil-providers`, `runvil-keys`, `runvil-mcp-registry`, `harness-plugin-loader`, and `harness-client` dependencies with `runvil-host` (`runvil_host::client`, `runvil_host::providers`, `runvil_host::keys`, `runvil_host::mcp_registry`, `runvil_host::plugins`, `runvil_host::plugin`, `runvil_host::vfs`, and `runvil_host::provide_web_search`).
- Import `ToolCallOrigin` and `is_reserved_pack_id` directly from `runvil_types`.
- Replace `Arc::new(TokioTimer)` with `Arc::new(tokio::time::sleep)`.
- Replace `set.help(&scopes)` before Host attachment with `runvil_harness::help(&set, &scopes)`, or query `set.pack_catalog(pack)`, `set.pack_help(pack)`, and `set.tool_help(pack, tool)` directly on `PluginSet`.

## Contributing

Run `cargo xtask verify` for Rust workspace tests, including the shared trace regression. Lean proof maintenance is paused. Revisit verification once the context crate stabilizes.

Every change must pass the formatting, lint, and test checks that CI runs. [AGENTS.md](AGENTS.md) explains the project's terms and conventions and how to run those checks locally.

## Installing a development service (contributors)

This workflow is for developers and contributors working on `runvil-core` who want a local background `runvil serve` daemon built from source.

Running the background service directly out of `target/` locks `runvil.exe` and `terminal-sandbox.exe` on Windows, causing subsequent `cargo build` or `cargo test` commands to fail with file-lock errors. Staging the service binaries into the standard install directory keeps `target/` unlocked for normal `cargo build` runs while keeping the background daemon up to date.

Run `cargo service` (debug) or `cargo service --release` from either the repository root or `crates-apps/agent/`. It builds `runvil` and `terminal-sandbox` before touching any running daemon, coordinates a safe in-place upgrade via `runvil service prepare-upgrade` when an existing install is present, atomically replaces the binaries in the standard platform install directory, updates `PATH`, and restores or registers the user-level background service:

- Windows: `%LOCALAPPDATA%\Programs\Runvil\bin`
- macOS: `~/Applications/Runvil/bin`
- Linux: `~/.local/share/runvil/bin`

Supported flags:

- `--release` builds with the release profile instead of debug.
- `--force` passes `--force` to `runvil service prepare-upgrade` when active daemon jobs or open Runvil GUI apps are running in the install directory.
- `--install-dir <DIR>` overrides the install directory (also configurable via `RUNVIL_INSTALL_DIR`). Binaries are placed in `<DIR>/bin`, and a trailing `bin` segment is normalized automatically.
- `--no-path` skips updating the Windows user `PATH` (or printing the Unix `PATH` hint).
- `--no-service` installs the binaries without running `prepare-upgrade` or registering the OS background service (useful on headless Linux hosts without `systemd --user`).

## License

Distributed under the [Boost Software License 1.0](LICENSE).
