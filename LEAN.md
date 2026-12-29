# Resume Engine verification

Lean proof maintenance is paused. Revisit verification once the context crate stabilizes.

## Evidence and limits

Through the [queue removal fix](lean/Findings.md), `cargo xtask verify --full` passed with 328 matching Rust extractions, 4,898 passing tests, 52 skipped, 1,980 registered claims, 27 traces and fresh replay. The movement bound assumes the reviewed Rust 1.99 deque implementation. A scattered removal may shift more survivors than removing from the nearer end. [Drift examples](lean/README.md#can-a-rust-change-leave-a-proof-out-of-date) cover platform limits.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof after verification resumes

After the rebase, rerun full verification and review changed helpers. [Receipt construction](lean/Runvil/crates-engine/runvil-runtime/src/execute/run/Receipt.lean) and [tool replies](lean/Runvil/crates-engine/runvil-runtime/src/execute/run/ReceiptReply.lean) are checked. Continue with receipt serialization in [run.rs](crates-engine/runvil-runtime/src/execute/run.rs) including failure records and copy costs.

Register claims in [Runvil.lean](lean/Runvil.lean). Update the synopsis and progress. Checkpoint about every 15 minutes. Commit each Lean-discovered bug separately with Rust, regression, proof and a message identifying the failure.

## Run locally

Run `cargo xtask verify` for Rust workspace tests, including the shared trace regression. Lean proof maintenance is paused. Revisit verification once the context crate stabilizes. See [manual checks](lean/README.md#run-the-checks) for the preserved tools.

After a Rust rewrite, start with the intended caller behavior and find the relevant claims in the [synopsis](lean/Synopsis.md). A mismatch can show changed definitions or stop at a guard that needs review. Matching definitions can still miss an unmodeled change. Check changed helpers and assumptions, then try a deliberate violation in a temporary copy. Fresh replay rechecks the Lean proof and cannot find an omitted requirement.

For one adapter run `bash lean/check-extraction.sh --only timer_registration` in Linux or WSL from the repo root. Use `--write` only for intentional changes and review the diff.

## GitHub Actions

CI runs Rust checks while Lean verification is paused. Review changed assumptions when resuming proof work.
