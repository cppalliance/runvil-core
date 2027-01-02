---
summary: Continue a paused or interrupted recording in a new child run, or replay to a cutoff before an edit. Use jobs to recover an existing reply.
---
## Pause, inspect and edit

Replay creates a **new child run**. If you lost a reply and want the original job, use `runvil_get_job` with `job_id` or your saved `retry_key` instead. See `jobs`.

Use `hello.md` from `quickstart`. Choose **one** path. Substitute the returned `journal` and `run_id` for runs.db and 7. In MCP use paths visible to the daemon.

1. Pause after Prepare: `runvil_run({"prompt":"hello.md","input":"Ada","offline":true,"journal":"runs.db","stop_after":"Prepare"})`. If you receive a pending job, call `runvil_get_job` with its `job_id` until it finishes. A pause is a finished operation.
2. Inspect the pause: `runvil_inspect({"journal":"runs.db","run_id":7,"manifest":true,"events":true,"tail":3})`. Add `at` with the job's `pause_seq` to see exactly what was recorded before the pause. Without the cutoff, the timeline can include cleanup events after that point. Finish inspecting before opening the same journal for replay.
3. Change the Greet text to `Welcome, {{var.name}}!` and save. **Pass the edited file and the cutoff together**: `runvil_replay({"journal":"runs.db","run_id":7,"prompt":"hello.md","until_after":"Prepare","offline":true})`. Expect **Welcome, Ada!** in a new child run. Omitting `prompt` reuses archived sources, even after an in-place edit.

```sh
runvil daemon run hello.md --input Ada --offline --journal runs.db --stop-after Prepare
runvil daemon inspect 7 --journal runs.db --manifest --events --tail 3
# Edit Greet, then:
runvil daemon replay 7 hello.md --journal runs.db --until-after Prepare --offline
```

Locally use `runvil hello.md` with the same run flags, `runvil inspect 7 --journal runs.db --json` and `runvil replay 7 --journal runs.db --prompt hello.md --until-after Prepare --offline`. Use `run.paused_at_seq` from local inspection with `--at`.

Cutoffs must exist in the parent. If run 8 already reached Greet, you can replace that section with `runvil_replay({"journal":"runs.db","run_id":8,"prompt":"hello.md","until_before":"Greet","offline":true})`.

## Continue or step instead

To continue unchanged from a pause use `runvil_replay({"journal":"runs.db","run_id":7,"offline":true})`. To stop after one live section add `"step":"section"`. For one live effect answer, use `runvil_replay({"journal":"runs.db","run_id":7,"step":"effect","offline":true})` or `runvil daemon replay 7 --journal runs.db --step effect --offline`. A prompt can finish before the next matching stop. **Follow each child ID**. Reusing the parent starts another branch.

Local shortcuts: `runvil continue 7`, `runvil step 7` and `runvil step 7 --effect`. Repeat `--journal runs.db --offline` for this example. The daemon requires an explicit journal for replay, runs, inspect and export.

- **Where saved answers end:** default to the parent's pause or end, or choose one of `until_before`, `until_after`, `until_record`. Section cutoffs accept `until_task` and a one-based `occurrence`. `until_record: 0` repeats everything, including writes.
- **Where live work stops:** choose one of `stop_before`, `stop_after`, `step`. Optionally restrict the stop with `task`. Breakpoints wait for a safe point across tasks. Inspection can look inside a call even when replay cannot start there.

## Choose a safe cutoff

Lua starts from the beginning with the parent's input by default. At `until_record: 30` the child checks records 0 through 29 across all tasks. A stop after exactly 30 records falls outside that selection. If the prompt changed, choose a cutoff before the first changed event or request. A mismatch stops replay before live work.

Replaying a canceled run through the end reproduces the cancellation. A tool's read request can appear after cleanup events even though Runvil accepted it earlier. Replay skips that disk read. Messages that Runvil took from the queue but never delivered stay unread. To continue instead, choose a safe cutoff at or before the cancellation.

For an interrupted run, inspect the last requests and check external effects before continuing. A dropped write may have changed the file. If replay rejects that write, an interrupted Lua step or an unanswered tool call, retry from the original parent with `until_record` (or `--until-record`) at or before the reported safe position. Edit a looping section first and pass the edited file in `prompt` (or `source`) with the cutoff. Repeating work can repeat a write.

