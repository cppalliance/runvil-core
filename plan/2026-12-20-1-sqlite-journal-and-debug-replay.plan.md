---
name: SQLite Run Journal and Debug Replay in runvil-core
status: in_progress
---

# SQLite Run Journal and Debug Replay (`runvil-core`)

This file is the durable instruction and progress record across context compactions. Update the checklist below after every tested commit.

## Goal

Port the Workshop `run-journal` crate into `runvil-core` as `crates/runvil-journal` backed by SQLite (`rusqlite` with `bundled` and WAL mode on a dedicated writer thread per `Journal`), then extend it with the debugging and replay primitives needed by `runvil-agent`:

1. Wrap Packs installed by any `HostBuilder` step (including C-ABI library Plugins and linked built-in Plugins) without changing the `runvil` facade surface.
2. Live event/record observation and breakpoints (`StopCondition`: before section, after section, next section, next effect, with optional `task_id` filter for concurrent fanout arms).
3. Prefix fork and replay (`Journal::fork` with `ForkPoint`: record index, before section, after section, or pause point) so an edited prompt can replay earlier steps with zero LLM or tool re-execution and cut over to live execution at the chosen step.
4. Store and VFS materialization (`materialize`) that replays recorded `Vfs` effects through `runvil::vfs::VfsRef` to reconstruct every prompt store (by chain ID) and virtual tool filesystem at any record index, both in memory and exported to disk.
5. Run listing and inspection queries (`runs`, `run_summary`, `records`, `section_timeline`) so Hosts and AI agents can audit every effect, answer, event, and intermediate file.

## Guardrails and Rules

- Follow the Rust rulebook (`tools-public/rulebooks/rust-rulebook.md`) and `runvil-core`'s `AGENTS.md`.
- `runvil-core` rules that override generic defaults:
  - No doctests anywhere in workspace crates (`build-xtask` `no_doctests` check).
  - Spell `Debug` as `fmt::Debug` with `use std::fmt;` (`build-xtask` `debug_spelling` check).
  - Inherit `[lints] workspace = true` in `crates/runvil-journal/Cargo.toml`.
  - Keep `AGENTS.md` and `## Invariants` docs using capitalized `Engine`, `Harness`, `Host`, and `Plugin` (`node --test tools/docs-claims.mjs`).
  - No `unwrap`/`expect` in library code (`clippy::unwrap_used` and `clippy::expect_used` denied).
- Never include local drive or workstation paths in repo files or commit messages.
- Stay on `master` (no topical branches).
- Create individual, tested commits per step.

## Verification Commands (`runvil-core`)

Run before every commit:

```powershell
cargo fmt --all --check
$env:CARGO_BUILD_WARNINGS = "deny"; cargo clippy --workspace --all-targets --all-features
cargo nextest run --locked --workspace --all-features
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --workspace --no-deps --all-features
cargo test -p build-xtask
cargo deny check
cargo deslopfy
node --test tools/docs-claims.mjs
```

## Steps and Progress

- [x] **Step 1 (Plan)**: Add this plan file and point to it from `AGENTS.md`.
- [x] **Step 2 (Port `runvil-journal` on SQLite)**: Create `crates/runvil-journal` using `rusqlite` (`default-features = false, features = ["bundled"]`), WAL mode (`journal_mode = WAL`, `synchronous = NORMAL`, `foreign_keys = ON`, `busy_timeout = 5000`) with separate WAL reader/writer connections and synchronous close on drop, port all unit and integration tests from Workshop's `run-journal`, and pass the full `runvil-core` verification suite.
- [x] **Step 3 (Host Plugin wrapping, breakpoints, and live observation)**: Add `Session::wrap_packs`, `Session::bind_control`, `Session::with_breakpoint` (`StopCondition`), `Session::with_observer` (`RecordObserver`), `BreakpointHit`, and `paused` / `paused_at_seq` persistence to `runvil-journal`, with tests covering section breakpoints, task-filtered fanout breakpoints, single-section stepping, and C-ABI/linked Plugin wrapping.
- [x] **Step 4 (Prefix fork and live cutover)**: Add `Journal::fork` (`ForkPoint`: `Record`, `BeforeSection`, `AfterSection`, `PauseOrEnd`) creating a new self-contained run linked to `parent_run_id` that replays the selected prefix with zero re-execution of earlier LLM/tool calls and cuts over cleanly to live execution even when later sections of the prompt were edited. Test multi-step pipeline edit-and-replay and stepping loops.
- [ ] **Step 5 (Store and VFS materialization + run inspection)**: Add `materialize` (in-memory snapshot + disk export of every prompt store by chain ID and tool VFS at any record cutoff) and `Journal::runs` / `Journal::run_info` / `section_timeline`, with unit and integration tests covering `Write`, `Append`, `StrReplace`, `Delete`, `execute` child stores, and tool file writes.
- [ ] **Step 6 (Polish & remove temporary active-plan pointer if finished)**: Verify all `runvil-core` checks pass cleanly after every step and update this file to `status: completed`.
