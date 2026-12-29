# runvil-plugin-web

The web Plugin for runvil, built as a dynamic library. It depends on `runvil-plugin-sdk` from `cppalliance/runvil-plugin-api` and `host-client` from `cppalliance/runvil-core`, and on no Engine, Harness, or `runvil-host` facade crate.

## Definitions

These terms have exactly one meaning each, everywhere in this repository, as in the Engine's repository. Write them capitalized.

- **Engine**: the crates that parse a prompt and step a run. They never see a Plugin.
- **Harness**: the crates that step the Engine and perform its effects. The Harness's loader is the only code that calls this Plugin's entry point in production.
- **Host**: an application that runs prompts through the Harness, such as Agent. The Host chooses which Plugins load.
- **Pack**: code which installs an optional native prelude, an optional Lua prelude, and zero or more tools.
- **Plugin**: an entry point which installs zero or more Packs. A library Plugin is a dynamic library that exports `runvil_plugin`.

Anything else gets a qualified lowercase name, such as Rust's built-in test harness. Names defined outside this repository are used exactly as defined.

## Principles

- Design for human review. A reviewer reads one crate at a time: its code, its surface, and the items it names from other crates. Keep all three small.
- Do more with less. Before building, check whether an existing facility subsumes the work: reuse one, else make the smallest improvement that enables the feature, else add a new facility, which needs a material benefit beyond tidiness.
- Error and status messages assume a model reads them: concise, factual, and self-contained, naming what is missing or unmet with required versus actual.
- There are no users and no stored data to preserve, so backward compatibility does not matter: change formats, schemas, and APIs freely.

## Engineering

- Prefer types and compiler checks, then behavior tests. Gate on yes/no properties, never on a score threshold that ordinary work edits.
- Behavior changes ship with tests in the same change. Preserve behavior tests during refactors.
- Prompt-authoring help stays synced with the code: tool authoring docs live at the repository root in `docs/tools/fetch.md` and `docs/tools/search.md` (embedded into `Plugin::tool_help` via `include_str!`), so whenever any tool's behavior, schema, limits, or output format changes, update those files in the same change. Do not duplicate JSON parameter schemas in `docs/tools/fetch.md`, `docs/tools/search.md`, or `tool_help`, because the Harness synthesizes them from `Pack::tools`. `docs/plugin-web.md` and `PackInfo::help` are reserved strictly for Lua and native preludes (UTF-8 Markdown up to 128 KiB, with headings starting at `#`), so `runvil/web` leaves `PackInfo::help` empty.
- The Plugin crate depends on `runvil-plugin-sdk`, `host-client`, and outside libraries alone, and writes no `unsafe`. The SDK owns the C boundary. The only `unsafe` in the repository is in the example `crates/plugin-web/examples/load-dll.rs`, which opens the built library as a Host's loader does.
- The fetch tool is the server-side request forgery (SSRF) boundary between a URL that a model chose and the network. The fetch policy checks every URL that a model or a redirect names, and every address such a URL resolves to. An address that is not public is refused unless the policy grants that exact host and address.
- No fetch sends an ambient identity on any hop. The fetch client has no proxy, no cookie store, no automatic `Referer` header, and no default credentials.
- The search tool delegates to `host_client::WebSearchClient` for direct Brave Web Search. On each call, the Host's version 1 `runvil/web-search` resource must supply `provider: "brave"` and `api_key`. The Host may set `base_url` and `max_rps`. A missing or invalid entry fails before sending. Search honors system proxies; fetch disables them.
- Every Plugin receiving the search resource can read the Brave key. Hosts must trust those Plugins. Agent keeps the resource for the active run and picks up a key change or removal on the next run.
- Each loaded `Web` owns one search client. Its clones share HTTP pools and one limiter per Brave key across Hosts, prompts and Packs. Core paces every attempt, including retries. Changing the URL or rate preserves the key's existing spacing and cooldown. A different key proceeds independently. Switching back honors the old key's remaining wait.
- The initial wait precedes the 30-second exchange timeout, which includes retries. Cancelling a queued search consumes no send opportunity. A cooldown already reported by Brave still applies to other calls using that key.
- `host-client` keeps the Brave key inside `SecretString`, sends it only in `X-Subscription-Token`, strips it on cross-origin redirects, and redacts it from upstream error bodies. Keep keys out of tool output, error messages and `Debug` text. Resource-parse failures must never quote the Host's resources.
- A library Plugin links its own copy of tokio and cannot use the Host's runtime, so the Plugin instance owns one. Every request runs as a task on it, and the tool call that awaits the task aborts it when the call is dropped. The runtime's two worker threads drive the sockets and the timers of every request, so work that only computes for long, such as rendering a page to markdown, runs on a thread the runtime starts for blocking work. Dropping the instance drops the runtime, which joins its threads, so an unload leaves no thread behind.
- A Plugin shares its process with the Host, so nothing here installs process-global state, such as a panic hook, a logger, or a default crypto provider (`clippy.toml` bans the functions that install them), and nothing starts a thread that outlives the Plugin's unload. What every run shares lives in the Plugin instance and never in a `static`, so an unload frees it.
- Comments explain a non-obvious constraint, ordering requirement, or workaround. A platform or external-bug workaround cites its upstream issue URL.

