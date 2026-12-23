# Native Whisper CPU profile

The baseline is `cd6457c`. The optimized backend is `e16377b`. Both use the same packaged whisper.cpp b4938 CPU library, unquantized English models, release build and 16 kHz mono WAV inputs. The Linux host exposed six logical CPUs on three physical cores of an Intel Xeon W-2125. Rust was 1.99.1.

## Findings

A 5 ms GNU gprofng sampling profile of the tiny.en Realtime workload attributed 55.1% of baseline CPU time to `ggml_vec_dot_f16`, 15.2% to the tiled flash-attention kernel and 7.3% directly to matrix multiplication outside its callees. These are exclusive CPU samples across threads. The run included startup, one warm-up recording and three timed recordings. On the optimized backend, dot products and tiled attention still accounted for 53.7% and 15.6%. Aggregate CPU time in those separate profiling runs rose from 19.97 to 22.68 CPU-seconds. The latency gain costs more parallel CPU work. OpenMP runtime samples rose from 4.6% to 7.1%.

The original CPU policy reserved half the machine per role, even while its peer was idle. The new policy starts balanced, then lets consecutive solo jobs use up to four threads. Overlap resets the preference. A peer arriving mid-pass uses the remaining capacity until the running job finishes. The full-context final warm-up may also use spare CPU threads. GPU scheduling and the four-thread cap are unchanged.

In an exploratory tiny.en test, a fixed four threads per role took about 1.07 s for a concurrent final, up from 0.79 s with three each. Giving four to the first worker and two to the second also delayed finals when interim started first. A shorter warm-up changed punctuation in subsequent real transcriptions and was reverted. All retained passes keep the original encoder windows, sampling settings, timestamps, prompts and fallback behavior.

## Measurements

Median time per 11-second JFK decode in milliseconds. Each process loads the model and runs the backend's normal synthetic warm-up. Iteration zero is the first real decode. The median excludes that iteration and covers five subsequent passes for base.en and small.en, four for tiny.en, and six pairs for simultaneous work. CPU load and task placement vary. Results apply to this host and workload.

| Workload | Before (ms) | After (ms) | Peak RSS before → after (MiB) |
|---|---:|---:|---:|
| base.en interim | 753.8 | 642.2 | 226.3 → 220.9 |
| small.en final | 5,897.6 | 4,655.4 | 638.3 → 636.2 |
| tiny.en interim | 359.1 | 311.7 | 139.6 → 135.8 |
| tiny.en final | 685.0 | 568.2 | 153.9 → 151.7 |
| tiny.en paired interim / final | 481.2 / 813.5 | 484.4 / 813.0 | 283.8 → 279.3 |

The isolated probes create one worker with a two-role configuration. The pair probe uses the engine's two owner threads and reports combined process memory. On this host the largest gains apply to repeated jobs for one role. The first real decode after warm-up starts with the original balanced thread count. Its time was similar on base.en (770 → 779 ms) and small.en (5,624 → 5,670 ms). Machines with eight or more logical CPUs already reach the four-thread cap for each worker.

The full local Realtime test with tiny.en for both roles, Silero and 100 ms chunks took **1,432.6 → 1,228.7 ms** (median of seven timed runs after one warm-up). This includes ingestion through receipt of the final transcript. GNU time measured 299,708 → 297,676 KiB peak RSS for these processes. Both printed the same warm-up transcript and passed the probe's final-text check on every iteration.

### Startup and memory

| Isolated model | Load including warm-up (ms) | Load without warm-up (ms) | Bytes read during normal load |
|---|---:|---:|---:|
| base.en | 571 → 517 | 153 → 125 | 295,929,583 → 147,965,372 |
| small.en | 5,413 → 4,430 | 399 → 342 | 975,229,563 → 487,615,362 |

Load times are single observations with cached files. Paired tiny.en startup varied from 860 ms before to 913 ms after. The process reads come from Linux `/proc/self/io` (`rchar`), which includes cache hits and a small counter-reading overhead. The loader now skips the redundant full-file read and its 4 MiB buffer when there is no progress display. A live progress display keeps the percentage readout and uses 256 KiB of scratch space.

Peak resident memory comes from `VmHWM`, sampled separately from heap tracing. Most memory remains in the native model and inference state. The workers keep independent contexts because b4938 does not support concurrent decoding on the same context.

GNU gprofng heap tracing on the standalone tiny.en final probe recorded 481,985,052 → 477,829,091 cumulative bytes and 106,905 → 106,930 allocation calls. This includes loading, synthetic warm-up and two JFK decodes. The roughly 4 MiB change matches the removed staging buffer. Allocation counts were effectively flat. These totals include native code and process setup, so they differ from the Rust-only per-request counters in the [Realtime benchmarks](README.md).

## Quality checks

The comparison matched transcript strings, including punctuation and casing, and all returned word-end sample indices in 52 paired outputs. These include repeated JFK decodes, simultaneous jobs, cold decodes, and JFK plus six LibriSpeech clips on both base.en interim and small.en final. Final passes return no word-end indices. The corpus uses full clips passed directly to the backend. This measures parity with the baseline. Absolute word error rate was outside this comparison. The same comparison rejected the shorter warm-up experiment.

