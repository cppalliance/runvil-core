# Resume Engine verification

Resume in the detached `lean` checkout, fast-forwarded to `716ad6f3`. Use Windows Git on this machine. Check local `master` before integrating.

## Evidence and limits

The baseline kernel replay passed for 1,881 claims. All 316 baseline extraction checks passed across the sweep and targeted reruns. Through `d82ccf56`, the build checked 1,903 registered claims. All 27 traces passed. Workspace tests passed 4,874 with 52 skipped. Targeted extraction checked the new scheduler, section and VM projections. Run the full gate again on a stable checkout before handoff.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof

[SectionJson](lean/Runvil/crates-engine/runvil-runtime/src/execute/section_context/SectionJson.lean) connects reserved entry IDs and inherited task paths to JSON. [SetupVm](lean/Runvil/crates-engine/runvil-runtime/src/execute/section_context/SetupVm.lean) checks ownership through injection. Follow the live cell into [Lua reads](crates-engine/runvil-lua/src/globals.rs), then check the actual frame installation arguments against the scheduler premises.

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