Saved model answers replay with `offline: true`, while local tools and writes still run after the cutoff; unchanged playback of a finished run uses saved answers alone. Live continuations resolve model routing up front before replay starts; for live inference, supply current model settings and omit `offline`. If model routing fails on a continuation (for example `provider.config` or `provider.auth_failed`), replay can still verify and publish its prefix and run local tools or writes before failing at the first live render or model request. An unanswered request at the cutoff can run against today's provider and send it prior conversation. Inspect the failed child's `run_id` before retrying: if the child stopped before publishing its prefix, fix the issue and retry from its parent; if it published its prefix and completed live writes before the offline or model refusal, replaying from the original parent repeats or loses awareness of those confirmed writes, so replay from that published failed child with an explicit cutoff (such as `until_before`, `until_after` or `until_record`) before the refusal. Repeating work is unavoidable when writes occurred after the last safe cutoff before the refusal, unless you edit the prompt first. See `manual/errors` for what Lua can catch.

Repeat `workdir` for live disk access. Offline still permits writes. See `cli` for Plugin and journal precautions.

## Which model answers after the cutoff?

Playback starts with the saved catalog, applies each recorded switch and uses the saved answers. Runvil compares the settings Lua requested, so changing a scalar role's assignment or caller options affects only live work. Offline continuation keeps the last saved catalog for inspection. A new inference needs a live connection.

If replay stops at record 0 with a model requirement error, check the role in the named file. For example, removing `requires: [no-tools]` makes tools mandatory even if the saved model only answered text. If the role only needs text, restore that setting and pass the corrected `prompt` or `source` when replaying the **original parent** with the same cutoff. Choosing `until_record: 0` instead repeats the work, including writes.

The live catalog takes effect once Runvil matches the selected history and its recorded controls. A fork after Draft can already have reached Review's first request. If the cutoff includes Review's rendered tool list, Runvil reuses it. Otherwise it prepares the list for the live model. Either way, the live model handles the unanswered request.

Suppose Review logged `writer.context` as 128K and the replacement offers 8K. A one-sentence request can still run. Declaring `writer: { min_context: 32768 }` rules out that replacement before sending. If Lua chose a longer prompt based on the saved window, Runvil checks that prompt as written. To change the choice, edit the prompt and cut before the first changed event or request.

A pending `models.loop` round must fit the live input allowance as written. If it exceeds the limit, Lua can catch `context_exhausted` with `err.reason == "precheck"`. Runvil skips further compaction and the provider call for that round. See `reference/messages` for how new rounds fit the window.

If the daemon remembers a matching rejection, it blocks a request that offers tools or continues a tool exchange. Replay never starts a test. See `agent/cli` for what must match. If Runvil cannot resolve the live model for a pending tool list or the Host cannot prepare those tools, the run ends outside `pcall`. Inspect the child run before retrying, since other work after the cutoff may already have finished.

A saved handle keeps its original metadata, even across a join. Fresh lookups and the live `sys.model` reflect the switch. Already rendered text stays as written. See `reference/models` for how to inspect the current values.

The way you obtained a handle determines which model Runvil checks:

- A scalar such as `models.get_all("writer")[1]` follows the child's assignment and caller settings. Runvil checks the replacement's capabilities on use.
- A list member such as `models.get_all("clerks")[2]` keeps its original deployment, caller settings and one-based index. Even `models.get("clerks")` pins member 1 of a singleton list. Runvil checks every replacement member before installing the list. A failed replacement leaves the list and selection intact.
- A handle from `models.available()` keeps its exact deployment. Listing a model in the saved catalog does not guarantee that today's provider still serves it or supports the request.

For example, reverse a list of low and high effort clerks. The saved second handle still uses high effort. A fresh `models.get_all("clerks")` during live work now returns the high effort clerk first. Use the rounds view in `cli` to check what actually ran.

If a pinned deployment is missing, using that handle raises `requirements_unmet` with `err.reason == "model_absent"`. For a list member the error names its original position, such as `clerks[2]`. The live model must also support the requested settings, tools and conversation. Incompatible signed history fails before sending.
