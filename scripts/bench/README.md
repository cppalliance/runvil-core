# Realtime ingestion and transcription benchmarks

For isolated decoder performance, concurrent workers and memory usage, see the [native Whisper profile](native.md).

Run from the repository root on Linux with Python 3.12+, the repository Rust toolchain and the locked Cargo dependencies cached locally. The runner builds each Git archive in release mode with `test-fixtures`. Use `worktree` to include local edits. It writes per-iteration CSV files and binaries under `target/bench-audit/`. Repeating a case replaces its previous CSV for that revision.

```sh
python3 scripts/bench/run.py HEAD worktree
```

Use `--transport` to exercise the Realtime WebSocket and multipart transcription routes with scripted decoders. This requires permission to bind an ephemeral port on the loopback interface.

```sh
python3 scripts/bench/run.py --transport 312230d95 c3187e865
```

For native CPU measurements, set `RUNVIL_WHISPER_LIBRARY`, `RUNVIL_WHISPER_MODEL`, `RUNVIL_SILERO_MODEL` and `RUNVIL_WHISPER_AUDIO` to the local fixture paths described in [the pipeline guide](../../crates-speech/PIPELINE.md#testing). Use the same files on each revision.

```sh
python3 scripts/bench/run.py --native --repeats 7 HEAD worktree
```

## Measurement boundaries

- One warm-up per workload precedes 31 measured iterations for scripted runs or seven for native runs. A current-thread Tokio runtime drives the local session. Setup, model loading, input generation and teardown are outside the measurement. The interim timer is set to ten minutes.
- The first six local scripted cases enqueue ten seconds of 24 kHz mono PCM as fast as the bounded queue accepts it. Timing ends on the clear acknowledgement. These measure throughput with queued audio. Live, paced capture can have fewer adjacent chunks available for batching.
- Borrowed PCM includes the copy needed to queue the samples. Owned input starts with prebuilt vectors and uses the borrowed API on revisions without the ownership-taking API. JSON starts with prebuilt Base64 events. Scripted runs use the loudness detector. The one-second commit includes ingestion, a scripted final decode and receipt of the expected transcript.
- WebSocket cases send ten seconds of Base64 audio on an established connection, in 20 ms, 100 ms or single 10 s messages. The timer includes the loopback client, the server and the clear acknowledgement. Short-message timings depend heavily on scheduling.
- Multipart cases pass a contiguous request body through the router in process. Each contains one or 100 seconds of 16 kHz mono PCM16 WAV audio. Timing includes form parsing, PCM conversion, a scripted decode and response creation. The probe checks the JSON transcript after timing. A fragmented upload still requires a buffer to assemble the file.
- Native runs use the 11-second JFK recording converted from 16 to 24 kHz, 100 ms chunks, CPU whisper.cpp b4938, tiny.en for both roles and Silero 6.2.0. The probe checks the final transcript for “country”.
- Separate executables measure elapsed time and process-wide Rust allocator activity. Allocation calls include zeroed allocations. Reallocations are counted separately. Bytes sum allocation sizes and positive growth on reallocation. They measure allocation traffic and exclude native C++ allocations. Peak resident memory and live heap size require separate measurements.

## Short WebSocket bursts

The WebSocket route used to hand each append to a separate blocking job. It now polls for up to seven more ready commands before dispatching the job, using the same limit as in-process sessions. It never waits for another frame. Each additional append is limited to 100 ms of audio. The route keeps validation and error IDs per frame and processes the first other command on the next turn.

Batching originally kept slices of several WebSocket frames alive while reading the next frame. That prevented the socket from reclaiming its receive buffer. Short appends now copy their Base64 into one reusable buffer per socket. It reserves 50 KiB on the first nonempty short append, enough for eight 100 ms payloads. Each append owns a separate slice until the worker consumes it. Large payloads keep the original parsing path.

Run the Core comparison with `python3 scripts/bench/run.py --transport --repeats 15 1f75c8ba6 95e2bc1a2 worktree`. For the table, the same probe also linked to Gateway's `gateway-stt` at `fa2afc5`, with shutdown adapted outside the timer. Each workload had one warm-up per process. Timings are medians over eight rounds of 15 samples per build, rotating the order so each build ran twice in each position. The machine ran Linux x86-64 with six logical CPUs on a Xeon W-2125 and Rust 1.99.1.

| Ten seconds of audio | Gateway | Before batching (`1f75c8ba6`) | Batching (`95e2bc1a2`) | Batching with reuse |
| --- | ---: | ---: | ---: | ---: |
| 500 × 20 ms | 12.10 ms | 34.52 ms | 8.10 ms | 8.00 ms |
| 100 × 100 ms | 9.63 ms | 8.90 ms | 3.27 ms | 3.32 ms |
| One message | 10.30 ms | 2.10 ms | 2.05 ms | 2.01 ms |

The 20 ms and 100 ms medians changed by less than 2% from batching alone. The 95th percentiles changed from 9.96 to 10.92 ms and from 6.94 to 4.45 ms respectively. These unpaced bursts measure throughput through the clear acknowledgement. They do not measure live caption latency.

| Rust bytes allocated per burst | Gateway | Before batching | Batching | Batching with reuse |
| --- | ---: | ---: | ---: | ---: |
| 500 × 20 ms | 3,800,519 | 851,748 | 1,798,732 | 683,940 |
| 100 × 100 ms | 3,295,399 | 701,988 | 1,652,180 | 668,580 |
| One message | 2,818,113 | 1,129,588 | 1,129,588 | 1,129,588 |

Allocator figures are medians of seven separately instrumented iterations on a warm connection. The first buffer reservation occurs during warm-up. Reuse reduced allocation calls from 618 to 588 for 20 ms frames and from 164 to 138 for 100 ms frames. These totals cover the loopback client and server and exclude native allocations.

## Earlier Core transport results

The comparison isolates the speech optimizations between `312230d95` and `c3187e865` on Linux x86-64 with six logical CPUs on a Xeon W-2125 and rustc 1.99.1. Allocator columns show medians across 31 iterations. For timings, run the two `<revision>-transport-time` binaries with argument `17` six times each, reversing their order each round. The table reports the median of the six round medians without CPU pinning.

| Workload | Time (ms) | Allocation calls | Allocated bytes |
|---|---:|---:|---:|
| WebSocket, 20 ms | 33.24 → 33.03 | 5,021 → 1,025 | 2,164,036 → 851,748 |
| WebSocket, 100 ms | 8.42 → 8.25 | 1,021 → 225 | 1,475,876 → 701,988 |
| WebSocket, single block | 2.37 → 2.27 | 31 → 27 | 1,770,222 → 1,129,588 |
| PCM16 WAV, 1 s | 0.351 → 0.174 | 63 → 62 | 198,871 → 166,835 |
| PCM16 WAV, 100 s | 22.68 → 2.50 | 63 → 62 | 19,206,871 → 16,006,835 |

The WebSocket parser shares unescaped Base64 with its frame. Blocking appends now move a pointer to the take, keeping the resampler state in one allocation. The 20 ms and 100 ms workloads allocated 61% and 52% fewer bytes. Their small timing differences varied with scheduling. A contiguous multipart upload saves one file-sized copy, and the PCM16 converter reads validated sample pairs in bulk. Native inference is outside these timings.

For a separate quality check, both revisions streamed the six long-speech recordings with Silero, base.en and small.en. At live speed both passed the five-word omission check. Their transcripts varied with the timing of caption requests. In a controlled comparison using 100 ms appends, requesting a caption every two seconds of audio and waiting for pending finals between appends, the PCM samples for all 99 decoder requests were byte-identical. The decoder outputs, displayed captions and six completed transcripts matched exactly.

The native JFK case with tiny.en in both roles took about 938 ms on each revision in one seven-iteration run. Timings varied across runs. GNU time measured 297,396–297,508 KiB peak resident memory across two more runs per revision in alternating order. The reduction in Rust allocations had little effect on the memory needed for the models and native decoder.

## Standalone repository results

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
