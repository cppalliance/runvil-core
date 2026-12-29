# Runvil help evaluation

**Round 27** tested the unified daemon CLI and MCP catalog. See [the reader trials](#round-27---find-an-operation-and-recover-its-result) for the current measurements. The release results through round 26 below cover Agent `9de2215` with Core `13868c19`. The reader trials tested model performance. Human readability still needs direct feedback.

### Final verification

- The locked release passed all nine line-read cases around 16 MiB and all nine version checks across root, direct and indirect prompts.
- The entry example ran offline, paused at record 7 and replayed successfully. Fresh MCP sessions served help, ran the hello prompt and distinguished null values from missing fields.
- The original chat's MCP connection reported `Transport closed`. Fresh bridges worked and shut down cleanly. No Runvil processes remained at the pause.

## How to resume the evaluations

When evaluations resume, start with round 28. Read the current results and open bugs below. The goal is to help a fresh model read, write and debug prompts quickly while keeping the prose readable for people. Favor a focused lookup and a working example. Keep related rules together and avoid adding a topic for every small question.

### Start from the tested build

Run these PowerShell commands from `runvil-agent`. The Agent on `help-evaluation` pins the reviewed Core and Plugin revisions. Use the regular locked release for the baseline. Use the scratch build below when testing unpublished changes across repositories.

```powershell
cargo build --locked --release -p runvil-agent
if ($LASTEXITCODE) { throw "Release build failed" }
$exe = (Resolve-Path target/release/runvil.exe).Path
$work = (New-Item -ItemType Directory -Force prompts/_work/help-candidate).FullName
& $exe --help-model
& $exe doc practices
```

Before editing, save the baseline in `$work` under a unique name. Keep `round18.exe` as the original pre-fix reference. Keep scratch prompts and journals in separate directories under `prompts/_work`. The scratch workspace is ignored by Git. If the scratch manifest is missing, copy the Agent workspace there without `target` or `prompts/_work`, redirect only the Core, Standard, URL and Web dependencies to sibling Cargo paths, and generate the scratch lockfile. Include `runvil-keys` among the Core dependencies; it embeds `providers.toml`. Keep `runvil-plugin-sdk` at the shared Git revision. Before the first scratch build of a session, sync all tracked files under `crates/` and `docs/` from Agent. Preserve the scratch root manifest and lockfile. Sync changed files on later builds.

### Run one round

1. **Pick a question.** Choose a concrete reading, authoring or debugging task. Write down its expected result and a variant that the example will not answer directly. Verify the expected behavior against the executable. The 16 MiB read issue below is a useful regression case if the implementation changes.
2. **Collect a baseline.** Give each task to a fresh subagent with no inherited history. Supply only the task, absolute executable path and its own scratch directory. Allow built-in help and offline runs. Exclude source files, this report and other readers' answers. Ask for exact help commands, first attempt, errors, guesses and result. For MCP discovery, use the candidate daemon's own instructions and schemas.
3. **Edit the source of the rendered help.** Read each affected repository's `AGENTS.md`. Check the Rust renderer and implementation. Edit the tracked docs, tool description or generated hint responsible for the problem. Use ASCII in Markdown and source edits. Preserve examples, qualifications and error behavior.
4. **Rebuild and repeat.** Sync changed Agent files into the scratch workspace, keeping its local manifest and lockfile. Core and Plugin changes are picked up through path dependencies. Rebuild using the commands below. Give the same tasks to new readers, then try the variant. Run the rendered examples. Use local OpenAI-compatible fixtures for model calls and a separate Brave fixture for search. Stop any test daemon you started.
5. **Compare and report.** Score correctness, failed attempts, lookups and uncertainty first. Count complete help responses with Python `tiktoken.get_encoding("o200k_base")`, including repeated requests and errors. Flag filtered output. Check `doc all`, `doc engine`, `doc cli` and `--help-model` against the table below. Record regressions and small sample sizes.
6. **Close the round.** Report suspected bugs to the user as they surface. Add reproductions, expected and actual behavior, status and workarounds under Open bugs. Run the required checks in every changed repo. Commit all changes locally, update the results table and append a numbered before/after entry here. Commit the report and check all worktrees. Send a short progress summary. Continue while evidence supports another improvement, unless the user pauses.

**When a bug surfaces**, report it and record a reproduction. Give each Rust fix to a fresh subagent. Have it write a failing test first when possible, fix the repository source, run the required checks and commit. Give the commit to a separate fresh reviewer. Apply any corrections and the report in one amend after rerunning checks. Push the reviewed change before moving on to the next bug. Check PR 25 for new replies between rounds.

### Rebuild the integrated candidate

For edits in sibling repositories, run these commands from the same PowerShell session after syncing the scratch workspace.

```powershell
$exe = Join-Path $work runvil.exe
$manifest = Join-Path $work Cargo.toml
cargo build --manifest-path $manifest --locked --offline --release -p runvil-agent
if ($LASTEXITCODE) { throw "Candidate build failed" }
cargo test --manifest-path $manifest --locked --offline --workspace --all-targets --all-features
if ($LASTEXITCODE) { throw "Candidate tests failed" }
Copy-Item -LiteralPath (Join-Path $work target/release/runvil.exe) -Destination $exe -Force
```

## Current results through round 26

The integrated release renders a 23,015-token manual, 1,338 tokens below the starting release. The new `practices` topic takes 877 tokens on its own. The Engine is 179 tokens above its soft limit, the CLI is 6 over and the entry card plus index is 28 over. Keep the tested examples and explanations of errors. Keep the existing topic boundaries unless a new reading trial identifies a specific gap.

| Scope | Original | Current | Soft limit |
|---|---:|---:|---:|
| Full manual | 24,353 | 23,015 | 30,000 |
| Engine | 7,703 | 8,679 | 8,500 |
| CLI | 3,858 | 4,256 | 4,250 |
| Entry card and index | 847 | 978 | 950 |
| Standard tools | 4,856 | 4,008 | |
| URLs | 3,962 | 2,035 | |
| Web | 2,122 | 1,732 | |
| Lexical | 1,669 | 1,239 | |

The full manual has a soft ceiling of 30,000 tokens. Keep a useful example or explanation when it makes the page easier for a person to read. Check long paragraphs, dense lists and unexplained terms alongside the token counts.

Counts use o200k_base on the rendered CLI output with the built-in Packs. The readings below are small independent trials. Tasks, lookup choices and examples vary by round. The manual size is directly comparable across rounds. The task totals are only comparable within each matched trial.

The table reflects the regular locked release, including the runtime fixes below.

For future rounds, record suspected tool defects below with the observed result, expected result, reproduction steps and any workaround. Keep open defects distinct from fixed documentation errors.

## Fixes before round 19

### Login console (Agent PR 25)

The browser tests failed on collapsed provider targets and misaligned role and discovery headers. Agent `6336d83` restores the header layout. `637e94b` opens the requested provider on launch or endpoint creation and clears a filter if needed. Review caught an additional failure for a valid endpoint named `constructor`. All five offline Chrome tests passed after the fixes.

### Read a line from a text file larger than 16 MiB

**Fixed in Standard Plugin `4756a94`.** Explicit text ranges now scan in 1 MiB blocks and keep bounded selection data. Negative offsets can take two passes. Whole-file reads and PDFs still have the byte limit. The character limit still applies to the selected text. The size message no longer recommends `grep` for a file that `grep` would skip.

For a file of N bytes, write the ASCII bytes `hello\nsmall\n`, then N - 17 copies of `x`, then `\nlast`. With `uses: [std]` and the file mounted at `/sample.txt`, call `tools.call("std/read", {path="/sample.txt", offset=1, limit=1})`. Repeat for offsets 2 and -1.

| File bytes | First line | Second line | Last line |
|---:|---|---|---|
| 16,777,215 | hello | small | last |
| 16,777,216 | hello | small | last |
| 16,777,217 | Error | Error | Error |

These are the round 18 results without omitted-line markers. With the fix, all nine offline CLI cases returned the expected lines and counts. Regression tests also cover a huge selected line, UTF-8 and UTF-16 characters across blocks, a trailing empty line, a link, a changed file size and an offset past EOF.

### Memory-backed range reads

**Fixed in Core `d0fc4e78`.** Review found the default range reader cloned the entire in-memory file for every block. A temporary assertion caught the full read before the fix and passed afterward. The memory backend now copies the requested slice while holding the lock. The disk backend already used seeks. Tests cover partial and empty ranges, offsets at and past EOF, overflow and path errors.

### Lexical and URL lists from args and var

**Fixed in Core `d06a45f0`.** Native raw lookup now uses the same Engine view as length and iteration. User metamethods remain bypassed. Save this as `lists.md`, put `{"docs":["green","blue"]}` in `input.json`, and run `runvil lists.md --offline --input-file input.json`.

````markdown
---
name: lists
description: Reproduce a list lookup failure
runvil: 0
uses: [lexical]
args:
  type: object
  properties:
    docs: {type: array, items: {type: string}}
  required: [docs]
---

## Rank

```lua
return json.encode(lexical.dedup(args.docs))
```
````

Expected and now returned `["green","blue"]`. Before the fix, all seven Lexical functions failed for both `args.docs` and `var.docs` with a nil element. Afterward, all 35 combinations passed across these two forms, a literal list, an `ipairs` copy and JSON-decoded data.

The same change repaired four URL failures. `urls.dedup` accepts both stored lists. Passing `var.parts` from `urls.parse` to `urls.serialize` preserves nonempty segments and query parameters. All nine URL comparisons passed in the integrated release.

### Registered URL names beginning with a bracket

**Fixed in URL Plugin `4691b8f`.** Parsing `https://%5Btest.example/` decoded the opening bracket and serialization rejected it as a malformed IP literal. Even a registered name that decoded to `[::1]` could silently change meaning. The parser now marks an escaped leading bracket with `host_is_reg_name`. Ten round trips tested three escaped names and two IP literals, both directly and through `var`. Six failed before the fix and all ten passed after it.

### Stepping over a store write

**Fixed in Core `de4285b2`.** A real `store.write` in a journal test reproduced `stepped effect effect`. A prompt records a `Vfs` answer and a tool records a `VfsReceipt`. Both now report `stepped vfs effect`. The cutoff and chat label are unchanged.

### Replay timing

**Fixed in Core `4e66a503`.** Pause a prompt, wait 1.25 seconds, then run `continue` and compare the child timestamps in `runs --json`. Before the fix the command took 55 ms and the journal reported 1,314 ms. Afterward the command took 58 ms including startup and the journal reported 12 ms. Replay still inherits the logical clock. Old rows fall back to the original start. Resuming an unfinished row keeps its start, so the elapsed wall time of that row includes downtime.

### MCP journal paths

**Fixed in Agent `ae1e1a9`.** Both a `dump_store` call and a daemon with `RUNVIL_JOURNAL` used to return run ID 1 without its database path. Both now return the actual path, and a replay without an explicit override opens the same database and returns ID 2. The dump default follows the workdir, prompt parent or daemon run directory. Explicit paths take priority over the environment. Review caught a conversion of `:memory:` into a file path. The temporary journal now stays in memory.

### Failed runs without an ID

**Fixed in Agent `52b5ed6`.** An offline Lua error with `--journal trial.db` used to print only a traceback and suggest rerunning with a trace. Text diagnostics now lead with the saved ID and path, even when MCP truncates a long error. CLI JSON includes `facts.run_id` and `facts.journal`. Two sequential failures reported IDs 1 and 2. Neither an unrecorded run nor a temporary in-memory failure advertises a saved recording.

### Structured MCP errors

**Fixed in Agent `2cd7f89`.** Interrupted and failed jobs lost their structured details when converted into tool errors. The two newer protocol versions now return structured results with the text. Both older versions keep text-only responses. The integration tests check a failed run after replay and verify that fake Gateway and RunPod credential values in a section heading and a filename never appear in the response. Review caught both redaction gaps before push.

### Integrated checks before round 19

The regular locked release uses Core `4e66a503`, Standard `4756a94`, URLs `4691b8f` and Web `2c86d43`. The file, list, URL, timing and MCP probes passed on this release. The baseline is saved as `pre19.exe` in the scratch workspace. The full manual fell from 22,694 to 22,640 tokens. The CLI is 4,144 and the Engine is 8,416. The entry card and index grew from 950 to 954, four over the soft limit.

## Open bugs

All findings reproduced through round 26 have fixes. Add new findings here as they arise.

## Round 1 - Finding help and debugging a prompt

Twelve independent CLI tasks used the original release, then twelve fresh agents repeated them with the first revision. Each agent had access to built-in help and its task. The baseline solved 11 tasks and the revision solved 12. The missed prediction concerned an absolute path passed to `call`.

### Help output per task

Counts use o200k_base on full CLI responses reconstructed from reported commands, including repeated lookups and errors. Filtering and truncation can reduce what reaches the model. One baseline agent filtered the full Engine reference for path rules. Task costs exclude prompts, responses, diagnostics from prompt execution, and reasoning. One attempt per task and version makes these exploratory measurements.

| Task | Baseline | First revision |
|---|---:|---:|
| Trace prose and child sections | 7368 | 3182 |
| Predict an absolute call | 10617 | 2142 |
| Interpret a plain model reply | 3405 | 3323 |
| Follow sibling fall-through | 2914 | 3077 |
| Normalize text across sections | 4592 | 3953 |
| Validate arguments and defaults | 3347 | 3469 |
| Fan out over names | 6333 | 3657 |
| Call a linked prompt twice | 4174 | 3815 |
| Read and store a file | 9133 | 5295 |
| Repair lost section state | 3436 | 2331 |
| Edit and replay a pipeline | 4681 | 3576 |
| Repair a prose substitution | 2815 | 2445 |
| Median tokens | 4,383 | 3,396 |
| Total help requests | 52 | 48 |

### Editorial follow-up

The final card uses one two-section example for authoring and replay. Three additional agents solved variations on jump paths, Lua locals in prose, and inspecting a paused run. The last change applied the pause cutoff to the card itself. The final example ran end to end and replayed seven records.

| Scope | Original | Final | Round 1 soft limit |
|---|---:|---:|---:|
| Full manual | 24,353 | 24,513 | 27,000 |
| Engine | 7,703 | 7,800 | 8,500 |
| CLI | 3,858 | 3,921 | 4,250 |
| Entry card and index | 847 | 940 | 950 |

### Candidates for a future best practices guide

- Choose locals for calculation within a block, `var` for values carried through a section chain, and `store` for in-memory files.
- Pick `call` for another section and `execute` for a linked prompt. Show how state crosses each boundary.
- Inspect a paused run at its reported cutoff, then replay the edited section. Verify the replayed record count.

The evaluation build used a scratch copy of runvil-agent pointing to the local runvil-core. The release manifest pins dependencies to Git revisions, so a regular build picks up upstream documentation when those pins advance.

## Round 2 - Filesystem tools

Round 1 landed in runvil-agent `e43283b` and runvil-core `c9341b0e`. Round 2 revised the seven authoring notes in runvil-plugin-std `60a2483`. The renderer already supplies tool descriptions, flags and schemas. The notes now show runnable Lua, explain return values, and cover details the generated material leaves open.

| Measure | Before | After |
|---|---:|---:|
| Tasks completed | 3/3 | 3/3 |
| Correct first execution | 2/3 | 3/3 |
| Reported help requests | 16 | 15 |
| `doc std` tokens | 4,856 | 4,020 |
| Complete manual tokens | 24,513 | 23,677 |

Six fresh agents paged through a file, counted matching Markdown lines, or replaced two occurrences and read the result. A trailing newline adds an empty line to `std/read`. The first reader lost a line with `offset = -3`. The second used the known line count and handled both endings immediately. Both searchers verified that two hits on one line count once. The second editor found the mount instructions in `std/read` and skipped `run --help`.

All seven examples extracted from the rendered manual ran against temporary files. The std workspace tests, lint, formatting, documentation and release build passed. The measurements use the local Plugin and core sources. Each task had one agent per revision.

## Round 3 - Model replies and stop tools

The old reference described plain-text exit and stop-tool acceptance separately. An agent inferred that an ordinary reply could bypass a required stop call and proposed a fallback after the loop. In a scripted loopback run, the rejected call sent `retry` as a tool message. The model's plain reply then triggered a reminder. Only the third response, a valid call, completed the prompt.

| Measure | Before | After |
|---|---:|---:|
| Correct task outcomes | 2/3 | 3/3 |
| Models and tools combined, tokens | 1,276 | 1,384 |
| Engine tokens | 7,800 | 7,908 |
| Complete manual tokens | 23,677 | 23,785 |

Two groups of three fresh agents tested the stop sequence, changing tool offers after clearing messages, and calling a local tool directly. Both direct calls returned 21. The revised help let the reader explain the retry and why fallback code would never run. Scripted Gateway responses verified that plain replies exhausted a four-round limit, clearing messages left offers frozen, and a second section could offer a tool independently. No external inference was used.

Core commit `4396836b` passed the workspace checks, including 3,860 selected tests. A practice worth carrying forward is to choose the exit condition before writing a tool loop. Use an offered stop tool when the caller requires a validated result.

## Round 4 - Waiting for workers

| Measure | Before | After |
|---|---:|---:|
| Completed tasks | 3/3 | 3/3 |
| Correct first execution | 2/3 | 3/3 |
| Task topic tokens | 630 | 810 |
| Engine tokens | 7,908 | 8,088 |
| Complete manual tokens | 23,785 | 23,965 |

The first timed-join author tried 25 for a short wait, hit the CLI deadline, searched the full manual, then timed three runs to determine the unit. The next author read the fractional-seconds rule and succeeded with 0.05 on the first attempt. Both groups also collected two workers in input order and exchanged an intermediate reply with a worker before joining its final result.

The revised topic distinguishes a timed-out wait from a canceled task and shows an entire exchange. Its example printed `HELLO` three times in three offline runs. Core commit `60904ac1` passed the workspace checks, including 3,860 selected tests.

## Round 5 - URL reference

| Measure | Before | After |
|---|---:|---:|
| Tasks completed | 3/3 | 3/3 |
| URL reference tokens | 3,962 | 1,925 |
| Complete manual tokens | 23,965 | 21,929 |
| Readers trying `std/urls` first | 2/3 | 2/3 |

The guide now opens with a function table and a link-resolution example. It keeps the component rules together and distinguishes parsing errors from invalid serialization tables. All three rendered Lua examples passed offline, including first-seen deduplication with the original spelling preserved. An escaped opening bracket in a registered name can turn into an invalid IP literal on serialization. The first author encountered that error during testing and the next handled it from the reference.

The URL Plugin passed formatting, lint, tests, documentation and release compilation. Its commits are `be3b6de` and `5e45b55`. Counts include the final ASCII punctuation pass. Two readers per group still guessed the wrong scope. The error listed all available scopes twice.

## Round 6 - Finding a topic

The first three agents saw a revised index and actionable error messages. Two still tried `std/urls` first. Both followed the correction immediately. Changing the example in top-level `--help` from `std` to `urls` then gave the next three readers a correct starting point. All three finished, although one had to add the missing input declaration for `args.links`.

| Measure | Round 5 | Final revision |
|---|---:|---:|
| URL readers trying the wrong scope | 2/3 | 0/3 |
| Tokens for the `std/urls` diagnostic | 146 | 73 |
| Help index tokens | 587 | 560 |
| Entry card and index tokens | 938 | 915 |

Core commit `556430cf` suggests a matching Pack or global on an unknown topic. Tests cover `other/demo`, `models`, and `tasks/fanout`. Text and JSON errors kept exit code 2 and the requested name. The revised index required updating a Plugin integration test that asserted its old wording. The full rerun passed 3,861 selected tests. MCP also returned a combined request for Engine and URL documentation.

## Round 7 - Input declarations

| Measure | Before | After |
|---|---:|---:|
| Schema questions resolved correctly from help | 1/6 | 6/6 |
| Readers resorting to the entire manual | 2/3 | 0/3 |
| Argument reference tokens | 191 | 345 |
| Engine tokens | 8,088 | 8,242 |
| Complete manual tokens | 21,929 | 22,132 |

Two readers per group predicted how the Engine handles extra fields, plain CLI text, number and integer enums, item defaults, and required properties with defaults. We counted an unresolved answer as unanswered. Direct CLI checks confirmed all six cases. A third reader in each group wrote a working list prompt. The new example closely matched that assignment, so its success only demonstrates that the example works.

A missing or null field gets its default before the required check. Undeclared fields fail unless the object allows them. The URL example now supplies its own list declaration. Both rendered examples ran with the same JSON input. Core `367980ce` and URL Plugin `039b014` passed their workspace checks.

## Round 8 - Best practices

| Measure | Before | After |
|---|---:|---:|
| Ordered summaries and replay, help tokens | 11,361 | 5,989 |
| Validated submission and publication | 10,182 | 12,420 |
| Choosing how to share work and data | 9,628 | 5,843 |
| Median across the three assignments | 10,182 | 5,989 |
| Complete manual | 22,132 | 23,036 |
| CLI reference | 3,921 | 3,947 |
| Entry card and index | 915 | 929 |

All three new readers found `doc practices`. One consulted more command references than the corresponding baseline reader. The two groups cost an estimated 31,171 and 24,252 help tokens in all. These are reconstructed CLI responses for one reader per assignment per revision. The summary assignment closely matches the guide.

One reader suggested switching to `--offline` for replay. With a scripted Gateway this failed before the first record because the model was absent from the offline catalog. Keeping the original configuration replayed all 31 records and applied a new separator with zero additional inference calls. The rendered example made two calls for two inputs and none for an empty list. Separate disk checks confirmed that stopping before Publish or after Prepare left the file unwritten.

Core `27134b7e` adds the topic and a regression test. All 3,862 selected core tests passed. MCP returned one copy when asked twice for the topic. The CLI reference also explains the catalog requirement.

## Round 9 - Stepping and disk output

| Measure | Before | After |
|---|---:|---:|
| Readers certain about inherited input | 0/3 | 3/3 |
| Readers searching the full manual | 2/3 | 0/3 |
| CLI reference tokens | 3,947 | 3,974 |
| Entry card and index | 929 | 940 |
| Complete manual | 23,036 | 23,063 |

Both groups proposed working commands. The first group inferred input reuse. The second found it documented, along with the need to repeat a disk mount. The new example closely fits the tasks. Full help output for recovery, branching and editing changed from 31,652 / 9,144 / 32,876 tokens to 7,777 / 9,245 / 8,847. Both baseline manual lookups used filters, so the difference in output overstates the likely savings in context.

A local prompt paused after Prepare at record 7. Stepping from that parent twice produced sibling runs at 16 and 11. Continuing from the first sibling without a mount reported a successful write. `inspect --vfs --dump-store ./snap` recovered the three bytes under `snap/vfs/`. Repeating `--workdir .` wrote to disk. In a separate edit test, `step --until-before Format` reused seven records, showed the changed draft at record 16, and published all four bytes from the child.

## Round 10 - External content and Web tools

| Measure | Before | After |
|---|---:|---:|
| Readers searching the full manual | 3/3 | 1/3 |
| Web reference tokens | 2,122 | 1,730 |
| Engine tokens | 8,242 | 8,306 |
| Complete manual tokens | 23,063 | 22,735 |

Both groups handled the scenarios. The original helper text claimed injection prevention. A reader correctly challenged that claim. The revised text explains how the wrapper marks up a copy and why the model's answer still needs review. Both Web topics now state that results arrive without this wrapper. The new examples closely match the tasks. The final general tool reference also mentions the HTTP exception identified during the second reading.

For nine cases, the three usable inputs each made one scripted model request with wrapped text. The original HTML survived unchanged. Empty and malformed search responses, an invalid URL, truncated and empty pages, and a simulated HTTP error made no model requests. Search used a local Gateway. Successful fetch headers and HTTP errors were fixtures substituted at the tool boundary. No public pages were fetched.

Core `6ed5cd` passed 3,862 selected tests and Web Plugin `2c86d43` passed 186, including its own fetch tests.

## Round 11 - MCP discovery

Three readers per version used just the server instructions, tool descriptions and input schemas captured from a local MCP daemon. Both readers who needed offline resume on the first version declined to rely on it. Both new readers supplied the correct arguments. The third reader could now name the design topic. A reader still had to allow for a failed job with no visible run ID, and correctly used a journal-only lookup.

| Measure | Before | After |
|---|---:|---:|
| Execution schemas advertising offline mode | 1/4 | 4/4 |
| Instructions and tool names plus descriptions, tokens | 482 | 444 |
| Nine compact JSON input schemas, tokens | 1,679 | 1,787 |
| CLI reference tokens | 3,974 | 4,024 |
| Complete manual tokens | 22,735 | 22,785 |

The schemas now describe flags the server already handled. The daemon returned a null run ID without a journal or breakpoint. With recording enabled it paused at 7, stepped to 16, and returned record 15 as the last event at that cutoff. Continuing the child wrote three bytes to disk. Replaying the edited stage reused seven records. The MCP error for a bad topic now gives a tool-based recovery path. The integrated workspace tests passed, including a check of all four execution schemas.

## Round 12 - File contents, paths and JSON shape

| Measure | Before | After |
|---|---:|---:|
| Correct predictions for four globs and two reads | 2/6 | 6/6 |
| Readers consulting the full manual | 3/3 | 0/3 |
| Store and JSON topics, tokens | 775 | 766 |
| Engine tokens | 8,306 | 8,297 |
| Complete manual tokens | 22,785 | 22,776 |

One reader per revision predicted the six store results. The other readers handled concurrent writes and JSON encoding. The original help incorrectly promised to strip a trailing newline on a full read. The CLI preserved every byte. Ranged reads preserved internal CRLF and omitted the last terminator. Globs without a trailing slash returned files only.

Twelve workers using a literal Markdown placeholder in a Lua string hit a determinism error. The replacement wrote distinct files, and the parent recovered their paths in input order. Sparse and mixed tables failed JSON encoding as the original reader guessed. An empty array and a null slot survived the section boundary. The new JSON example covers this exact case. Core `6a06bbad` passed 3,862 selected tests.

## Round 13 - Reading and editing Markdown

| Measure | Before | After |
|---|---:|---:|
| Correct descriptions of section source | 0/2 | 2/2 |
| Readers consulting the full manual | 3/3 | 0/3 |
| Markdown topic tokens | 442 | 504 |
| Engine tokens | 8,297 | 8,359 |
| Complete manual tokens | 22,776 | 22,838 |

Two baseline readers inferred that a section's source included the whole subtree. A third inferred the correct negative fence index but could not confirm it. All three revised readings answered from narrower topics. The example uses the same two indices as the fence task.

An offline probe selected the last Guide and its last direct fence, skipped a nested fence, and rendered the body including subsections. Ambiguous lookups raised and a missing section returned nil with `section_or`. Edits to title and text left rendering unchanged. Editing the intro source changed that paragraph and preserved the child. Core `136b5ce3` passed 3,862 selected tests.

## Round 14 - Ranking and deduplication

| Measure | Before | After |
|---|---:|---:|
| Lexical topic tokens | 1,669 | 1,281 |
| Complete manual tokens | 22,838 | 22,450 |

Three readers per version predicted ranking and grouping results or wrote an offline retrieval prompt. Both authors passed five queries, including a miss and a duplicate. The new example closely matches this task. Both groups predicted the right ordering. The new topic documents the strict score cutoff, tie order and empty vectors. One reader still had to assume that a term occurring in half the documents has positive weight. The Rust formula confirms it.

The first draft used a validated input array directly. Running it exposed the list bug tracked above. The corrected example copied the strings and passed four local cases. The first core suite also caught an altered heading required by the Plugin test. Restoring it and rerunning all checks passed 3,862 selected tests. Core `21cec1` is included in the integrated release. The Agent integration suite passed too.

## Round 15 - Combined tasks and journal recovery

Three fresh readers wrote and tested prompts against the integrated release. They extracted four JSON objects from Markdown in file order, passed canonicalized first-seen URL data to a sibling prompt for counting, and repaired a deliberate Lua error by replaying ten records. All three completed their main tasks. A separate nested fence test exposed a documentation gap. The parser deliberately leaves fences in block quotes and list items inside their containers.

Three new readers then predicted selection boundaries, explained passing URL lists and parts through prompt state, and recovered the ID and timing workflow. These were focused follow-ups, not repetitions of the original coding tasks. Another reader predicted all five recording cases correctly. The CLI created no journal for a plain offline run or a static check, used the default for a dump or breakpoint, and used the requested path for an explicit journal.

| Measure | Before | After |
|---|---:|---:|
| URL topic tokens | 1,974 | 2,079 |
| CLI reference tokens | 4,024 | 4,138 |
| Engine tokens | 8,359 | 8,386 |
| Entry card and index | 940 | 945 |
| Complete manual tokens | 22,450 | 22,696 |

The open bugs section records the URL list failures and the journal issues. Round 11's recording advice overlooked the dump and environment cases. Both now have accurate guidance. The daemon still omits the path for those implicit recordings. Four rendered URL examples passed, including empty-list checks for the two deduplication examples. Core `2cd6a01e` passed 3,862 selected tests, URL Plugin `cbfbda` passed its checks and the integrated Agent release built and passed the workspace tests.

## Round 16 - Local conversation history

| Measure | Before | After |
|---|---:|---:|
| Readers predicting separate local user records first | 0/2 | 2/2 |
| Messages topic tokens | 417 | 447 |
| Complete manual tokens | 22,696 | 22,732 |

Both baseline readers suspected two consecutive user records might merge in the Lua list. Both new readers identified the right positions. A scripted Gateway saw one combined user message. Lua retained both originals, and replacing just the second record after the loop preserved the assistant answer. The rendered example also worked. Core `a388c83f` passed 3,862 selected tests.

An independent editorial reader favored retaining the current topic sizes. The CLI reference now labels the JSON client examples by their configuration format. The integrated build and workspace tests passed.

## Round 17 - Copying declarations out of help

| Measure | Before | After |
|---|---:|---:|
| Copyable declarations passing static checks | 0/7 | 6/6 |
| Documentation-only entries advertising a declaration | 1 | 0 |
| Complete manual tokens | 22,732 | 22,743 |
| Entry card and index | 943 | 948 |

**Fixed help bug.** Every scalar `uses` example generated in the Pack headings failed validation. Adding brackets by hand worked for all except the CLI, which the Agent registers only for documentation. Core `0ffe61ae` emits YAML lists, qualifying names outside the default vendor. The Agent marks its CLI entry as documentation only and adapts scalar headings from pinned Harness versions. This compatibility code depends on the generated heading format. Both builds passed the declaration sweep. All 48 tested scope names resolved in the integrated build, including aliases. A fresh reader correctly omitted the CLI and Engine from a combined prompt declaration.

All 3,862 selected core tests passed. The integrated Agent release and workspace tests passed. The separate Agent build against the pinned dependencies resolved 47 scope names. It lacks the new practices topic until the Core pin advances.

## Round 18 - Read limits and release verification

| Measure | Before | After |
|---|---:|---:|
| Standard read topic tokens | 739 | 690 |
| Complete manual tokens | 22,743 | 22,694 |
| Entry card and index | 948 | 950 |

Both readers anticipated the line 10 prefix and the size message. The first flagged contradictory wording about the two size limits. The second correctly distinguished both and noted the introductory word "error" needs the Lua-specific explanation below it. The opening now names supported formats. The description is shared with models that receive the tool. Standard Plugin `dfceb75` changes the description and help, leaving argument validation and file access unchanged.

An oversized selection of 100,001 characters returned a message through successful `pcall`. A file over 16,777,216 bytes raised even for one line. Missing paths and a binary file raised. An empty file returned its documented message. The 12-line fixture received a line number prefix on line 10.

The integrated release passed 18 final checks covering the entry card, all seven standard tool examples, inputs, tasks, URL and lexical examples, messages, simulated Web results, the design guide, four isolated MCP sessions, journal creation, advertised scopes and declarations, two read fixtures and a manual scan. The checks included 48 successful scope lookups. Replaying the guide reused 31 records without additional inference. The MCP sessions closed their bridges and stopped their daemons. The Agent workspace tests passed against the edited dependencies. The rendered manual and all added lines across the five repositories were ASCII.

The final cross-topic tasks worked. Remaining issues listed above concern tool behavior, diagnostics or reported metadata. Further compression would need fresh evidence of a reading problem to justify losing detail.

## Round 19 - Recover a failure and inspect a large file

The entry card now shows `--store` on inspection and asks readers to repeat the journal path. The baseline was the locked release with all runtime fixes. A fresh reader tried each task before and after the edit. All four started with `--help-model`.

| Task or scope | Before | After |
|---|---:|---:|
| Tasks completed on first attempts | 2/2 | 2/2 |
| Recover a failed run, help tokens | 2,669 | 950 |
| Read first and last lines, help tokens | 2,459 | 4,816 |
| Entry card and index | 954 | 950 |
| Full manual | 22,640 | 22,640 |

Both debugging readers inspected the draft and replayed ten records to return `Ada!`. The first consulted inspect and replay flag help and `engine/store` and read the saved draft. The second used only the card and reused `var.msg`. Both file readers correctly predicted and verified a size message for one huge line and an error for a whole file over 16 MiB. The second also looked up the language and two sets of CLI flags. The file topic did not change. One trial per version gives no reliable estimate of savings.

A holdout used a journal path with spaces, inspected the draft at pause 10 and replayed to return `Hi May` in 1,389 help tokens. The reader inferred flag placement and located `run.paused_at_seq` from JSON. The card does not name the field. The card's own example passed with cutoff 7 and an edited greeting. A fresh MCP bridge served help, checked a prompt and returned `Hello, world!` before shutdown.

## Round 20 - Find the pause cutoff in JSON

**Fixed help bug.** Neither the CLI reference nor `inspect --help` gave the full path to the pause cutoff. A regression test failed before the change. It now checks the actual JSON field from a paused pipeline and the references in the entry card, CLI topic and flag help.

| Measure | Before | After |
|---|---:|---:|
| Predicted `run.paused_at_seq` before inspection | 0/1 | 1/1 |
| Inspected the draft and replayed the right prefix | 1/1 | 1/1 |
| Help tokens for the paired task | 5,892 | 2,523 |
| Entry card and index | 950 | 950 |
| CLI | 4,144 | 4,236 |
| Full manual | 22,640 | 22,732 |

The first reader guessed a top-level field. The second found the nested field from the entry card. Both verified that cutoff 10 includes records 0 through 9 and replayed the ten records from a journal with a space in its name. They chose different follow-up pages. The single pair does not establish a general cost reduction.

A failure variant returned `OK Sam` after replay. That reader correctly inferred that a failed run has a null cutoff but had to guess what omitting `--at` does. The final CLI page now explains how to inspect the final draft after a failure. The table uses task costs from the paired trial and manual sizes from the final build. The card example passed end to end with cutoff 7.

A fourth independent reader used the revised page to pause, identify the subsequent failed run and export the saved draft. The reader wanted to see how to find the cutoff before using it. The final example now inspects JSON first and explains the difference between printing and exporting a draft. An offline run verified cutoff 16, the stored file and the final output.

The full manual's soft ceiling is now 30,000 tokens. Individual limits are unchanged. Include human readability in the review even when every command succeeds.

## Round 21 - Tell executable Lua from fenced examples

**Fixed help bug in Core `ecdeb887`.** The old reference said non-Lua fences were prose. A fresh reader inferred that both `Lua` and `lua extra` would reach the model. Instead, both stop validation with `prompt.fence_invalid`. The parser deliberately rejects labels starting with `lua` in any letter case unless they are exactly `lua`.

| Measure | Before | After |
|---|---:|---:|
| Fence outcomes predicted correctly | 2/4 | 4/4 |
| Returned only public text and fenced JSON | 1/1 | 1/1 |
| Help tokens in the paired trial | 2,410 | 2,476 |
| Language reference | 1,226 | 1,333 |
| Engine | 8,416 | 8,523 |
| Full manual | 22,732 | 22,839 |
| Entry card and index | 950 | 948 |

Each reader consulted `doc engine/language`, `doc engine/prose` and `run --help`. Both used a blank line and a thematic break to keep an editorial note out of the output. The revised page separates section traversal, fence spelling and commentary. A third reader predicted both `LuAu` and `python` correctly and skipped an H4 child under an H3 section on the first try.

Review clarified relative heading depth and caught a second documentation error. The old page said a bare `return` or `return nil` gave no text. Offline runs printed `done` on the main run and returned nil to callers of `call` and `execute`. An empty string stayed empty in all three cases. A fourth reader predicted all six results for the main run and `call` and verified each on the first attempt. The release check for the missing guidance failed before the edits. Core already tests the parser and return values.

Task counts use the paired trial before review. Page sizes use the final locked release. The Engine is 23 tokens above its soft limit. Keep the extra guidance on validation and return values. The entry card's token count changed only because the generated index rounds the page sizes. The extra explanation helped in this trial, though four model readers cannot establish human readability.

## Round 22 - Read the fence repair in the terminal

**Fixed in Agent.** The plain-text and JSON fix for `prompt.fence_invalid` used Markdown escapes. A fresh implementer reproduced the failing regression test and changed the Rust hint to spell out both lines. The fix now uses two backticks around the rerun command, down from 24 across the line.

One reader per version repaired a four-backtick block labeled `Lua` on the first try. Both verified `--check` and the offline result `fixed`. The first reader relied on the separate prose explanation. The second found the fix line itself clear. The regression test verifies that the same advice reaches both output formats. Manual size stayed at 22,839 tokens. All 105 workspace tests passed.

The same diagnostic audit found the two version issues listed under Open bugs.

## Round 23 - Identify the prompt missing its version

**Fixed in Agent.** On a missing version, the Rust repair hint now names the prompt and asks for `runvil: 0` in its frontmatter. It used to suggest changing Markdown headings. The regression failed before the fix and passed for a root prompt, the same prompt as a linked file and a genuine duplicate heading. All 106 workspace tests passed.

One fresh reader per build received a file called `note.md` that declared `name: footer`. Both added the missing line on their first try and got `complete`. The first reader had to disregard the fix. The second found the fix consistent with the prose. The missing key has no source span, so the location field is null. The prose names the file. A fresh MCP session returned the same correction. Manual size stayed at 22,839 tokens.

The MCP check still accepted this invalid prompt. CLI checks also accepted missing and unsupported versions in indirectly linked prompts. The next round covers the root and both levels of links.

## Round 24 - Catch an invalid version before running

**Fixed in Agent.** Both CLI and MCP checks used to accept a prompt that the Engine would reject before the first Lua block. The shared Rust check now reads the version of the entry prompt and every linked prompt, even files the run never calls. The public Engine API gives the Host a file and a prompt name but no line for the frontmatter key. Check diagnostics include `facts.path` and `facts.name` without a line or column.

| Measure | Before | After |
|---|---:|---:|
| Invalid versions caught by CLI check | 0/6 | 6/6 |
| Valid version cases accepted | 3/3 | 3/3 |
| Missing version caught by MCP check | No | Yes |
| CLI | 4,236 | 4,256 |
| Entry card and index | 948 | 976 |
| Full manual | 22,839 | 22,859 |

Each of the three locations (root, direct link, indirect link) was tested with no version, version 1 and version 0. All nine check results now match execution for exit status, diagnostic code and affected prompt. An additional prompt that would raise on execution passed validation with version 0. No check created a journal.

Both fresh readers expected the linked prompt to be checked. Only the second could identify the missing version before running. Both repaired `note.md` on their first attempt and got `complete`. The readers reported exit 1 for failures. Direct process results and PowerShell's `$LASTEXITCODE` confirmed the executable returned 2. Capture the native exit code immediately in future trials.

Both client regression tests failed before the fix. All 108 workspace tests passed after it. The card example checked, ran, paused at record 7 and replayed. A fresh MCP session checked and ran the hello prompt and shut down cleanly.

## Round 25 - Read sandbox rules and compute prose values

Three readers had identified the same two dense bullets. The sandbox now gives each behavior its own line. The prose example assigns a computed value before the first read, and the text explains what happens on a second read. The rendered example returned `Guests: Ada, Lin` offline.

| Measure | Before | After |
|---|---:|---:|
| Correct predictions | 4/4 | 4/4 |
| Help tokens for the paired task | 2,525 | 2,592 |
| Language reference | 1,333 | 1,402 |
| Prose reference | 394 | 447 |
| Engine | 8,523 | 8,644 |
| Full manual | 22,859 | 22,980 |
| Entry card and index | 976 | 978 |

Both readers consulted `doc engine/language`, `doc engine/prose` and `run --help`. Both sorted tied names, rendered a computed value and confirmed that changing `var` after the first read left the rendered text unchanged. Both verified that `%p` raises an error. The first reader found the sorting rule buried. The second reported that stability and the format error were easy to find. The paired lookup cost increased by 67 tokens with no change in correctness. These are model readers. The task costs predate review and the page counts reflect the final release.

An independent third reader distinguished an object containing null, a null field and an absent field, but noticed that both errors said missing. The final page explains how null fields differ from nulls inside an object. Review also clarified the default key order and the effect of `__pairs`. An offline prompt verified that a custom iterator overrides `pairs` and leaves `next` unchanged. The next round investigates the Rust diagnostics.

## Round 26 - Distinguish a null value from an absent field

**Fixed in Core `13868c19` and Agent.** For input `{"k":null}`, the message for `{{ args.k }}` now says it resolves to JSON null. The message for `{{ args.absent }}` still reports a missing key. Agent suggests supplying a non-null value or computing a fallback in the first case and checking the path or supplying the missing field in the second. The tags and byte offsets are unchanged.

| Measure | Before | After |
|---|---:|---:|
| Distinct repair hints for the two errors | 1 | 2 |
| Prompts repaired on first retry | 2/2 | 2/2 |
| Help lookups | 0 | 0 |
| Prose reference | 447 | 482 |
| Engine | 8,644 | 8,679 |
| Full manual | 22,980 | 23,015 |

One reader per version diagnosed the two prompts before looking at the input. The first used the error tags to work around the repeated word "missing" and found the syntax advice distracting. The second found both suggestions appropriate. Both changed only the JSON file.

Four Core tests and the Agent regression test failed before the changes. The corrected messages passed in both CLI and MCP. Rendering the entire object kept its null field. An offline fallback in `var` handled both null and missing input and preserved false and a supplied string. Each Rust change had a fresh implementer and a separate fresh reviewer. Core passed 3,868 tests with 27 skipped. Agent passed 109 tests.

## Round 27 - Find an operation and recover its result

Fresh readers used the built executable, isolated local daemons and offline greeting prompts. They could use command help, MCP discovery, the help tool and resources. They received the task without implementation files or earlier readers' answers.

**Baseline.** Eight of ten MCP guesses failed: debug, replay, step, inspect, jobs, background, server and client. The two hits were cli and mcp. The latter described calling other servers from Lua, which left editor setup hard to find. The CLI accepted `help replay` but rejected `doc replay` and the advertised `doc runvil/cli`.

**First candidate.** A CLI reader validated a prompt, paused, inspected a saved name at the cutoff and got "Welcome, Ada!" from the edited child. A concurrent inspection and replay produced one `journal.open_failed`; replay succeeded alone. The cause remains unconfirmed. A legacy stdio reader deliberately discarded the first receipt, reconnected and retrieved the original output by saved key. A modern HTTP reader completed one native task and one ordinary job but initially missed the routing header for resource reads and task polling.

**Revision and retest.** Added the HTTP metadata example, distinguished a completed request from a completed job and made the pause cutoff explicit. A new HTTP reader polled and canceled a native task, then switched to ordinary tools on the next request and retrieved the result without header retries. A second stdio reader recovered a lost reply from a separate CLI process and confirmed one recording. A CLI reader replayed an edit and stepped one section in a new child. The remaining misses were workflow words in command help and phrases such as "lost reply".

**Keyword retest.** Command help now sends unrecognized workflow names to topic lookup. The final pinned debug build at 04:02 UTC on 2026-12-27 resolved all 29 tested direct topics, including the original ten. A fresh reader verified six variants across the CLI and isolated stdio: missing reply, missing-receipt, reconnecting, salutation, paused and runvil-step. The intentional typo jobbs suggested jobs and supplied a help resource link. These are targeted checks of observed misses, not an estimate for arbitrary queries.

**Cost.** Counts use o200k_base on rendered pages. The pre-migration debug build at 02:49 UTC and the final candidate used the installed built-in Packs with user and system Plugins excluded for topic measurements. The entry card plus index fell from 1,872 to 1,209 tokens and cli from 6,290 to 4,781. The full manual grew from 38,271 to 44,253 with the new operation references. Engine was 11,469. These totals exceed the historical soft budgets. Focused pages cost 291 for quickstart, 700 for inspect, 795 for jobs, 1,185 for mcp-server and 1,595 for replay. These are page costs, not per-reader totals. Reader tasks changed between rounds.
