# Runvil Core

NEVER name specific things in any AGENTS.md which can go stale.

Keep all Rust code inside top-level directories named `crates/` or `crates-<family>/`.

Each independent component is its own Cargo workspace to isolate lockfiles, features, and builds.

Keep local checks aligned with CI: if it passes locally, it should pass remotely.

Fix warnings and surplus output at the source so tool output stays quiet and cheap.

While major version is 0, there are no users: never add backward-compatibility features or legacy code, and never describe how it used to work.

Never commit plan files or scratch logs to the repository.

Every crate has an `AGENTS.md` starting with `# <crate-name>` and one short paragraph (under 80 words) in plain, short sentences without chained clauses: one sentence stating its single responsibility, one stating what it refuses to own or depend on, and up to two on its most surprising constraints. Omit lists of files, types, tools, Packs, and dependencies, and do not repeat root rules. If a crate's responsibility does not fit in one sentence, split the crate.

A line stays in any `AGENTS.md` only if it is non-obvious (not clear from code, types, or manifests), stale-proof (names no files, symbols, counts, or dependency lists), at the right level (applies to everything below it without repeating an ancestor), and actionable (prevents a real mistake or changes an edit decision). Rewrite a critical rule without the names if it fails only stale-proof; otherwise move detailed behavior to code comments or docs.

---

<!-- Stuff below here is old, stuff above is the new stuff -->

