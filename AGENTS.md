# Runvil Engine and Harness

Multi-crate Rust workspace for the Engine, the Harness that runs it, `plugin-mcp`, the Rust Plugin a Host links in, and `plugin-lexical`, the native-prelude Plugin for deterministic text processing and retrieval. A Host lives in a repository of its own.

## Definitions

Seven terms have exactly one meaning each, everywhere in this repository: code comments, docs, rulebooks, and plans. Write them capitalized.

- **Engine**: the `runvil-*` crates. The Engine parses a prompt and steps a run. Whenever a run needs a model reply, a Pack's render of the tools a section offers it, a Pack tool's result, a timer, or a file operation, the Engine emits an effect and waits for its caller to answer it. In production the caller is the Harness.
- **Harness**: the `runvil-harness` crate, which is the facade a Host uses to run prompts, and the `harness-*` crates. The Harness steps the Engine, performs every effect, returns each answer, and records every run through the recorder the Host supplies. Production code runs prompts only through the Harness.
- **Host**: an application that embeds `runvil-host` (for models, credentials, filesystems, and Plugins in its own Rust loop) or runs prompts through `runvil-harness`, such as Runvil Assistant or Runvil Agent. The Host chooses which Plugins to load and whether to require interactive review. It may also use the Engine's parser and types to read prompts and show events.
- **Pack**: code which installs an optional native prelude, an optional Lua prelude, and zero or more tools.
- **Plugin**: an entry point which installs zero or more Packs.
- **Static Set**: the tools a section entry renders into the model's tool list at its first loop round, the first round a `models.loop` call sends. It is frozen after that.
- **Dynamic Set**: the tools the model finds and calls through the Engine's two discovery tools.

### Using the terms

