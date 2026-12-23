"""Compare Realtime probes in balanced order, checking transcripts and measuring process CPU."""
import argparse
import csv
from itertools import cycle, permutations
import os
from pathlib import Path
import resource
from statistics import median
import subprocess
import time


def measure(probe, library, repeats, *, avx2=False):
    library = library.resolve(strict=True)
    # Resolve companion ggml libraries from the same build, even when the
    # invoking shell already has a different build in its search path.
    search = [str(library.parent), os.getenv("LD_LIBRARY_PATH")]
    env = dict(os.environ, RUNVIL_WHISPER_LIBRARY=str(library), BENCH_TRANSCRIPTS="1",
               LD_LIBRARY_PATH=os.pathsep.join(filter(None, search)))
    env.pop("RUNVIL_WHISPER_DISABLE_AVX512", None)
    if avx2:
        env["RUNVIL_WHISPER_DISABLE_AVX512"] = "1"
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    result = subprocess.run([probe.resolve(strict=True), str(repeats), "native"],
                            env=env, capture_output=True, check=True, timeout=600)
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu = after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime
    rows = list(csv.reader(result.stdout.decode().splitlines()))
    if len(rows) != repeats or len(result.stderr.splitlines()) != repeats + 1:
        raise ValueError("unexpected probe output, rebuild with the current scripts/bench/run.py")
    return result.stderr, cpu, wall, [int(row[2]) / 1e6 for row in rows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path, help="baseline -time executable")
    parser.add_argument("after", type=Path, help="candidate -time executable")
    parser.add_argument("--before-lib", type=Path, default=os.getenv("RUNVIL_WHISPER_LIBRARY"))
    parser.add_argument("--after-lib", type=Path, default=os.getenv("RUNVIL_WHISPER_LIBRARY"))
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--repeats", type=int, default=3)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--include-avx2", action="store_true",
                      help="also run the candidate with AVX-512 disabled")
    mode.add_argument("--compare-dispatch", action="store_true",
                      help="compare both builds with automatic dispatch and with AVX-512 disabled")
    args = parser.parse_args()
    if not args.before_lib or not args.after_lib:
        parser.error("supply both libraries or set RUNVIL_WHISPER_LIBRARY")
    if min(args.rounds, args.repeats) < 1:
        parser.error("rounds and repeats must be positive")
    cases = [("before", args.before, args.before_lib, False),
             ("after", args.after, args.after_lib, False)]
    if args.compare_dispatch:
        cases.extend([("before-avx2", args.before, args.before_lib, True),
                      ("after-avx2", args.after, args.after_lib, True)])
        # Every four rounds balance positions and all 12 adjacent pairs.
        orders = cycle([cases[(i + offset) % 4] for offset in (0, 1, 3, 2)]
                       for i in range(4))
    else:
        if args.include_avx2:
            cases.append(("avx2", args.after, args.after_lib, True))
        orders = cycle(permutations(cases))
    reference = None
    print("round,case,process_cpu_s,process_wall_s,warm_median_ms")
    for index in range(args.rounds):
        for label, probe, library, avx2 in next(orders):
            transcript, cpu, wall, times = measure(probe, library, args.repeats, avx2=avx2)
            if reference is None:
                reference = transcript
            elif transcript != reference:
                raise ValueError(f"transcript changed in round {index + 1} ({label})")
            print(index + 1, label, f"{cpu:.3f}", f"{wall:.3f}", f"{median(times):.3f}",
                  sep=",", flush=True)


if __name__ == "__main__":
    main()
