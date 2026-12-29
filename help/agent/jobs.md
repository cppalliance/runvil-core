---
summary: Recover a lost submission reply and track a daemon job without submitting twice.
---
## Recover a lost reply

**Before submitting** a run or replay, generate a fresh random UUID (for example `[guid]::NewGuid().ToString()` in PowerShell or `uuidgen -r` on Linux). Save it privately with the intended arguments. Replace KEY below with that UUID. Anyone with the key or job handle can look up the job.

1. Submit once: `runvil_run({"prompt":"hello.md","offline":true,"journal":"runs.db","retry_key":"KEY","wait_seconds":0})`.
2. If the reply is lost, call `runvil_get_job({"retry_key":"KEY"})` on the same daemon. **Use the saved key, not a new one.** This lookup never starts work.
3. A returned job confirms admission. Follow its `job_id` until it finishes. A miss can be inconclusive: the request might still be arriving, or the daemon may have restarted or evicted the job. Check the journal with `runvil_runs({"journal":"runs.db"})` and check actual side effects before deciding whether another execution is safe.

Equivalent shell calls (choose one submission path):

```sh
runvil daemon run hello.md --offline --journal runs.db --retry-key KEY --wait-seconds 0
runvil daemon get-job --retry-key KEY
```

While retained, a matching submission with the same key returns the original job, even after workspace closure. You may change the wait budget. Changing execution arguments conflicts. The daemon retains at most 256 completed jobs for up to 24 hours. Keys expire with jobs. After eviction or restart even the same key can start fresh work. A recording on disk can outlive the daemon.

## Wait, reconnect or cancel

- Read the job's `status`. `queued` waits for a worker; `running` means execution has started. `completed`, `failed`, `canceled` and `paused` are final. Keep the returned `journal` and `run_id` for `replay`. If `output_truncated` is true, the reply contains a preview of at most 256 KiB. For large results, specify an `output` file before submitting.
- For a pending job use `runvil_get_job({"job_id":"JOB_ID","wait_seconds":25})` or `runvil daemon get-job JOB_ID --wait-seconds 25`. Substitute the returned handle. Supply **either** `job_id` **or** `retry_key`. You can reconnect from another client on the same daemon.
- `wait_seconds` (0 to 120) limits this wait. Run and replay default to 25 seconds. Zero requests background execution. Disconnecting stops the wait. `timeout_seconds` limits execution and cleanup can take longer.
- `runvil_cancel({"job_id":"JOB_ID"})` or `runvil daemon cancel JOB_ID` requests cancellation, even while queued. Poll with `get-job` until the final status confirms what happened. Work can finish before cancellation takes effect. Earlier writes remain.

For an MCP client that received a native task instead, see `mcp-server`. For remote work started by Lua, see `mcp-client`.
