# Realtime ingestion and transcription benchmarks

For isolated decoder performance, concurrent workers and memory usage, see the [native Whisper profile](native.md).

Run from the repository root on Linux with Python 3.12+, the repository Rust toolchain and the locked Cargo dependencies cached locally. The runner builds each Git archive in release mode with `test-fixtures`. Use `worktree` to include local edits. It writes per-iteration CSV files and binaries under `target/bench-audit/`. Repeating a case replaces its previous CSV for that revision.

```sh
python3 scripts/bench/run.py HEAD worktree
```

For native CPU measurements, set `RUNVIL_WHISPER_LIBRARY`, `RUNVIL_WHISPER_MODEL`, `RUNVIL_SILERO_MODEL` and `RUNVIL_WHISPER_AUDIO` to the local fixture paths described in [the pipeline guide](../../crates-speech/PIPELINE.md#testing). Use the same files on each revision.

```sh
python3 scripts/bench/run.py --native --repeats 7 HEAD worktree
```

## Measurement boundaries

- One warm-up per workload precedes 31 measured iterations for scripted runs or seven for native runs. A current-thread Tokio runtime drives the local session. Setup, model loading, input generation and teardown are outside the measurement. The interim timer is set to ten minutes.
- The first six cases enqueue ten seconds of 24 kHz mono PCM as fast as the bounded queue accepts it. Timing ends on the clear acknowledgement. These measure throughput with queued audio. Live, paced capture can have fewer adjacent chunks available for batching.
- Borrowed PCM includes the copy needed to queue the samples. Owned input starts with prebuilt vectors and uses the borrowed API on revisions without the ownership-taking API. JSON starts with prebuilt Base64 events. Scripted runs use the loudness detector. The one-second commit includes ingestion, a scripted final decode and receipt of the expected transcript.
- Native runs use the 11-second JFK recording converted from 16 to 24 kHz, 100 ms chunks, CPU whisper.cpp b4938, tiny.en for both roles and Silero 6.2.0. The probe checks the final transcript for “country”.
- Separate executables measure elapsed time and process-wide Rust allocator activity. Allocation calls include zeroed allocations. Reallocations are counted separately. Bytes sum allocation sizes and positive growth on reallocation. They measure allocation traffic and exclude native C++ allocations. Peak resident memory and live heap size require separate measurements.

## Results

Linux x86-64, Intel Xeon W-2125, six logical CPUs available, rustc 1.99.1. The revision IDs below refer to the standalone speech repository. Each table cell lists medians for the original revision `43860bd`, the initial audit fixes `7d18e15` and the optimized revision `ac21360`, in that order. The [summary CSV](results.csv) also records p95 elapsed times and reallocation counts.

| Workload | Time (ms) | Allocation calls | Allocated bytes |
|---|---:|---:|---:|
| PCM, single block | 8.369 → 8.133 → 1.407 | 30 → 22 → 22 | 1,130,677 → 1,129,267 → 1,129,395 |
| PCM, 100 ms | 14.986 → 13.590 → 2.183 | 327 → 319 → 134 | 1,859,381 → 1,857,971 → 1,154,483 |
| PCM, 20 ms | 35.195 → 35.323 → 5.709 | 1,527 → 1,519 → 584 | 2,217,781 → 2,216,371 → 1,195,443 |
| Owned PCM, 100 ms | 13.784 → 13.984 → 2.486 | 327 → 219 → 34 | 1,859,381 → 1,377,971 → 674,483 |
| JSON, 100 ms | 14.939 → 14.271 → 3.956 | 1,027 → 319 → 34 | 3,850,381 → 1,857,971 → 674,483 |
| Silence, 100 ms | 13.510 → 14.014 → 2.290 | 325 → 317 → 132 | 1,859,253 → 1,857,843 → 1,154,355 |
| Scripted commit | 9.696 → 9.995 → 0.407 | 136 → 127 → 109 | 265,477 → 263,609 → 205,363 |
| Native CPU | 1499.877 → 1469.963 → 1426.849 | 569 → 556 → 350 | 2,113,882 → 2,111,642 → 1,336,084 |

## What changed

- Committed items wake the session when a final task completes. The scripted case previously spent most of its time waiting for a 10 ms timer.
- The resampler reuses up to 100 ms of output storage and processes 48 aligned input samples together. A test compares every output bit against the scalar filter. Short Base64 messages decode into a bounded stack buffer.
- One blocking job handles up to eight already queued local appends. Each additional chunk is limited to 100 ms. The job stops on an error or control command, retaining subsequent messages for the route. This reduces worker handoffs while preserving per-message validation, detector calls and error IDs.
- The native median fell 4.9%, but its p95 rose from 1,510 to 1,593 ms. Seven samples and variation between runs give little evidence of a repeatable decoder speedup. Inference dominates the end-to-end time. The more consistent change was a 37% reduction in Rust allocation traffic.

## Process memory

A separate native run with GNU time measured peak resident memory of 299,368 → 299,000 → 298,916 KiB for the three revisions. The whole process, including native code and loaded models, stayed near 292 MiB. The reduction in temporary Rust allocations had little effect on this peak. To repeat after building the probes and exporting the native fixture paths, run the following command.

```sh
for revision in 43860bd9b97d 7d18e150b752 ac2136068209; do
    /usr/bin/time -f "%M KiB" "target/bench-audit/$revision-time" 3 native
done
```

### CPU time across threads

After building two Linux native probes with `run.py --native`, use the same
fixture environment to run `python3 scripts/bench/cpu.py BEFORE-time AFTER-time`
with the two executable paths. Use `--before-lib` or `--after-lib` to override
the packaged `RUNVIL_WHISPER_LIBRARY` path for one side.

The probes alternate order. Pass `--include-avx2` to also run the candidate
with AVX-512 disabled. Six rounds cover every order of the three cases.
The probe clears any inherited `RUNVIL_WHISPER_DISABLE_AVX512` override for
the baseline and automatic cases.

CPU seconds count user and system time across
all threads in the child, including startup, one warm-up recording, three
timed recordings and shutdown. Wall seconds cover the same process lifetime.
Warm latency is the median of the three timed recordings. The comparison
fails on any difference in the sequence of final transcripts.