## Reproduction

Follow the [fixture setup](../../crates-speech/PIPELINE.md#testing) for the CPU library and JFK recording. Point `MODELS` at a directory containing the tiny.en, base.en and small.en GGML files and `CLIPS` at the six unpacked long-speech fixtures. The probe writes JSON Lines to stdout, including transcript text. Use trusted recordings and avoid publishing sensitive logs.

```sh
python3 scripts/bench/run.py --profile cd6457c e16377b
out=target/bench-audit
unset RUNVIL_WHISPER_FINAL_MODEL BENCH_COLD
for revision in cd6457c6dc9d e16377bc9852; do
    probe="$out/$revision-profile"
    export RUNVIL_WHISPER_MODEL="$MODELS/ggml-tiny.en.bin"
    "$probe" pair 6 > "$out/$revision-pair.jsonl"
    for role in interim final; do
        "$probe" "$role" 4 > "$out/$revision-tiny-$role.jsonl"
    done
    for model in base small; do
        role=interim
        if [ "$model" = small ]; then role=final; fi
        export RUNVIL_WHISPER_MODEL="$MODELS/ggml-$model.en.bin"
        BENCH_COLD=1 "$probe" "$role" 0 > "$out/$revision-cold-$model.jsonl"
        "$probe" "$role" 5 > "$out/$revision-$model.jsonl"
        "$probe" "$role" 0 "$CLIPS"/*.wav > "$out/$revision-corpus-$model.jsonl"
    done
done
for case in pair tiny-interim tiny-final base small cold-base cold-small corpus-base corpus-small; do
    python3 scripts/bench/compare.py "$out/cd6457c6dc9d-$case.jsonl" "$out/e16377bc9852-$case.jsonl" || exit 1
done
```

Use separate processes for profiling and wall timing. With the tiny.en model and Silero paths exported, the following commands collect heap traffic for a standalone decoder and CPU samples for the service. GNU gprofng requires fresh experiment directories.

```sh
export RUNVIL_WHISPER_MODEL="$MODELS/ggml-tiny.en.bin"
python3 scripts/bench/run.py --native --repeats 7 cd6457c e16377b
for revision in cd6457c6dc9d e16377bc9852; do
    /usr/bin/time -f "%M KiB" "$out/$revision-time" 7 native
    gprofng collect app -p off -H on -o "$out/$revision-heap.er" "$out/$revision-profile" final 1
    gprofng display text -metrics i+heapallocbytes:i+heapalloccnt:name -limit 10 -functions "$out/$revision-heap.er"
    gprofng collect app -p 5 -o "$out/$revision-cpu.er" "$out/$revision-time" 3 native
    gprofng display text -limit 15 -functions "$out/$revision-cpu.er"
done
```

## CPU time follow-up

The original 13.5% increase was a comparison of two sampled runs. Of the
additional 2.705 CPU-seconds, 1.180 were in FP16 dot products, 0.510 in
tiled attention and 0.695 in libgomp. The four-thread solo policy finishes
earlier on this three-core host, but the speedup falls short of the increase
in active threads. The profile attributes most of the difference to compute
kernels. It cannot separate effects such as clock frequency, memory stalls
and sharing cores between hardware threads.

We repeated the comparison without sampling and alternated process order.
The scheduling comparison uses `cd6457c` and `ff78f9a` with the packaged
runtime. The kernel comparison holds the `ff78f9a` executable fixed and
changes only the runtime from the package to the local build from `cb7d73d`.
Each row reports medians across processes. CPU time includes all threads,
startup, one warm-up recording, three timed recordings and teardown. Warm
latency is the median of each process's three timed JFK latencies.
[Raw measurements](native-cpu.csv) include the order of every run.

| Comparison | Rounds | CPU seconds | Wall seconds | Warm latency (ms) |
|---|---:|---:|---:|---:|
| Scheduling and loader changes | 4 | 19.318 → 21.408 | 6.624 → 5.958 | 1,406 → 1,233 |
| Packaged → local AVX-512 | 6 | 21.074 → 15.701 | 5.910 → 4.518 | 1,232 → 933 |

The unprofiled CPU increase was 10.8%. The local build saved 25.5% of CPU
time and 24.3% of warm latency against the current package. These are CPU
seconds per fixed workload. The four-thread limit and peak parallelism are
unchanged. This experiment used the original opt-in build. The [managed runtime](#managed-linux-cpu-runtime) now includes both kernels. Hardware, scheduling, compiler and runtime differences can affect the result.

Changing only the packaged GNU OpenMP wait strategy was less effective.
Four alternating pairs with `GOMP_SPINCOUNT=10000` reduced median CPU time
from 21.04 to 20.15 seconds. Warm latency went from 1,197 to 1,182 ms, but
the shorter wait ranged from 1,131 to 1,376 ms and median process wall time
rose from 5.89 to 5.94 seconds. One exploratory `OMP_WAIT_POLICY=PASSIVE`
run took 7.62 seconds with over 100,000 voluntary context switches. The
library leaves these process-wide settings to the host application.

The [kernel](../../crates/build-xtask/native/runvil.h) computes four rows by two columns
at a time, reusing six half-to-float conversions per lane across eight dot
products that previously needed sixteen. It accumulates in float32 and
keeps the original FMA and reduction order. The [dispatch](../../crates/build-xtask/native/b4938.patch)
stays inside the worker's block and broadcast slice. It leaves incomplete
tiles, unsupported dimensions and other types to ggml. The build checks
threaded matrix outputs against the original dot product bit for bit.
Model precision, inputs, prompts, sampling and context lengths are unchanged.

The local tiny.en 5 ms sampling profile recorded 15.980 CPU-seconds.
Inclusive matrix multiplication fell from 14.005 to 7.670 seconds. The
tile accounted for 4.660 exclusive seconds and the original FP16 dot
product for another 2.345. Tiled attention still took 3.355 seconds and
libgomp 1.345 seconds.

All 48 Realtime finals in the six-round runtime comparison matched. The
[decoder comparison](compare.py) also matched all 52 outputs described
above, including every returned word-end sample. The decoder probes below
use the earlier packaged logs and one local run of the same probe suite,
so they have less replication than the Realtime comparison.

| Workload | Packaged (ms) | Local (ms) | Peak RSS packaged → local (MiB) |
|---|---:|---:|---:|
| base.en interim | 642.2 | 443.0 | 220.9 → 220.8 |
| small.en final | 4,655.4 | 2,930.3 | 636.2 → 636.0 |
| tiny.en interim | 311.7 | 234.1 | 135.8 → 135.7 |
| tiny.en final | 568.2 | 444.4 | 151.7 → 151.4 |
| tiny.en paired interim / final | 484.4 / 813.0 | 360.3 / 602.2 | 279.3 → 279.1 |

To repeat the comparisons, follow the fixture setup above with tiny.en,
Silero and the packaged CPU library exported. Use a fresh shell without
OpenMP overrides. The probe checks all Realtime finals, including warm-up.

```sh
out=target/bench-audit
python3 scripts/bench/run.py --native --repeats 2 cd6457c ff78f9a
before="$out/cd6457c6dc9d-time"
current="$out/ff78f9a48dd4-time"
python3 scripts/bench/cpu.py "$before" "$current" --rounds 4
library=$(cargo xtask speech cpu build) || exit 1
python3 scripts/bench/cpu.py "$current" "$current" --after-lib "$library" --rounds 6
RUNVIL_WHISPER_LIBRARY="$library" gprofng collect app -p 5 -o "$out/local-cpu.er" "$current" 3 native
gprofng display text -limit 15 -functions "$out/local-cpu.er"
```

For the 52 decoder comparisons, use the reproduction loop above with
`e16377bc9852-profile` on both sides, changing the output prefix and
`RUNVIL_WHISPER_LIBRARY` between runs. Compare each pair with `compare.py`.

## Managed Linux CPU runtime

The release archive from `7a140d5` supplies the baseline. The managed
installation from `2c69ea0` uses the same archive with the [pinned CPU
backend](../../crates-speech/runvil-speech-assets/native/linux-x86_64/README.md) built from
`43ebb90`. Both use the same release-mode `7a140d5` probe. The library paths
came from separate installations in one cache. Timing covers inference and
startup as above, excluding downloads and installation.

The Xeon host supports AVX-512F. Disabling it in the same binary exercised
AVX2 on the same hardware. A separate 5 ms gprofng profile verified the
active kernel in each process, with 4.435 CPU-seconds in
`runvil_tile_avx512` under automatic selection and 6.035 seconds in
`runvil_tile_avx2` with the override. That revision used two 2×2 AVX2 blocks
to cover the same outputs as one 4×2 AVX-512 block. Both implementations
reused converted inputs and preserved the baseline FP32 accumulation order.

The [six rounds](managed-cpu.csv) cover every ordering of the three cases.
These are medians of process CPU seconds, wall seconds and per-process
warm latency for the tiny.en Realtime workload. Each process transcribed
JFK four times. All 72 finals matched exactly.

| Managed CPU | CPU seconds | Wall seconds | Warm latency (ms) |
|---|---:|---:|---:|
| Original package | 21.177 | 5.925 | 1,222.9 |
| Automatic AVX-512F | 15.472 | 4.437 | 903.6 |
| AVX2 fallback | 16.878 | 4.833 | 977.8 |

CPU time fell 26.9% with AVX-512 and 20.3% with AVX2. Warm latency fell
26.1% and 20.0% respectively. Results on an AVX2-only machine may differ.

| Isolated warm latency (ms) | Original | Automatic | AVX2 |
|---|---:|---:|---:|
| base.en interim | 642.2 | 439.3 | 502.8 |
| small.en final | 4,655.4 | 3,074.8 | 3,544.7 |
| tiny.en interim | 311.7 | 255.5 | 271.7 |
| tiny.en final | 568.2 | 460.5 | 471.3 |
| tiny.en simultaneous interim / final | 484.4 / 813.0 | 383.0 / 601.7 | 412.3 / 677.0 |

The isolated and paired measurements use the earlier packaged decoder
logs above and one run per new dispatch path. They have less replication
than the Realtime results. Each managed path matched all 52 reference
outputs exactly, including spelling, punctuation and every returned
word-end sample. The fixtures cover cold, warm and simultaneous JFK
decodes and six LibriSpeech clips. This measures parity on the tested
recordings. It does not establish a population word error rate.

### Reproduce the managed comparison

Use the [native fixtures](../../crates-speech/PIPELINE.md#testing) with tiny.en, JFK and
Silero exported. Set `RUNVIL_SPEECH_CACHE` to an absolute cache directory.
`cargo xtask speech managed` provisions and tests the default runtime and
the two larger models. Extract the unchanged archive separately for the
baseline. Run this from the repository root with a clean loader path.

```sh
set -e
cargo xtask speech managed
root="$RUNVIL_SPEECH_CACHE/whisper.cpp/b4938/linux-x86_64"
digest=$(sha256sum crates-speech/runvil-speech-assets/native/linux-x86_64/libggml-cpu.so.0 | cut -d ' ' -f 1)
set -- "$root"/*-"$digest"
test "$#" = 1 && test -d "$1" || exit 1
original=$(mktemp -d)
unzip -q "$1/whisper-b4938-linux-x86_64.zip" -d "$original"
export RUNVIL_WHISPER_LIBRARY="$original/libwhisper.so"
python3 scripts/bench/run.py --native --repeats 2 7a140d5
probe=target/bench-audit/7a140d5347d1-time
python3 scripts/bench/cpu.py "$probe" "$probe" --after-lib "$1/lib/libwhisper.so" --include-avx2
```

For the decoder suite, build `python3 scripts/bench/run.py --profile 7a140d5`
and use the same probe for each of the three library settings. Repeat the
[fixture loop](#reproduction) with different output prefixes. For the two
managed runs set `RUNVIL_WHISPER_LIBRARY` to the installed library and
use separate processes with `RUNVIL_WHISPER_DISABLE_AVX512` unset and
set to `1`. Check each log against the original with `compare.py`.

## Linux x86-64 register use

The [managed library](../../crates-speech/runvil-speech-assets/native/linux-x86_64/README.md)
at `252575f` and the replacement built from `a5bbbcb` use the same GCC
13.3 toolchain and b4938 sources. The Windows and Apple kernels are unchanged.

### What GCC emitted

* **AVX2.** Each old 2×2 loop kept 13 of its 16 vector sums in registers.
  Three memory-source FMAs read 32 bytes apiece from the stack and stored
  the results back for every 32 input elements. Across both halves of a
  4×2 tile that cost 384 bytes of stack traffic per group. The new loop
  processes one of four independent vectors per pass. It keeps eight sums
  in registers, reuses each column across four rows and reduces the number
  of FP16 conversions per group from 32 to 24. It saves partial sums between
  passes in 1 KiB of scratch. There are no stack accesses in the inner loop.
  A full pass at width 3,072 would revisit 36 KiB of inputs on a core with
  32 KiB of L1 data cache. Blocking at 768 limits this to 9 KiB per worker and
  preserves each FMA chain across block boundaries. An intermediate
  1,536-element block improved single-thread measurements at short widths
  but cost 4.0% more CPU in a [four-round Realtime comparison](linux-avx2-block1536.csv)
  at `42ca922`. Two such blocks exceed the 32 KiB shared by sibling threads.
* **AVX-512F.** The old loop already held all 16 sums in ZMM registers.
  GCC cleared a 1 KiB array before the loop, then wrote all 16 sums to it
  and read them back for reduction. Four separate columns with explicit
  row indices eliminate the clear and all vector stack traffic. Both paths
  now reduce four rows together in six horizontal adds per tile, down from
  16. Each output still combines vectors in the order (0 + 2) + (1 + 3)
  before folding the halves and adjacent pairs.

Inspect the actual libraries after rebuilding. Different compiler versions
can produce different register allocations.

```sh
cpu=crates-speech/runvil-speech-assets/native/linux-x86_64/libggml-cpu.so.0
for isa in avx2 avx512; do
    objdump -d -Mintel --disassemble=runvil_tile_$isa "$cpu"
done
```

### Matrix and Realtime measurements

Measured on the same Xeon W-2125 under WSL2 (three cores, six logical
CPUs). AVX2 was selected with `RUNVIL_WHISPER_DISABLE_AVX512=1` on the
AVX-512F host. Results may differ on an AVX2-only CPU.

The [matrix results](linux-matrix.csv) are medians of eight runs in
CPU nanoseconds per output. The single-thread benchmark times only the
warmed FP16 graph (384 rows, 32 columns, three slices). The checker
compares every output byte for byte against the b4938 dot product
outside the timed region.

| Width | AVX2 before | After | Change | AVX-512 before | After | Change |
|---:|---:|---:|---:|---:|---:|---:|
| 384 | 16.42 | 14.70 | -10.5% | 12.55 | 9.23 | -26.5% |
| 512 | 20.88 | 18.36 | -12.0% | 14.47 | 11.20 | -22.6% |
| 768 | 29.64 | 26.46 | -10.7% | 19.14 | 15.53 | -18.9% |
| 1,536 | 56.03 | 54.13 | -3.4% | 37.30 | 33.94 | -9.0% |
| 3,072 | 110.31 | 109.56 | -0.7% | 73.62 | 70.41 | -4.4% |

The [Realtime results](linux-dispatch.csv) use the same `7a140d5`
probe in each fresh process for eight balanced rounds. Process times
include startup, one warm-up and three measured tiny.en JFK recordings.
Warm latency is the median of per-process medians. All 128 final transcripts
matched.

| Path | CPU (s) | Change | Wall (s) | Warm (ms) | Change |
|---|---:|---:|---:|---:|---:|
| AVX2 | 17.271 → 16.780 | -2.8% | 4.933 → 4.816 | 1,018.3 → 967.5 | -5.0% |
| AVX-512F | 15.280 → 14.306 | -6.4% | 4.386 → 4.169 | 897.3 → 863.9 | -3.7% |

AVX-512 used less CPU in all eight rounds and improved warm latency
in seven. AVX2 improved each metric in six rounds. Treat the smaller
differences, especially the 0.7% change at width 3,072, as sensitive
to run-to-run variation. These percentages compare revisions on each
path separately. The baseline already included the first generation
of managed CPU optimizations.

Each kernel matched 26 decoder outputs from both the unmodified release
and the previous managed library. The check covers tiny.en interim,
final and simultaneous JFK decodes, base.en interim and small.en final
on JFK and six LibriSpeech recordings. It compares exact text and all
reported word ends. This measures parity on these recordings.
To repeat the checks, use the [fixture loop](#reproduction)
with two repeats for tiny.en and the pair, plus the two corpus commands.
Use the same repeat counts on each version and compare with `compare.py`.

### Reproduce the Linux kernel comparison

Set `RUNVIL_SPEECH_CACHE` to the same absolute directory in both checkouts.
In the standalone runvil-speech checkout at `252575f`, run its original
`cargo xtask native managed` command. In Core, run `cargo xtask speech managed`
as in the [managed comparison](#reproduce-the-managed-comparison).
Run the commands below from Core with the same tiny.en Realtime probe and
fixture variables as above. On an AVX2-only CPU both selections run AVX2.

```bash
root="$RUNVIL_SPEECH_CACHE/whisper.cpp/b4938/linux-x86_64"
before=$(find "$root" -path '*-10048cc945c03f48*/lib/libwhisper.so' -print -quit)
after=$(find "$root" -path '*-22aadf1cf054c784*/lib/libwhisper.so' -print -quit)
test -f "$before" && test -f "$after" || exit 1
probe=target/bench-audit/7a140d5347d1-time
python3 scripts/bench/cpu.py "$probe" "$probe" --compare-dispatch --rounds 8 \
    --before-lib "$before" --after-lib "$after"
```

For the matrix runs, use the verified source archive cached by
`cargo xtask speech cpu build`. Compile one checker and reuse it with
both installations. Each round rotates the starting position. Every
four rounds cover every adjacent ordered pair once within a round.

```bash
set -euo pipefail
work=$(mktemp -d)
tar -xzf target/native-fixtures/whisper-b4938.tar.gz -C "$work"
check="$work/check"
gcc -O2 -DRUNVIL_BENCH_PROCESS_CPU -Wall -Wextra -Werror -I"$work/whisper.cpp-b4938/ggml/include" \
    crates/build-xtask/native/check.c -L"$(dirname "$before")" -lggml-cpu -lggml-base -o "$check"
echo 'round,case,width,ns_per_output'
for round in {1..8}; do
    for offset in 0 1 3 2; do
        case $(((round - 1 + offset) % 4)) in
            0) label=before;      library=$before; cap=0 ;;
            1) label=after;       library=$after;  cap=0 ;;
            2) label=before-avx2; library=$before; cap=1 ;;
            3) label=after-avx2;  library=$after;  cap=1 ;;
        esac
        LD_LIBRARY_PATH="$(dirname "$library")" RUNVIL_WHISPER_DISABLE_AVX512="$cap" \
            "$check" --bench | sed "1d;s/^/$round,$label,/"
    done
done
```

## Windows x86-64

The measurements below describe the first managed Windows build. See the
[AVX-512 investigation](#windows-avx-512-investigation) and
[AVX2 investigation](#windows-avx2-investigation) for the current
kernels and comparisons with their predecessors.

Native Windows on a Xeon W-2125 exposed four physical cores and eight
logical CPUs. The release-mode Rust 1.99.1 probe from d60332e ran the same
tiny.en Realtime workload with Silero and 100 ms JFK chunks in all three
cases. The baseline used the original b4938 Windows archive. The two
candidates used the installation from 5f2f730 after an offline upgrade
from that archive. Only ggml-cpu.dll changed.

[Six rounds](windows-cpu.csv) cover every ordering. Process CPU is the
sum of user and kernel time across threads. Wall and CPU times include
startup, a warm-up recording, three timed recordings and shutdown. Warm
latency measures the three timed recordings through the final transcript.
The table gives medians across the six processes per case.

| CPU path | CPU seconds | Wall seconds | Warm latency (ms) |
|---|---:|---:|---:|
| Original package | 22.946 | 6.205 | 1,285.0 |
| Automatic AVX-512F | 17.375 | 4.928 | 1,004.4 |
| Forced AVX2 | 21.860 | 5.921 | 1,233.3 |

Automatic selection reduced process CPU time by 24.3% and warm latency
by 21.8%. Forced AVX2 reduced them by 4.7% and 4.0% on this AVX-512 host.
The [first six rounds](windows-staged.csv) with the same DLL staged
beside the release libraries before installer integration showed 21.6%
and 16.8% reductions for automatic dispatch and 7.2% and 1.4% for AVX2.
The smaller AVX2 changes are sensitive to run-to-run variation.

All 72 final transcripts in each experiment matched exactly. Separate
profile runs compared each optimized path against 26 outputs from the
original. These covered tiny.en interim, final and paired JFK decodes
(three iterations per role) plus base.en interim and small.en final on
JFK and six LibriSpeech clips (one iteration each). Text and every
returned word-end sample matched. Both paths also passed the threaded
[matrix check](../../crates/build-xtask/native/check.c) and the default installation
passed the live managed test with base.en, small.en and Silero.

### Reproduce Windows timings

Use a Windows checkout, native Cargo and the same [fixtures](../../crates-speech/PIPELINE.md#testing).
Set RUNVIL_SPEECH_CACHE, RUNVIL_WHISPER_AUDIO, RUNVIL_WHISPER_MODEL
(tiny.en) and RUNVIL_SILERO_MODEL to absolute paths. After installing the
runtime, unpack the verified ZIP from the new cache directory into a
separate directory. Set RUNVIL_WHISPER_LIBRARY to that original whisper.dll
and $managed to the absolute path of the corresponding cached lib\whisper.dll.

~~~powershell
cargo xtask speech managed
python scripts/bench/run.py --native --repeats 2 worktree
.\scripts\bench\windows.ps1 -Probe target\bench-audit\worktree-time.exe -Original $env:RUNVIL_WHISPER_LIBRARY -Managed $managed
~~~

## Windows AVX2 investigation

The earlier 4.7% Windows and 20.3% Linux CPU savings were measured against
different release builds. The Linux runtime uses GCC and OpenMP, while
Windows uses MSVC without OpenMP. The two operating systems also exposed
different core counts. The following experiment holds the OS, release,
machine, probe, thread policy and models constant to isolate the Windows
kernel change.

### What changed in the loop

The 2×2 kernel in `b4e0aeb` maintained four independent vector sums per
output. That fills all 16 AVX2 registers before loading any inputs. In
the Windows DLL, MSVC 14.44 kept all 16 sums in a stack array. Each group
of 32 input elements required 16 accumulator reads and 16 writes per
2×2 block. The Linux GCC build unrolled the loop and spilled only three
of those sums. The released binaries can be inspected with
`objdump -d -Mintel` and the Linux kernel with
`objdump -d -Mintel --disassemble=runvil_tile_avx2`.

The new MSVC [kernel](../../crates/build-xtask/native/runvil.h) processes four rows and
two columns in four passes. Each pass starts at a different eight-element
offset and advances by 32 FP16 values. All eight running sums stay in
registers until the end of the pass. The inner loop converts six vectors
for eight FMAs. Across the full 4×2 tile this cuts the conversion count
from 32 to 24 per group of 32 elements. The tradeoff is four traversals
of the inputs and a fixed 1 KiB of partial sums per tile. The FMA order
within each vector and the final (0+2)+(1+3) reduction remain unchanged.

### End-to-end comparison

The [six Windows rounds](windows-avx2.csv) use the same tiny.en Realtime
workload and Xeon W-2125 as above. The original b4938 Windows package,
the previous managed DLL from `b4e0aeb`, and the installed DLL from
`122a952` run in every order. Both managed runs cap the CPU at AVX2 on
this AVX-512-capable machine. Each process includes startup and four JFK
recordings. Warm latency excludes the first recording.

| Windows CPU path | CPU seconds | Wall seconds | Warm latency (ms) |
|---|---:|---:|---:|
| Original b4938 | 23.297 | 6.365 | 1,283.8 |
| Previous AVX2 | 21.938 | 6.008 | 1,256.9 |
| Updated AVX2 | 17.086 | 4.878 | 977.1 |

The previous fallback saved 5.8% CPU time in this run, close to the
earlier 4.7%. The updated fallback saved 26.7% against the same release.
Compared directly with the previous fallback, median process CPU time
fell 22.1%, wall time fell 18.8% and warm latency fell 22.3%. The new
fallback used less CPU time and finished faster in every round.

### Single-thread FP16 matrix execution

The [graph measurements](windows-avx2-matrix.csv) use the same DLLs and
six orders. Each sample times repeated executions of a warmed ggml graph
with 384 rows, 32 columns and three broadcast slices. The iteration counts
are 64, 48, 32, 16 and 8 respectively. The table gives median nanoseconds
per output, excluding setup and the bitwise check against the original
dot implementation.

| Input width | Original | Previous AVX2 | Updated AVX2 |
|---:|---:|---:|---:|
| 384 | 32.08 | 25.03 | 15.71 |
| 512 | 37.77 | 32.30 | 20.11 |
| 768 | 51.32 | 47.06 | 26.77 |
| 1,536 | 110.66 | 92.11 | 56.95 |
| 3,072 | 226.97 | 178.22 | 119.68 |

### Quality checks

All 72 final transcripts matched exactly. On the separate decoder fixtures,
both forced AVX2 and automatic dispatch matched all 26 original outputs
and the previous AVX2 outputs, including punctuation and all reported word
ends. These cover tiny.en solo and paired JFK decodes plus base.en interim
and small.en final decodes of JFK and six LibriSpeech clips. The Windows
live test passed on forced AVX2 after upgrading offline from a cache holding
the previous two-digest archive. Results are specific to the tested recordings
and CPU.

### Reproduce the AVX2 comparison

Follow the [Windows setup](#reproduce-windows-timings). To create the
previous installation, copy the stock directory and replace only
`ggml-cpu.dll` with the file from `b4e0aeb`. Set `$previous` to the path
of that directory's `whisper.dll`. Use the same probe for all three cases.

~~~powershell
.\scripts\bench\windows.ps1 -Probe target\bench-audit\worktree-time.exe -Original $env:RUNVIL_WHISPER_LIBRARY -Previous $previous -Managed $managed
~~~

The script rejects identical CPU binaries. For the matrix comparison
run [check.exe --bench](../../crates-speech/runvil-speech-assets/native/windows-x86_64/README.md#avx2-verification)
in the same six orders with AVX-512 disabled.

## Windows AVX-512 investigation

The previous DLL from `cd4d9a9` stored all sixteen FP32 vector sums in
a 1 KiB stack array. Each step of the inner loop updated eight sums with
memory-source FMAs and eight 64-byte stores. Two steps per 32 input
elements meant 2 KiB of accumulator traffic per 4×2 tile per group. The
final reduction also copied vectors to the stack and called a non-inlined
helper eight times per tile.

In a separate MSVC 14.44 experiment, explicitly naming the sixteen sums
reduced spills but the AVX2 compilation target limited the allocator to
ZMM0–15. Compiling the same experiment with /arch:AVX512 used the upper
registers and removed the spills. That flag also permits instructions
outside the AVX-512F feature check. The DLL therefore retains its AVX2
build flags and links a single [Windows x64 leaf function](../../crates/build-xtask/native/runvil-avx512.asm)
assembled with MASM.

The function uses ZMM16–31 for running sums and ZMM0–5 for the inputs.
Each group converts twelve vectors and performs sixteen register-only FMAs.
The only stack accesses load the three extra arguments. Each row preserves
the original FP32 FMA sequence and the (0+2)+(1+3) reduction. The kernel
combines the horizontal additions for four independent rows and stores
them together. The AVX2 inner loop was byte-identical across the two DLLs.

### Windows Realtime comparison

[Six balanced rounds](windows-avx512.csv) used the Xeon W-2125 with
AVX-512F enabled by the OS and normal feature detection in both managed
DLLs. The updated DLL came from the verified installation of `435ed5c`.
All three cases used the same `cd4d9a9` release-mode probe, tiny.en,
Silero and 100 ms JFK chunks. Process CPU and wall time include startup,
one warm-up recording, three timed recordings and shutdown. Warm latency
excludes the first recording. Each number is the median across six processes.

| Windows CPU path | CPU seconds | Wall seconds | Warm latency (ms) |
|---|---:|---:|---:|
| Original b4938 | 22.844 | 6.259 | 1,284.8 |
| Previous AVX-512 | 17.821 | 5.083 | 1,022.9 |
| Updated AVX-512 | 13.914 | 4.062 | 809.9 |

The updated kernel reduced median process CPU time by 21.9%, wall time
by 20.1% and warm latency by 20.8% relative to the previous AVX-512
kernel. It used less CPU time and finished faster in every round. Relative
to the original release, CPU time fell 39.1% and warm latency fell 37.0%.

### AVX-512 matrix timings

The [single-thread graph runs](windows-avx512-matrix.csv) follow the
[same procedure as the AVX2 measurements](#single-thread-fp16-matrix-execution).
The table gives median nanoseconds per output. The check compared each
float with the unmodified dot product outside the timed interval. Separate
checks also exercised unaligned input strides, broadcast slices and tails.

| Input width | Original | Previous AVX-512 | Updated AVX-512 |
|---:|---:|---:|---:|
| 384 | 31.40 | 17.48 | 8.66 |
| 512 | 37.47 | 21.23 | 10.48 |
| 768 | 50.77 | 29.56 | 14.40 |
| 1,536 | 104.52 | 55.71 | 31.93 |
| 3,072 | 210.90 | 108.99 | 66.63 |

### Transcription and reproduction

All 72 Realtime final transcripts matched exactly. Separately, auto and
forced AVX2 each matched all 26 reference outputs from the release and
the corresponding previous managed path, including punctuation and every
returned word-end sample. The [decoder fixtures](#windows-x86-64) cover
tiny.en solo and paired JFK decodes, base.en interim and small.en final
on JFK and six LibriSpeech clips. The live Windows test also passed after
an offline upgrade from the previous CPU cache. These measurements apply
to the tested CPU, models and recordings.

Use the [Windows timing setup](#reproduce-windows-timings) with three
separate library directories. Copy the stock directory for the previous
case, replace its ggml-cpu.dll with the one from `cd4d9a9`, and point
`$previous` at the adjacent whisper.dll. Point `$managed` at the new
installed whisper.dll.

~~~powershell
.\scripts\bench\windows.ps1 -Probe target\bench-audit\worktree-time.exe -Original $env:RUNVIL_WHISPER_LIBRARY -Previous $previous -Managed $managed -CompareAutomatic
~~~

The switch keeps automatic dispatch enabled and cannot force unsupported
instructions. On hosts without AVX-512F or OS support the managed libraries
will use AVX2. For isolated measurements run the [matrix benchmark](../../crates-speech/runvil-speech-assets/native/windows-x86_64/README.md#avx-512f-verification)
in each directory in the same six orders with RUNVIL_WHISPER_DISABLE_AVX512
set to 0.

## Apple Silicon

The standard macos-aarch64-metal archive keeps its Metal and BLAS
backends. Only the CPU dylib changes. The NEON tile computes four dot
products at once and halves the input loads for the vector loop. It
retains all four FP16 accumulators per output, the same pairwise FP16
reduction and the final conversion and horizontal sum in FP32.

[Reproduction instructions](../../crates-speech/runvil-speech-assets/native/macos-aarch64-metal/README.md)
cover the cross build and the arithmetic check. The new library exports
the same 402 symbols. Under QEMU, the tile from the Mach-O binary matched
the release dot bit for bit on 3,072 outputs across 12 widths from 32 to
5,120. The same check passed when compiling the NEON header separately.

LLVM MCA 18 estimates the following for equal work on its Apple M1 model.
This comparison covers the steady-state vector loops including their
branches. It excludes setup, reduction, cache misses, threading and the
rest of Whisper. There was no native Mac available for timing or audio
validation.

| Modeled work for 40,000 groups of 32 products | Original | NEON tile |
|---|---:|---:|
| Instructions | 440,000 | 310,000 |
| Micro-ops | 680,000 | 390,000 |
| Cycles | 120,007 | 70,010 |

The model estimates 41.7% fewer inner-loop cycles. Native latency and
transcription parity remain to be verified by the hosted macOS job.
To reproduce the model from the two pinned binaries, run the following
in the Apple build directory. The tile handles four outputs per iteration.

~~~sh
llvm-objdump-18 -d --mattr=+fullfp16 --disassemble-symbols=_ggml_vec_dot_f16 original/libggml-cpu.0.dylib |
    sed -n '/5628c:/,/562b4:/p' | cut -f2- | sed 's/b.lo.*/b.lo loop/' > dot.s
llvm-objdump-18 -d --mattr=+fullfp16 --disassemble-symbols=_ggml_compute_forward_mul_mat build/libggml-cpu.0.dylib |
    sed -n '/2a54:/,/2acc:/p' | cut -f2- | sed 's/b.lo.*/b.lo loop/' > mat.s
llvm-mca-18 -mtriple=arm64-apple-macos -mcpu=apple-m1 -iterations=40000 dot.s
llvm-mca-18 -mtriple=arm64-apple-macos -mcpu=apple-m1 -iterations=10000 mat.s
~~~

## Native managed comparisons

Set `RUNVIL_SPEECH_CACHE` to an absolute directory, run
`cargo xtask speech managed` and then `python3 -B scripts/bench/managed.py`
(use `python` on Windows). The probe resolves the verified installation,
extracts the pinned release into a separate directory and uses a fresh
process for each library and role. The script reports the median of three
warm JFK decodes after one initial decode, fails on changed text or word
ends, and records the results in the CI job summary. Use a native arm64
Python and Rust toolchain on Apple Silicon. Set `RUNVIL_WHISPER_AUDIO`
to use a local JFK recording.