- "Host", in any capitalization, means only the Host. Other senses use another word: "machine", "real files", "Engine globals", "Engine call", or a verb such as run, serve, embed, or hold.
- "Engine", "Harness", and "Plugin" mean only the defined terms. Anything else gets a qualified lowercase name, such as a database engine. This repository's own checks are "structural checks", "test support", or "fixtures".
- Engine crates call the code that steps a run "the caller" and never mention the Host. They name the Harness only to say that a responsibility belongs to it, never how the Harness performs it.
- Names defined elsewhere keep their own meaning (the HTTP `Host` header, Cargo's `harness = false`), crate names are written as they are, and quotations of people stay verbatim.
- `tools/docs-claims.mjs` enforces these rules in every `AGENTS.md`, every `## Invariants` crate doc, and every `.cursor/rules` file.

## Principles

- **Plugins are trusted components.** They run in the Host's process. The Host chooses what to share. Each Plugin loaded with the shared credential document can read the whole document, and each tool call through the C contract receives the full `HostResources` snapshot for that call. Resource names identify values, not access rights.
- **Plugins are decentralized and self-contained.** Each Plugin owns its behavior, permission policy, and enforcement. The Host provides generic mechanisms for integration and consent, independent of any Plugin's specifics.
- Keep Plugins additive. Adding a Plugin must not require the Host or Harness to recognize its name, parse its settings, or route resources specially for it. Trust in a Plugin does not extend to remote servers or their output.
- Explain changes to someone who did not write the Rust. Start with what works today, what gets in the author's way, and what the proposal would change. Introduce a type or subsystem only when it helps explain that difference, and say what it does in plain English. Distinguish existing behavior from proposed behavior and optional features from requirements.
- Design for human review. A reviewer reads one crate at a time: its code, its surface (every item another crate can name, methods, fields, and variants included), and the items it names from other crates. Keep all three small, and prefer more, smaller crates to fewer, larger ones.
- Do more with less. Before building, check whether existing facilities subsume the work: reuse one; else make the smallest improvement that enables the feature, preferring one that serves a problem class beyond this case when it costs no more; else add a new facility, which needs a material benefit beyond tidiness. Prefer simple primitives that generalize over mechanisms specified as a list of requirements.
- Error and status messages assume a model reads them: concise, factual, and self-contained, naming what is missing or unmet with required versus actual.
- Help documentation lives under `docs/` at the repository root and stays synchronized with code: any change to the Engine prompt language, frontmatter, built-in Lua globals (`crates-engine/runvil-lua` or `crates-engine/runvil-prompt`), built-in Packs (`runvil/user`, `runvil/subagents`), `plugin-lexical`'s native prelude (`docs/plugin-lexical.md`), or `plugin-mcp`'s tools (`docs/tools/mcp-get_dynamic_tools.md` and `docs/tools/mcp-call_dynamic_tool.md`) must update `docs/language.md`, the corresponding `docs/engine/<global>.md`, or the corresponding `docs/` file in the same change. Keep `docs/language.md`, `docs/engine/*.md`, and `docs/plugin-*.md` starting at `#`, keep every help file within 128 KiB (`RV_MAX_HELP`), and document only Lua/native preludes in `docs/plugin-*.md` (`docs/tools/*.md` notes may use `#` headings or bullet lists, and never duplicate tool JSON schemas, which `Host::help` synthesizes from `Pack::tools`).
- There are no users and no recorded runs, logs, or stored data to preserve, so backward compatibility does not matter: change formats, schemas, and APIs freely, and never bump a format, schema, or crate version number.

## Design decisions

`decisions/` describes the design as it stands today, with the reason for each part where one is known. Runvil is an exploration, so a page is the current answer, and it changes when the code does.

- Pages: `prompt-language.md` (the prompt file, sections, Lua globals, `jump`, `call`, `execute`), `models-and-conversations.md` (the `models` API, the model loop, messages, compaction), `tasks-and-fanout.md` (tasks, fanout, the scheduler's order, inboxes), `files-and-the-vfs.md` (the `store` API, the VFS, conflicts), `engine.md` (parsing, the run state machine, effects, limits, `Error`, the facades), `harness-and-host.md` (the `runvil-harness` crate, `Host`, `RunSetup`, the effect loop, the recorder, stop and cancel), `tools-and-packs.md` (tools, Packs, Plugins, the C contract), and `testing-and-debugging.md` (test support, fixtures, the rules for test code, logs).
- Read the page for a part as background before changing how that part behaves.
- The code is the fact. When a page differs from the code, correct the page in the same change.
- A change to what a prompt author, a Host, or a caller of the Engine sees updates its entry in the same change. A change to how the code works inside leaves the pages alone.
- An entry states the rule as its reader sees it, then the reason, in plain words. A quote stays word for word, or it goes with the sentence that holds it.
- An entry is free of file paths, internal names, counts of things in the code, test names, dates, and history.
- Settle a small open point yourself and state the choice in the entry. Questions stay out of the pages.

## Engineering

- Prefer types and compiler checks, then behavior tests and deterministic fault injection. Gate on yes/no properties, never on a score threshold that ordinary work edits.
- Behavior changes ship with tests in the same change. Preserve product and behavior tests during refactors.
- A Cargo feature gates a real constraint such as a toolchain requirement or heavy native build, not product shape. Feature-disabled builds must not leak optional types into core paths.
- Runtime and serve paths never compile native dependencies or invoke build tools.
- Unsafe code stays in its explicitly owned boundary.
- A crate that names a shared item declares a direct dependency on `runvil-types` and imports the item by its original name from the crate root, for example `use runvil_types::{Error, ToolDescriptor};`. Only `runvil-types` may re-export these items. Other crates, including both facades, may use them in public signatures but must never re-export them, even under another name.
- Engine and Harness crates report every failure as the universal `runvil_types::Error`. A new failure is a new `ErrorCode` variant in its hundreds family with a never-used number, plus an `ErrorFact` variant only when no key names the value. No other error enum or struct, `thiserror` derive, or `impl std::error::Error`; a foreign cause joins through `Error::with_cause`. Allowed: `VfsError` in `runvil-vfs`, throwaway test error types, crate-private `Err` markers that the caller turns into `Error`, and pairs such as `InjectFailure`.
- Comments explain a non-obvious constraint, ordering requirement, or workaround. A platform or external-bug workaround cites its upstream issue URL.
- JSON that reaches a recorder or a replay comparison round-trips exactly: object keys sorted, numbers finite, parsed with `float_roundtrip`. A value derived and then logged is rounded to its meaningful precision at the source.

## Verification

- Run `cargo xtask verify` for workspace tests (`cargo nextest run --locked --workspace --all-features`), the Lean build and shared traces. Use `cargo xtask verify --full` for Rust extraction and fresh kernel replay as well. See [setup](lean/README.md#run-the-checks).
- Lint: `cargo clippy --workspace --all-targets --all-features`, with `CARGO_BUILD_WARNINGS=deny`. Clippy covers `cargo check`, so never run a standalone `cargo check --workspace`.
- Format: `cargo fmt --all --check`.
- Docs: `cargo doc --workspace --no-deps --all-features` and `cargo doc -p runvil-engine --no-deps`, `cargo doc -p runvil-harness --no-deps`, and `cargo doc -p runvil-host --no-deps` (default features), all with `RUSTDOCFLAGS="-D warnings"`. Clippy does not run rustdoc lints, so never skip these.
- Facade surface: `cargo +<nightly> xtask api --check`, with the nightly named in `crates/build-xtask/src/api/toolchain.rs` and `CARGO_BUILD_WARNINGS` unset (`Remove-Item Env:CARGO_BUILD_WARNINGS` in PowerShell). It checks all three facades for references to private items, re-exports of shared items, and differences from their listings, `crates-engine/runvil-engine/public-api.txt`, `crates-harness/runvil-harness/public-api.txt`, and `crates-host/runvil-host/public-api.txt`.
- Custom lints: `cargo dylint --all -- --locked --workspace --all-targets --all-features`, with `cargo-dylint` and `dylint-link` installed. The lints and their UI tests live in `cppalliance/dylints`, at the `rev` the root `Cargo.toml`'s `[workspace.metadata.dylint]` pins; a new lint lands there first.
- Structural checks: `cargo test -p build-xtask`.
- Deslopfy: `cargo deslopfy` (rules and exclusions live in `deslopfy.toml`).
- Wording: `node --test tools/docs-claims.mjs`, from any directory. It needs Node and no install.

## Structural Rules

- If Cargo rejects a dependency cycle, the design is wrong, not the graph.
- Pseudo-random test input comes only from a fixed seed that the failure prints. Temporary directory names come from the test's name, the process id, and a counter.
- A file holds one concept and has no length limit. Split a file only when it holds a second unrelated concept.
- Production code uses the standard module layout: `foo.rs`, with `foo/bar.rs` for its children. No `#[path]`, and no inline `mod` blocks. A module never has exactly one child file (tests aside): merge it, or make it a peer module `foo_bar.rs` declared beside `foo.rs`.
- Test code goes at the bottom of the file under test in a `#[cfg(test)] mod tests { }` block when practical (if in doubt, beside), and otherwise in `foo-tests.rs` beside it, wired with `#[path = "foo-tests.rs"] mod tests;`. A big test file may split by topic into siblings named after it, `<stem>-<topic>.rs` (so `foo-tests-topic.rs`). These are the only files wired with `#[path]`, apart from the cfg-selected platform files in `crates/runvil-vfs/src/real.rs`, so a hyphen in a file name means test code. Top-level `tests/` and `benches/` trees follow Cargo's conventions.
- Crates outside the Engine and Harness keep their older layout until their own pass.
