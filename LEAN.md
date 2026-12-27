# Resume Engine verification

Resume in the detached `lean` checkout, fast-forwarded to `716ad6f3`. Use Windows Git on this machine. Check local `master` before integrating.

## Evidence and limits

The baseline kernel replay passed for 1,881 claims. All 316 baseline extraction checks passed across the sweep and targeted reruns. Timer, counter, spawn, child dispatch and chain progress extractions matched on `716ad6f3`. The registration work built 1,897 claims and passed 27 traces. Workspace tests passed 4,870 with 52 skipped.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof

[Child links](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/ChildLinks.lean) extends [spawn registration](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/Spawn.lean) to calls, execute and section IDs. Follow the reserved entry ID into [SectionContext](crates-engine/runvil-runtime/src/execute/section_context.rs), the emitted JSON and Lua's `sys.id`. Track path and string copies, including setup failures.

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
