# Resume Engine verification

Resume in the detached `lean` checkout, based on `e6946f12`. Use Windows Git on this machine. Check local `master` before integrating.

## Evidence and limits

Through the [slot counter fix](lean/Findings.md), `cargo xtask verify --full` passed with 326 matching Rust extractions, 4,896 passing tests, 52 skipped, 1,963 registered claims, 27 traces and fresh replay. Changing the root index, double charging or cloning the table failed extraction or comparison in temporary Rust copies. The map can cost more for dense nested workloads.

The [parent wakeup proof](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Deferred.lean) brings the register to 1,968 claims. The build, 27 traces, four affected extraction checks and fresh replay of Waiting and its dependencies passed. Letting a timer take a waiting caller’s resumption ticket changed the generated code and broke the proof.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof

A root with one slot admits only the first of two queued spawns. The following pass still builds the [ranking](crates-engine/runvil-runtime/src/execute/scheduler/admission.rs) for a blocked spawn. Check the no-capacity case in [SpawnAdmission](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/SpawnAdmission.lean) and measure scratch storage. Then check the outstanding effect callbacks for synchronous callers.

Register claims in [Runvil.lean](lean/Runvil.lean). Update the synopsis and progress. Checkpoint about every 15 minutes. Commit each Lean-discovered bug separately with Rust, regression, proof and a message identifying the failure.

## Run locally

Install [the tools](lean/README.md#run-the-checks). On this machine, from either checkout in PowerShell 7, the ignored Lean installation is available in the detached worktree.

```powershell
git status --short --branch
git log -3 --oneline
$env:Path = (Resolve-Path ../lean/lean/.tools/lean-4.36.0-windows/bin).Path + ";" + $env:Path
cargo xtask verify
```

Use `cargo xtask verify --full` before handoff. It runs workspace tests, compares all Rust extractions on Linux x86-64 or the default WSL distribution, builds Lean, runs shared traces and replays proofs in a fresh kernel. The shorter command skips extraction and fresh replay. Ordinary Cargo builds stay independent of Lean.

After a Rust rewrite, start with the intended caller behavior and find the relevant claims in the [synopsis](lean/Synopsis.md). A mismatch can show changed definitions or stop at a guard that needs review. Matching definitions can still miss an unmodeled change. Check changed helpers and assumptions, then try a deliberate violation in a temporary copy. Fresh replay rechecks the Lean proof and cannot find an omitted requirement.

For one adapter run `bash lean/check-extraction.sh --only timer_registration` in Linux or WSL from the repo root. Use `--write` only for intentional changes and review the diff.

## GitHub Actions

The [CI workflow](.github/workflows/ci.yml) runs Lean for changes under `lean/` or manual dispatch with `lean=true`. A Rust-only change skips Lean and `ci-green` accepts a skipped job. Run `cargo xtask verify --full` for a Rust rewrite. Review every assumption affected by the change even if extraction matches. A projection can omit behavior and a library contract can change. Update the caller regression and the theorem together when the intended guarantee changes.