See [workspace layout](README.md#crates). Before editing a crate, read its `## Invariants` in `src/lib.rs` or `src/main.rs` where present. For proofs follow [Lean guidance](lean/AGENTS.md).

## Definitions

Capitalize these terms in comments, docs, rules and plans:

- **Engine** (`crates-engine/`): parses prompts and steps deterministic runs, yielding outside work as effects.
- **Harness** (`crates-harness/`): sole production prompt runner. Steps the Engine, performs and answers effects, and records runs through the Host's recorder.
- **Host**: application choosing Plugins and review policy. It can use `runvil-host` independently, run prompts through `runvil-harness`, or use Engine parsing and event types.
- **Pack**: code which installs an optional native prelude, an optional Lua prelude, and zero or more tools.
- **Plugin**: an entry point which installs zero or more Packs.
- **Static Set**: tools rendered into the model's list. **Dynamic Set**: tools found and called through the Engine's two discovery tools. Both freeze at the section entry's first `models.loop` round.

Reserve Host in any case for the application. Qualify unrelated lowercase senses of Engine, Harness and Plugin. Preserve external names, crate spellings and verbatim quotes. In Engine crates and `runvil-vfs`, say “the caller”, never Host; mention Harness only to assign responsibility, not describe internals. Say Packs are installed and instantiated per run. `cargo xtask tidy` checks selected wording.

## Principles

- **Plugins are trusted components.** They run in the Host's process. The Host chooses what to share. Each Plugin loaded with the shared credential document can read the whole document, and each tool call through the C contract receives the full `HostResources` snapshot for that call. Resource names identify values, not access rights.
- **Plugins are decentralized and self-contained.** Each Plugin owns its behavior, permission policy, and enforcement. The Host provides generic mechanisms for integration and consent, independent of any Plugin's specifics.
- Keep Plugins additive. Adding a Plugin must not require the Host or Harness to recognize its name, parse its settings, or route resources specially for it. Trust in a Plugin does not extend to remote servers or their output.
- Explain current behavior, the author's obstacle and proposed change in plain words. Distinguish options from requirements.
- Prefer smaller crates. Minimize each crate's code, public surface and imports. Reuse or minimally extend existing facilities before adding one for material benefit. Prefer general primitives at equal cost.
- Error and status messages assume a model reads them: concise, factual, and self-contained, naming what is missing or unmet with required versus actual.
- Update affected [docs](docs/) alongside language, frontmatter, global, built-in Pack, prelude and tool changes. Check inline Pack help too. Limit each help file to 128 KiB (`RV_MAX_HELP`). Start language, Engine global and Plugin pages with `#`; Plugin pages cover preludes only. Tool notes use headings or bullets; help generates schemas from the catalog.
- Break formats, schemas and APIs freely. Never bump format, schema or crate versions.

## Design decisions

Read the relevant [decision](decisions/) before changing behavior. Preserve reasoning readers cannot recover elsewhere: tradeoffs, rejected alternatives, failure modes and cross-crate constraints. Update when reasoning changes or code contradicts it, in the same change. Code wins.

State the observable rule briefly, then why. Keep quotes verbatim or remove their sentences. Omit inventories, paths, internals, test names, dates, history and wishlists. Settle small questions and record the choice.

## Engineering

- Prefer types and compiler checks, then behavior tests and deterministic fault injection. Gate on yes/no properties, never on a score threshold that ordinary work edits.
- Behavior changes ship with tests in the same change. Preserve product and behavior tests during refactors.
- A Cargo feature gates a real constraint such as a toolchain requirement or heavy native build, not product shape. Feature-disabled builds must not leak optional types into core paths.
- Runtime and serve paths never compile native dependencies or invoke build tools.
- Unsafe code stays in its explicitly owned boundary.
- Depend directly on `runvil-types` for shared items. Import original names from `runvil_types`; only that crate may re-export them. Public signatures may use them.
- Engine and Harness crates report every failure as the universal `runvil_types::Error`. A new failure is a new `ErrorCode` variant in its hundreds family with a never-used number, plus an `ErrorFact` variant only when no key names the value. No other error enum or struct, `thiserror` derive, or `impl std::error::Error`; a foreign cause joins through `Error::with_cause`. Allowed: `VfsError` in `runvil-vfs`, throwaway test error types, crate-private `Err` markers that the caller turns into `Error`, and pairs such as `InjectFailure`.
- Comments explain a non-obvious constraint, ordering requirement, or workaround. A platform or external-bug workaround cites its upstream issue URL.
- JSON that reaches a recorder or a replay comparison round-trips exactly: object keys sorted, numbers finite, parsed with `float_roundtrip`. A value derived and then logged is rounded to its meaningful precision at the source.

## Verification

Run focused checks locally. The commands below describe integration checks; leave configuration variants to [CI](.github/workflows/ci.yml), including private runtime docs and nightly fixtures.

- Run `cargo xtask verify` for Rust workspace tests, including the shared trace regression. Lean proof maintenance is paused. Revisit verification once the context crate stabilizes.
- Lint: `cargo clippy --workspace --all-targets --all-features`, with `CARGO_BUILD_WARNINGS=deny`. Clippy covers `cargo check`, so never run a standalone `cargo check --workspace`.
- Format: `cargo fmt --all --check`.
- Docs: `cargo doc --workspace --no-deps --all-features` and `cargo doc -p runvil-engine --no-deps`, `cargo doc -p runvil-harness --no-deps`, and `cargo doc -p runvil-host --no-deps` (default features), all with `RUSTDOCFLAGS="-D warnings"`. Clippy does not run rustdoc lints, so never skip these.
- Facade surface: `cargo +<nightly> xtask api --check`, with the nightly named in `crates-build/build-xtask/src/api/toolchain.rs` and `CARGO_BUILD_WARNINGS` unset (`Remove-Item Env:CARGO_BUILD_WARNINGS` in PowerShell). It checks all three facades for references to private items, re-exports of shared items, and differences from their listings, `crates-engine/runvil-engine/public-api.txt`, `crates-harness/runvil-harness/public-api.txt`, and `crates-host/runvil-host/public-api.txt`.
- Custom lints: `cargo dylint --all -- --locked --workspace --all-targets --all-features`, with `cargo-dylint` and `dylint-link` installed. The lints and their UI tests live in `cppalliance/dylints`, at the `rev` the root `Cargo.toml`'s `[workspace.metadata.dylint]` pins; a new lint lands there first.
- Structural and wording checks: `cargo test --manifest-path crates-build/Cargo.toml` (or `cargo xtask tidy`).

## Structural Rules

- If Cargo rejects a dependency cycle, the design is wrong, not the graph.
- Pseudo-random test input comes only from a fixed seed that the failure prints. Temporary directory names come from the test's name, the process id, and a counter.
- A file holds one concept and has no length limit. Split a file only when it holds a second unrelated concept.
- For new Engine and Harness production modules use `foo.rs` and `foo/bar.rs`; merge a lone child or make it a peer `foo_bar.rs`. Avoid `#[path]` and inline modules except required facade groups. Leave other families' layouts for separate changes.
- Put unit tests last in `#[cfg(test)] mod tests` or, when unsure, beside the module via `#[path = "foo-tests.rs"] mod tests;` under `#[cfg(test)]`. Split by topic as `foo-tests-topic.rs`. Follow Cargo conventions in `tests/` and `benches/`.
