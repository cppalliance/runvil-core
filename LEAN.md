# Resume Engine verification

Use the existing **detached** `lean` worktree. Keep it in place. The last verified code is `b05b8a9b` on the approved base `8f00c6c6`. Local `master` was at `3839f06f` and has separate changes. Use Windows Git for this worktree. No new branches or merge commits. Get authorization before another rebase.

## Evidence and limits

The fresh Lean kernel replay passed for 1,881 registered claims and all 27 effect traces passed. All 316 extraction checks passed across the sweep and targeted reruns. Workspace nextest passed 4,866 tests with 52 skipped. This includes isolated fixes for Markdown diagnostic strings, retained section names and timer labels.

Verification remains partial. Read [progress](lean/Progress.md), [per-file evidence](lean/Synopsis.md), [findings](lean/Findings.md), [trust limits](lean/README.md) and [proof rules](lean/AGENTS.md). Models rely on explicit contracts for library calls and external effects. Copy counts exclude allocator overhead unless measured.

## Next proof

Connect [timer registration](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/tasks/TimerRegistration.lean) to [reservation history](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/chain/FreshPaths.lean). Prove that neither a grant nor a refusal can cause a timer to overwrite an existing task. Then connect compiled `dispatch_spawn` to `FreshPaths.installed` and [arena growth](lean/Runvil/crates-engine/runvil-runtime/src/execute/scheduler/admission/Growth.lean). Track the correspondence between live Rust slots, lineage counters and registered task keys. Today that correspondence is assumed.

Register claims in [Runvil.lean](lean/Runvil.lean). Update the synopsis and progress. Checkpoint about every 15 minutes. Commit each Lean-discovered bug separately with Rust, regression, proof and a message identifying the failure.

## Run locally

On this machine, start in PowerShell 7. The bundled tools and build outputs are ignored.

```powershell
Set-Location C:\Users\Vinnie\cursor\lean
git status --short --branch
git log -3 --oneline
$env:Path = (Resolve-Path lean/.tools/lean-4.36.0-windows/bin).Path + ";" + $env:Path
Push-Location lean
try { lake build && lake test } finally { Pop-Location }
```

Run the affected Rust tests and check the compiled Rust projection after any implementation change. Replace the adapter name below as needed. Omit `--only timer_registration` for the full sweep. Use `--write` only for intentional updates and review the diff.

```powershell
wsl.exe -d Ubuntu --exec bash -lc 'export PATH="$PWD/lean/.tools:$PATH" CARGO_TARGET_DIR="/tmp/runvil-lean-$UID/target"; python3 -B lean/extract.py --only timer_registration'
cargo nextest run --locked --workspace --all-features
```

Before a checkpoint run `lake env leanchecker --fresh Runvil` from `lean/`. For a new machine follow [setup](lean/README.md#run-the-checks). Full extraction uses Linux x86-64 or WSL, Python 3.11+ and `bash lean/check-extraction.sh` from the repo root.

## Normal build and CI

- **Local** — Keep Cargo builds independent. Run focused extraction while editing. The current [pre-push hook](.githooks/pre-push) does not run Lean. A combined test command on Linux with the toolchains installed can run the following from the repo root.

```bash
set -e
cargo nextest run --locked --workspace --all-features
bash lean/check-extraction.sh
(cd lean && lake build && lake test && lake env leanchecker --fresh Runvil)
```

- **GitHub Actions** — This worktree's [CI workflow](.github/workflows/ci.yml) already compares Rust, builds Lean and runs the traces on Ubuntu. The job is absent from the recorded master revision. Add `lean` to `ci-green.needs` alongside all existing jobs. Add a step after the Lean action with `working-directory: lean` and `run: lake env leanchecker --fresh Runvil` for the same replay used here.
- **Enforcement** — Test on a clean runner and confirm stale extraction or a failed proof turns the aggregate check red. Require `ci-green` for master in the GitHub ruleset. See [job dependencies](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#jobsjob_idneeds) and [required checks](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches#require-status-checks-before-merging). These are proposed changes. No remote settings or hooks were changed.