## Verification

- Tests: `cargo nextest run --locked --workspace --all-features`, with `cargo-nextest` installed. It runs no doctest, so an example in a doc comment is fenced as `text`.
- Lint: `cargo clippy --locked --workspace --all-targets --all-features`, with `CARGO_BUILD_WARNINGS=deny`.
- Format: `cargo fmt --all --check`.
- Docs: `cargo doc --locked --workspace --no-deps --all-features --document-private-items`, with `RUSTDOCFLAGS="-D warnings"`. Almost every item here is private, so the flag is what makes rustdoc check their docs. Clippy does not run rustdoc lints, so never skip this.
- The library Plugin: `cargo build --locked -p plugin-web --release`.
- Supply chain: `cargo deny check`, with `cargo-deny` installed. It holds the dependency tree to `deny.toml`: its advisories, its licenses, and its sources. CI also runs `cargo audit`, and it checks that `ring` stays out of the dependency graph, so the library links one rustls crypto backend.
- Custom lints: `cargo dylint --all -- --locked --workspace --all-targets --all-features`, with `cargo-dylint` and `dylint-link` installed. The lints live in `cppalliance/dylints`, at the `rev` the root `Cargo.toml`'s `[workspace.metadata.dylint]` pins.
- Structural checks: `cargo test -p build-checks`.
- The library as a Host loads it, by hand: after the release build, `cargo run --locked -p plugin-web --release --example load-dll -- <library> <https URL>` opens the built library, loads the Plugin from it, and fetches the page. It needs the network, so CI builds the example and does not run it.

## Structural Rules

- A file holds one concept and has no length limit. Split a file only when it holds a second unrelated concept.
- Size limits sit on functions and types. Clippy holds a function to 100 lines and 7 arguments (`clippy.toml`). `cargo test -p build-checks` holds a type to 25 inherent methods, summed across every `impl` block in its crate, and a struct to 12 named fields. Split an oversized type by responsibility; a new entry in the allowlist in `crates/build-checks/src/type_size.rs` is a design decision with a reason, never a way to make a change pass.
- Production code uses the standard module layout: `foo.rs`, with `foo/bar.rs` for its children. No `#[path]`, and no inline `mod` blocks. A module other than the crate root never has exactly one child file (tests aside): merge it, or make it a peer module `foo_bar.rs` declared beside `foo.rs`.
- Test code goes at the bottom of the file under test in a `#[cfg(test)] mod tests { }` block when practical (if in doubt, beside). Otherwise it goes beside that file, in `foo-tests.rs`, wired with `#[path = "foo-tests.rs"] mod tests;`, or in `foo/tests.rs`. A big test file may split by topic into siblings named after it, `<stem>-<topic>.rs`: `foo-tests-topic.rs` beside `foo-tests.rs`, and `fetch/tests-body.rs` beside `fetch/tests.rs`. These are the only files wired with `#[path]`, so under `src/` a hyphen in a file name means test code. A helper that the tests of several modules share is a module of its own, declared under `#[cfg(test)]` in the crate root. Top-level `tests/` and `examples/` trees follow Cargo's conventions.
- Pseudo-random test input comes only from a fixed seed that the failure prints.
