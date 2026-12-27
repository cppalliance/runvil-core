---
name: Runvil Host Split
overview: Rename the prompt facade to runvil-harness and build runvil-host as the full application facade. Keep every Engine crate and the Lua VM out of Host, keep the Harness executor-independent, and migrate Lean alongside Rust. Limit this work to Runvil Core.
todos:
  - id: lean-handoff
    content: Verify the stopped Lean checkpoint and fast-forward clean Core master to its exact tip.
    status: pending
  - id: harness-name
    content: Rename the prompt facade and migrate all in-workspace callers, API checks and CI selectors.
    status: pending
  - id: shared-contracts
    content: Move VFS and shared tool vocabulary with their Lean proofs and extraction adapters.
    status: pending
  - id: native-split
    content: Separate the native callback contract from the Lua VM and finish moving the Rust Plugin contract.
    status: pending
  - id: host-plugins
    content: Extract the loader, resources and reusable Plugin lifecycle with Host-only consumer tests.
    status: pending
  - id: harness-consumer
    content: Use the shared lifecycle from the Harness and keep prompt policy, full help and replay there.
    status: pending
  - id: host-facade
    content: Consolidate client services behind runvil-host and retire harness-client without introducing a Tokio dependency into the Harness.
    status: pending
  - id: verify-boundaries
    content: Verify dependency graphs, facade snapshots, integration tests and full Lean coverage, then document downstream migration.
    status: pending
isProject: false
---

# Separate Runvil Host from the prompt Harness

Design the API around two independent callers: a small Rust application with its own loop and the prompt Harness. Core owns Plugin installation, attachment, execution and cleanup. Each application decides when to create, reuse and release each scope.

```rust
use runvil_host::{HostResources, PluginSet};

let (set, reports) = PluginSet::builder().with_plugin(entry).build();
app.check_installation(&reports)?;
let attached = set.attach();
let mut run = attached.begin_run(HostResources::new());
let search = run.pack("acme/search").await?;
```

`run.pack` returns a ready `Arc<dyn Pack>` for that run. A batch worker can start a run per job; a long-lived application can reuse one across requests. The application controls tool offers, approvals and per-call file access. A prompt application can pass the same set to `runvil_harness::Host::builder(finder).with_plugins(set).build()`. The Harness starts a fresh run per prompt execution.

Assistant will refactor against the landed API. Its private `PluginSet`, cache layout and conversation lifetimes are application choices, not compatibility requirements for Core.

## Keep Lean green

**Keep verification enabled throughout. Confidence: high.** [Extraction](lean/extract.py) derives Rust targets from proof paths. A successful Lean build alone can miss a broken connection to Rust.

- After the current proof commit finishes and its owner pauses, confirm both checkouts are clean, capture the exact tip and verify master is its ancestor. Run [full verification](crates/build-xtask/src/verify.rs) on that tip, record the adapter, theorem and trace inventory, then fast-forward local Core master to it. Stop if either tip changes, verification fails or history diverges.
- At each move, migrate the matching [proof tree](lean/Runvil/), extraction paths, imports, [theorem audit](lean/Runvil.lean) and [synopsis](lean/Synopsis.md) together. Compare affected extractions and run `cargo xtask verify` at each checkpoint. Review generated differences and account for every prior check. Repeat full extraction and fresh kernel replay before landing.

## Migration order

1. **Rename the prompt facade in isolation.** Move [the current facade](crates-harness/runvil/) to `crates-harness/runvil-harness`. Change the package, `runvil_harness` imports, [workspace](Cargo.toml), lockfile, Core consumers, examples, API listing, docs and CI selectors together. Retire the old library name. Preserve prompt syntax, vendor names, credential identifiers and wire formats.
2. **Split the shared contracts.** Move the std-only [VFS](crates-engine/runvil-vfs/) and [Rust Plugin contract](crates-engine/runvil-plugin/) under `crates/`. Move [ToolCallOrigin and its codec](crates-engine/runvil-engine-types/src/tools.rs) and the common reserved-ID check beside `ToolCaller` and `PackId` in `runvil-types`. Import shared values directly. Keep the prompt catalog, declarations and roster in the Engine.
3. **Break the native prelude dependency before finishing the Plugin move.** Put the typed opener, callback interface and value handles in a small VM-free `runvil-prelude` contract. [The loader](crates-harness/harness-plugin-loader/src/lua.rs) owns C calls and library lifetimes. [The Engine](crates-engine/runvil-lua/src/prelude/native.rs) implements the interface and executes preludes. Preserve the C ABI, scoped callback frames, native-before-source ordering and teardown. Test this boundary separately.
4. **Extract the reusable Plugin lifecycle.** Move the loader to `host-plugin-loader`. Build `host-plugins` from [installation](crates-harness/harness-runner/src/plugins.rs) and [Pack bindings and execution scopes](crates-harness/harness-runner/src/packs.rs). Share ordered reports, winning registrations, catalog queries, attachments, lazy per-Plugin runs and readiness. Keep slots private. Ordinary attachment isolates refusals; selected attachment validates names/settings and fails as a unit. Keep load credentials, attachment settings and call resources distinct. Selection happens after credential delivery.
5. **Make the Harness a consumer.** Its only production dependency into the Host family is `host-plugins`. Keep built-in Packs, prompt requirements, concurrent preparation, cancellation, effects, snapshots and replay in `harness-runner`. Split [help](crates-harness/harness-runner/src/help.rs) into Host metadata queries and `runvil_harness::help(&set, scopes)` for the full manual before attachment. `Host::help` uses the selected view and the existing Markdown renderer.
6. **Assemble the full Host facade.** Move [client implementations](crates-client/) to `crates-host/` as `host-providers`, `host-client`, `host-keys` and `host-mcp-registry`. Expose Plugins, VFS, client/provider APIs, keys, registry and search resources unconditionally through `runvil-host`. Keep `HostResources` in a small `host-resources` crate shared by the loader and search helper. Retire [harness-client](crates-client/harness-client/src/lib.rs): move `provide_web_search` to `host-client` and let the Harness `Timer` accept `Arc::new(tokio::time::sleep)` via a callable implementation. Keep mixed integration tests with the Harness or Journal. Speech, concrete Plugins and Journal stay separate.

The client moves can be prepared alongside the Plugin work after the rename. Sequence shared manifest, API snapshot and proof-index changes on master.

## Acceptance

- Extend [product checks](crates/build-xtask/src/product.rs) and [facade checks](crates/build-xtask/src/api/load.rs) with each move. Check resolved normal and build dependencies across features and targets. Host excludes every Engine and Harness crate, `mlua` and Lua builds. Harness excludes the full Host facade, HTTP clients, Tokio and keyrings. Preserve the VFS dependency test, unsafe ownership and shared-type rules.
- Exercise Rust and linked C Plugins in a standalone Host. Verify repeated calls in one run, two isolated runs on one attachment, sibling Packs sharing one Plugin run, failed selection, credential scope, cancellation and teardown. Retain dynamic-library, prompt help, replay and live broker tests. Check all three public API listings, formatting, lints, docs, wording, Windows and Linux tests and [CI](.github/workflows/ci.yml) with Lean still required.
- Update [Core’s design decisions](decisions/harness-and-host.md) and [README](README.md) with the import and lifetime migration. Defer changes to Assistant, Agent and other repositories until Core lands.
