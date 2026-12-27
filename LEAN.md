# Resume Engine verification

Work from the repository root. Use Windows Git on this machine. The original proof sweep used base `8f00c6c6`. The integration target is local `master` at `3839f06f`. The separate `lean` worktree is detached. Check both revisions before resuming and avoid parallel edits to the same files.

## Evidence and limits

The fresh Lean kernel replay passed for 1,881 registered claims and all 27 effect traces passed. All 316 extraction checks passed across the sweep and targeted reruns. Workspace nextest passed 4,866 tests with 52 skipped. This includes isolated fixes for Markdown diagnostic strings, retained section names and timer labels.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof

Connect [timer registration](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/TimerRegistration.lean) to [reservation history](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/FreshPaths.lean). Prove that neither a grant nor a refusal can cause a timer to overwrite an existing task. Then connect compiled `dispatch_spawn` to `FreshPaths.installed` and [arena growth](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Growth.lean). Track the correspondence between live Rust slots, lineage counters and registered task keys. Today that correspondence is assumed.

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

For one adapter run `bash lean/check-extraction.sh --only timer_registration` in Linux or WSL from the repo root. Use `--write` only for intentional changes and review the diff.

## GitHub Actions

The [CI workflow](.github/workflows/ci.yml) runs Rust tests and Lean in parallel. The Lean job checks all extractions, builds proofs, tests traces and runs fresh kernel replay. `ci-green` requires every job including Lean to succeed. After publishing, confirm a clean runner passes and require [the aggregate check](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches#require-status-checks-before-merging) for master in GitHub. Remote settings and hooks are unchanged.
