"""Benchmark local speech on any checked-in revision with the same Rust probe."""
import argparse
import csv
import io
import json
import os
from pathlib import Path
from statistics import median, quantiles
import subprocess
import tarfile
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
OUT = ROOT / "target/bench-audit"
EXE = ".exe" if os.name == "nt" else ""


def build(source, name, profile=False, *, managed=False, transport=False):
    target = OUT / ("worktree-build" if source == ROOT else "build")
    command = ["cargo", "build", "--locked", "--offline", "--release",
               "-p", "runvil-speech", "--features", "test-fixtures",
               "--target-dir", target, "--message-format=json-render-diagnostics"]
    artifacts = subprocess.check_output(command, cwd=source)
    libs = {}
    for line in artifacts.splitlines():
        item = json.loads(line)
        for path in item.get("filenames", []):
            if path.endswith(".rlib"):
                libs[item["target"]["name"]] = path
    probe = "profile.rs" if profile else "main.rs"
    if transport:
        probe = "transport.rs"
        name += "-transport"
    flags = ["rustc", "--edition=2024", "-O", HERE / probe,
             "-L", f"dependency={Path(libs['tokio']).parent}"]
    if profile:
        dependencies = ["runvil_speech_engine", "runvil_speech_backend_whisper", "serde_json", "hound", "tokio"]
        if managed:
            flags.extend(["--cfg", "managed"])
            dependencies.extend(["runvil_speech_assets", "tokio_util"])
        for lib in dependencies:
            flags.extend(["--extern", f"{lib}={libs[lib]}"])
        subprocess.run([*flags, "-o", OUT / f"{name}-profile{EXE}"], check=True, cwd=ROOT)
        return
    for lib in ["runvil_speech", "tokio", "tokio_util", "serde_json", "base64", "hound"]:
        flags.extend(["--extern", f"{lib}={libs[lib]}"])
    if transport:
        for lib in ["axum", "futures_util", "tokio_tungstenite", "tower"]:
            flags.extend(["--extern", f"{lib}={libs[lib]}"])
    if "fn append_pcm16_owned" in (source / "crates-speech/runvil-speech/src/realtime/local.rs").read_text():
        flags.extend(["--cfg", "owned_pcm"])
    for mode in ["time", "alloc"]:
        extra = ["--cfg", "count_allocations"] if mode == "alloc" else []
        subprocess.run([*flags, *extra, "-o", OUT / f"{name}-{mode}{EXE}"], check=True, cwd=ROOT)


def prepare(ref, profile=False, *, transport=False):
    if ref == "worktree":
        build(ROOT, ref, profile, transport=transport)
        return ref
    rev = subprocess.check_output(["git", "rev-parse", "--verify", "--end-of-options",
                                   ref + "^{commit}"], cwd=ROOT, text=True).strip()
    with tempfile.TemporaryDirectory(dir=OUT) as temp:
        data = subprocess.check_output(["git", "archive", rev], cwd=ROOT)
        with tarfile.open(fileobj=io.BytesIO(data)) as archive:
            archive.extractall(temp, filter="data")
        # Cargo shares one target directory across archives with historical mtimes.
        for path in Path(temp).rglob("*.rs"):
            path.touch()
        build(Path(temp), rev[:12], profile, transport=transport)
    return rev[:12]


def measure(name, repeats, case):
    results = {}
    binary = name + "-transport" if case == "transport" else name
    for mode in ["time", "alloc"]:
        text = subprocess.check_output([OUT / f"{binary}-{mode}{EXE}", str(repeats), case],
                                       cwd=ROOT, timeout=600, text=True)
        (OUT / f"{name}-{case}-{mode}.csv").write_text(
            "case,iteration,ns,alloc,realloc,bytes\n" + text)
        for label, _, ns, *counts in csv.reader(text.splitlines()):
            times, allocs = results.setdefault(label, ([], []))
            if mode == "time":
                times.append(int(ns) / 1e6)
            else:
                allocs.append(list(map(int, counts)))
    for label, (times, allocs) in results.items():
        p95 = quantiles(times, n=100, method="inclusive")[94]
        print(name, label, f"{median(times):.3f}", f"{p95:.3f}",
              *(median(field) for field in zip(*allocs)), sep=",", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("refs", nargs="+", help="git revisions or worktree")
    parser.add_argument("--repeats", type=int, default=31)
    mode = parser.add_mutually_exclusive_group()
    parser.set_defaults(case="scripted")
    mode.add_argument("--transport", action="store_const", dest="case", const="transport",
                      help="benchmark loopback WebSocket and multipart routes")
    mode.add_argument("--native", action="store_const", dest="case", const="native",
                      help="use local JFK and Whisper fixtures")
    mode.add_argument("--profile", action="store_true", help="build standalone native probes")
    args = parser.parse_args()
    if args.repeats < 2:
        parser.error("at least two repetitions are needed")
    OUT.mkdir(parents=True, exist_ok=True)
    names = [prepare(ref, args.profile, transport=args.case == "transport") for ref in args.refs]
    if args.profile:
        for name in names:
            print(OUT / f"{name}-profile{EXE}")
        raise SystemExit
    print("revision,case,median_ms,p95_ms,alloc,realloc,bytes", flush=True)
    for name in names:
        measure(name, args.repeats, args.case)
