# Compare one help edit

Run from the repository root with the debug Agent and matching helpbench Plugin already built. In Agent settings, configure the unsloth endpoint for `unsloth/Llama-3.2-3B-Instruct-GGUF` and openai-responses for `gpt-6.3-astra`. Keep credentials there. A live launch sends tasks to the `subject` role and answers, criteria and help text to `default`. It can incur charges.

Before opening the workspace, check that `help/` and `crates-tools/help/optimizer/tasks.jsonl` exist. Create the ignored `help-work/` directory. Keep the source tree unchanged during the comparison. Stage only `target/debug/plugin_helpbench.dll` in a dedicated `target/helpbench-plugins/` directory, outside the debug output and writable scratch. From PowerShell:

```powershell
New-Item -ItemType Directory -Force help-work, target/helpbench-plugins | Out-Null
Copy-Item target/debug/plugin_helpbench.dll target/helpbench-plugins/
./target/debug/runvil.exe --workspace crates-tools/help/optimizer --workdir . --plugins-dir target/helpbench-plugins --no-user-plugins --no-system-plugins optimize.md
```

The directory option retains linked Plugins. The workspace enables std and helpbench. The renderer uses its own linked Pack catalog. Only scratch is writable.

One run compares 100 ordered tasks twice. Each fanout uses up to 20 workers or the lower application ceiling. `subject` gets a fresh conversation and only the help tool, with up to eight rounds and eight lookups per trial. `default` grades each nonblank completed answer once and has eight rounds to propose one unique replacement in an existing page. The Plugin validates the complete candidate before its fanout.

The returned JSON names the results directory and winning tree under `help-work/`. Each run keeps separate baseline and candidate trees. Read `comparison.json` for the effective concurrency, counts and regressed task IDs. Any lost pass rejects the edit. Otherwise more passes win, then fewer returned UTF-8 bytes as a token proxy, then fewer lookups. Exact ties keep the baseline.

`baseline.jsonl` and `candidate.jsonl` record answers, verdicts, exhausted or failed trials and ordered queries with response sizes and excerpts. Sizes include lookup errors and count the full response. The copies use LF line endings. Review the winning tree before applying changes manually. A canceled or failed run can leave partial files. Only a completed comparison with a valid `comparison.json` selects a winner.
