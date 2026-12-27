"""Regenerate and check each Rust extraction beside its Lean proofs (Linux)."""

import argparse
import difflib
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
NIGHTLY = "nightly-2026-11-25"


def run_hax(out: Path, crate: Path, charon_args: str) -> Path:
    env = dict(os.environ, RUSTUP_TOOLCHAIN=NIGHTLY)
    package = crate.name
    version = subprocess.check_output(["cargo", "hax", "--version"], cwd=crate, env=env, text=True)
    if "version=0.5.1" not in version.splitlines():
        raise ValueError("expected cargo-hax 0.5.1")
    subprocess.run([
        "cargo", "hax", "-C", "--locked", ";", "into", "--output-dir", str(out), "lean",
        f"--charon-args={charon_args}",
        f"--aeneas-args=-dest '{out}'",
    ], cwd=crate, env=env, check=True)
    return out / package.title().replace("-", "") / "Extraction"


def run_charon(out: Path, crate: Path, charon_args: str, *, aeneas: bool = True) -> Path:
    """Use hax's pinned Charon directly when Aeneas cannot translate the body."""
    folder = out / "llbc"
    folder.mkdir()
    cache = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache"))
    binary = cache / "hax/tools/charon/nightly-2026.12.03/charon"
    if not binary.is_file():
        raise FileNotFoundError(f"missing {binary}, run cargo hax tools install with hax 0.5.1")
    dest = folder / (crate.name.replace("-", "_") + ".llbc")
    subprocess.run([
        binary, "cargo", *(["--preset=aeneas"] if aeneas else []), "--dest-file", dest,
        "--rustc-arg=--cfg=hax_compilation", "--rustc-arg=--cfg=hax_backend_lean",
        *shlex.split(charon_args), "--", "--locked", "-Zhost-config",
        "-Ztarget-applies-to-host", "--config",
        'host.rustflags=["--cfg","hax","--cfg","hax_backend_lean","--cfg","anodized_hax"]',
    ], cwd=crate, env=dict(os.environ, RUSTUP_TOOLCHAIN=NIGHTLY), check=True)
    return folder


def check_generated(path: Path, result: str, write: bool):
    if write:
        path.write_text(result, encoding="utf-8")
        return
    previous = path.read_text(encoding="utf-8")
    if previous != result:
        print("".join(difflib.unified_diff(previous.splitlines(True), result.splitlines(True),
                                           "checked in", "regenerated")))
        raise SystemExit(f"{path.name} changed. Regenerate with --write and review the proof.")
    print(f"{path.name} matches the Rust extraction.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="refresh generated definitions")
    parser.add_argument("--only", help="run one adapter by name, for example effects")
    args = parser.parse_args()
    mirror = ROOT / "Runvil"
    adapters = sorted(mirror.rglob("extract_*.py"))
    if args.only:
        adapters = [p for p in adapters if p.stem == "extract_" + args.only]
    if not adapters:
        parser.error("no matching extractors")
    for adapter in adapters:
        group, package, src, *_ = adapter.relative_to(mirror).parts
        if src != "src":
            raise ValueError(f"expected <group>/<crate>/src under {mirror}")
        crate = ROOT.parent / group / package
        spec = runpy.run_path(str(adapter))
        module = adapter.with_name(spec["MODULE"])
        print(f"Extracting {module.relative_to(mirror)}", flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            if spec.get("CHARON_ONLY"):
                # The Aeneas transform can fail on dynamic FnMut vtables.
                # A direct LLBC adapter can use Charon's type-checked defaults.
                folder = run_charon(Path(tmp), crate, spec["ARGS"],
                                    aeneas=not spec.get("CHARON_DEFAULTS"))
            else:
                folder = run_hax(Path(tmp), crate, spec["ARGS"])
            result = spec["specialize"](folder)
        if "BEGIN" in spec:
            before, rest = module.read_text(encoding="utf-8").split(spec["BEGIN"])
            _, after = rest.split(spec["END"])
            result = before + spec["BEGIN"] + result + spec["END"] + after
        check_generated(module, result, args.write)


if __name__ == "__main__":
    main()
