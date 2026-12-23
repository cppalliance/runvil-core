"""Compare a verified managed installation and its unmodified release in fresh processes."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import urllib.request
import zipfile

from compare import compare
from run import build, EXE, OUT, ROOT


def recording(work):
    if "RUNVIL_WHISPER_AUDIO" in os.environ:
        return Path(os.environ["RUNVIL_WHISPER_AUDIO"]).resolve(strict=True)
    audio = work / "jfk.wav"
    url = "https://raw.githubusercontent.com/ggml-org/whisper.cpp/b4938/samples/jfk.wav"
    with urllib.request.urlopen(url, timeout=60) as response:
        audio.write_bytes(response.read())
    if hashlib.sha256(audio.read_bytes()).hexdigest() != "59dfb9a4acb36fe2a2affc14bacbee2920ff435cb13cc314a08c13f66ba7860e":
        raise ValueError("unexpected JFK recording")
    return audio


def measure(probe, library, role, model, audio, log, avx2):
    env = dict(os.environ, RUNVIL_WHISPER_LIBRARY=str(library), RUNVIL_WHISPER_AUDIO=str(audio),
               RUNVIL_WHISPER_MODEL=model, RUNVIL_WHISPER_DISABLE_AVX512="1" if avx2 else "0")
    for key in ("RUNVIL_WHISPER_FINAL_MODEL", "BENCH_COLD", "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH"):
        env.pop(key, None)
    with log.open("wb") as output:
        subprocess.run([probe, role, "3"], env=env, stdout=output, check=True, timeout=600)


def benchmark(work):
    OUT.mkdir(parents=True, exist_ok=True)
    build(ROOT, "managed", profile=True, managed=True)
    probe = OUT / f"managed-profile{EXE}"
    assets = json.loads(subprocess.check_output([probe, "assets"]))
    managed = Path(assets["library"]).resolve(strict=True)
    platform = assets["platform"]
    if platform not in ("windows-x86_64", "macos-aarch64-metal", "linux-x86_64"):
        raise ValueError(f"no managed CPU comparison for {platform}")
    archive = Path(assets["archive"]).read_bytes()
    if hashlib.sha256(archive).hexdigest() != assets["sha256"]:
        raise ValueError("archive does not match the release")
    with zipfile.ZipFile(io.BytesIO(archive)) as release:
        release.extractall(work / "release")
    stock = work / "release" / managed.name
    audio = recording(work)
    rows = [f"### {platform} CPU warm median (ms)", "",
            "| Decode | Path | Original | Managed | Matching outputs |", "|---|---|---:|---:|---:|"]
    for role in ("interim", "final"):
        paths = {"stock": stock, "auto": managed}
        if platform.endswith("x86_64"):
            paths["avx2"] = managed
        # Reverse the order for the second model.
        order = list(paths) if role == "interim" else reversed(paths)
        for name in order:
            measure(probe, paths[name], role, assets[role], audio, work / name, name == "avx2")
        for name in list(paths)[1:]:
            result = compare(work / "stock", work / name)
            key = f"{role}_median_ms"
            rows.append(f"| {role} | {name} | {result['before'][key]:.1f} | "
                        f"{result['after'][key]:.1f} | {result['matched']} |")
    return "\n".join(rows)


if __name__ == "__main__":
    if not os.environ.get("RUNVIL_SPEECH_CACHE"):
        raise SystemExit("set RUNVIL_SPEECH_CACHE and run cargo xtask speech managed first")
    with tempfile.TemporaryDirectory() as directory:
        summary = benchmark(Path(directory))
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
            print(summary, file=output)
