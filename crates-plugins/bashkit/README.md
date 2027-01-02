# Shell

Shell interprets Bash syntax inside a run. Use pipelines, redirects, functions and built-ins such as grep, sed and jq on the run's virtual files. For example, `cat records.json | jq '.items'` reads a run file. Each call starts fresh at `/` unless you specify a working directory. Run scripts with `bash script.sh`.

The Host checks file operations against run policy. Shell cannot access the host filesystem, network or installed programs. Use Terminal, when available and authorized, for real programs such as rustc.exe or python.

Jobs belong to one call. The default and maximum time limit is 30 seconds. A timeout drops queued background reads and writes. Cancellation does not roll back writes already sent to the Host.

## Version policy

This experimental Plugin tracks the latest stable bashkit release on crates.io through reviewed lockfile updates. Keep default features off and enable only `jq`. Recheck confinement and cancellation on each upgrade. Command behavior and diagnostics can change.

From 0.21.1 to 0.26.0, `mv` and `chmod` dropped the redundant I/O error prefix. A denied `tee` or `tee -a` now copies input to stdout, reports the denial and returns status 1. Later commands can run, so check the status before relying on the file. Timed-out jobs now discard queued operations instead of finishing them. File metadata uses synthetic user and group IDs of 0, unrelated to host privileges.
