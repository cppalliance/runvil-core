"""Regenerate and check each Rust extraction beside its Lean proofs (Linux)."""

import argparse
import concurrent.futures
import difflib
import hashlib
import json
import multiprocessing
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
NIGHTLY = "nightly-2026-11-25"
CHARON_VERSION = "nightly-2026.12.03"
AENEAS_VERSION = "build-cfd79c8"
CACHE_SCHEMA = 1

# Match cargo-hax 0.5.1's built-in core starting points when Aeneas translates
# the extracted LLBC.
HAX_CORE_STARTS = (
    "--start-from", "core::clone::Clone::clone_from",
    "--start-from", "core::cmp::PartialEq::ne",
    "--start-from", "core::cmp::PartialOrd::lt",
    "--start-from", "core::cmp::PartialOrd::le",
    "--start-from", "core::cmp::PartialOrd::gt",
    "--start-from", "core::cmp::PartialOrd::ge",
    "--start-from", "core::iter::range::Step::forward",
    "--start-from", "core::iter::range::Step::forward_unchecked",
    "--start-from", "core::iter::range::Step::backward",
    "--start-from", "core::iter::range::Step::backward_unchecked",
    "--start-from", "core::ops::range::RangeBounds::contains",
)

WORKSPACE_INPUTS = (
    "Cargo.toml",
    "Cargo.lock",
    ".cargo",
    "crates",
    "crates-contracts",
    "crates-engine",
    "help",
)

# Topological order from leaves to dependents: capturing a crate runs
# `charon cargo`, which rebuilds that crate as the selected crate; capturing
# dependents afterward ensures dependency rmetas match the final `--extern`
# paths recorded for every dependent crate.
CRATE_CAPTURE_ORDER = (
    "runvil-types",
    "runvil-markdown",
    "runvil-vfs",
    "runvil-plugin",
    "runvil-engine-types",
    "runvil-lua",
    "runvil-prompt",
    "runvil-runtime",
)


def fs_type(path: Path) -> str:
    mounts = Path("/proc/mounts")
    if not mounts.is_file():
        return ""
    resolved = str(path.resolve())
    best_mount = ""
    best_fs = ""
    for line in mounts.read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) < 3:
            continue
        mount = parts[1].encode("latin1").decode("unicode_escape")
        if resolved == mount or resolved.startswith(mount.rstrip("/") + "/"):
            if len(mount) > len(best_mount):
                best_mount = mount
                best_fs = parts[2]
    return best_fs


def cache_root() -> Path:
    return Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache"))


def ensure_tools(repo: Path, env: dict[str, str]) -> tuple[Path, Path]:
    cache = cache_root()
    charon = cache / f"hax/tools/charon/{CHARON_VERSION}/charon"
    aeneas = cache / f"hax/tools/aeneas/{AENEAS_VERSION}/aeneas"
    version = subprocess.check_output(
        ["cargo", "hax", "--version"], cwd=repo, env=env, text=True
    )
    if "version=0.5.1" not in version.splitlines():
        raise ValueError("expected cargo-hax 0.5.1")
    if not (charon.is_file() and aeneas.is_file()):
        subprocess.run(["cargo", "hax", "tools", "install"], cwd=repo, env=env, check=True)
    if not charon.is_file():
        raise FileNotFoundError(f"missing {charon}")
    if not aeneas.is_file():
        raise FileNotFoundError(f"missing {aeneas}")
    return charon, aeneas


def toolchain_env() -> dict[str, str]:
    base = dict(os.environ, RUSTUP_TOOLCHAIN=NIGHTLY)
    rustc = subprocess.check_output(
        ["rustup", "which", "--toolchain", NIGHTLY, "rustc"], env=base, text=True
    ).strip()
    bin_dir = str(Path(rustc).parent)
    base["PATH"] = f"{bin_dir}:{base['PATH']}"
    return base


SYNC_INPUTS = (
    *WORKSPACE_INPUTS,
    "crates-harness",
    "crates-host",
    "crates-plugin-runtime",
    "crates-speech",
    "lean",
)


def sync_to_native_fs(real_repo: Path) -> Path:
    if fs_type(real_repo) not in ("9p", "drvfs"):
        return real_repo
    work_repo = cache_root() / "runvil-lean/worktree"
    work_repo.mkdir(parents=True, exist_ok=True)
    subprocess.run([
        "rsync", "-a", "--delete", "--relative",
        "--exclude=/lean/.lake", "--exclude=/lean/.tools",
        *SYNC_INPUTS,
        f"{work_repo}/",
    ], cwd=real_repo, check=True)
    return work_repo


def hash_tree(paths: list[Path], base: Path) -> str:
    digest = hashlib.sha256()
    for entry in paths:
        if not entry.exists():
            continue
        files = [entry] if entry.is_file() else sorted(p for p in entry.rglob("*") if p.is_file())
        for file in files:
            digest.update(str(file.relative_to(base)).encode("utf-8"))
            digest.update(b"\0")
            # Help extraction checks the exact embedded bytes, including line endings.
            data = file.read_bytes()
            digest.update(data if entry == base / "help" else data.replace(b"\r\n", b"\n"))
            digest.update(b"\0")
    return digest.hexdigest()


def compute_digests(work_repo: Path, adapters: list[Path], mirror: Path) -> dict[str, str]:
    ws_digest = hash_tree([work_repo / name for name in WORKSPACE_INPUTS], work_repo)
    lean_files: dict[str, str] = {}
    for file in sorted(mirror.rglob("*")):
        if file.is_file():
            rel = file.relative_to(mirror).as_posix()
            lean_files[rel] = hashlib.sha256(
                file.read_bytes().replace(b"\r\n", b"\n")
            ).hexdigest()
    lean_tree = hashlib.sha256(
        "\n".join(f"{k}:{v}" for k, v in lean_files.items()).encode("utf-8")
    ).hexdigest()
    self_digest = hashlib.sha256(
        Path(__file__).read_bytes().replace(b"\r\n", b"\n")
    ).hexdigest()
    digests: dict[str, str] = {}
    for adapter in adapters:
        rel = adapter.relative_to(mirror).as_posix()
        combined = hashlib.sha256(
            f"v{CACHE_SCHEMA}:{NIGHTLY}:{CHARON_VERSION}:{AENEAS_VERSION}:"
            f"{self_digest}:{ws_digest}:{lean_tree}:{rel}".encode("utf-8")
        ).hexdigest()
        digests[rel] = combined
    return digests


def capture_crate_rustc(
    work_repo: Path,
    charon: Path,
    env: dict[str, str],
    group: str,
    package: str,
) -> dict[str, object]:
    crate_dir = work_repo / group / package
    ident = package.replace("-", "_")
    build_env = dict(env)
    build_env.setdefault("RAYON_NUM_THREADS", "8")
    with tempfile.TemporaryDirectory() as tmp:
        proc = subprocess.run([
            str(charon), "cargo", "--sysroot", "default", "--preset=aeneas",
            "--dest-file", f"{tmp}/noop.llbc",
            "--rustc-arg=--cfg=hax_compilation", "--rustc-arg=--cfg=hax_backend_lean",
            "--exclude", ident, "--", "--locked", "--lib",
            "-Zhost-config", "-Ztarget-applies-to-host",
            "--config", 'host.rustflags=["--cfg","hax","--cfg","hax_backend_lean","--cfg","anodized_hax"]',
            "-vv",
        ], cwd=crate_dir, env=build_env, text=True, capture_output=True)
        if proc.returncode != 0:
            raise subprocess.CalledProcessError(
                proc.returncode, proc.args, proc.stdout, proc.stderr
            )
    target_line = None
    marker = f"CARGO_PKG_NAME={package} "
    for line in proc.stderr.splitlines():
        if "charon-driver " in line and "Running `" in line and marker in line and "--crate-type lib" in line:
            target_line = line
    if target_line is None:
        raise RuntimeError(f"failed to capture rustc invocation for {package}")
    cmd_str = target_line.split("Running `", 1)[1].rsplit("`", 1)[0]
    tokens = shlex.split(cmd_str)
    crate_env: dict[str, str] = {}
    idx = 0
    while idx < len(tokens) and "=" in tokens[idx] and not tokens[idx].startswith(("/", "-")):
        key, value = tokens[idx].split("=", 1)
        crate_env[key] = value
        idx += 1
    argv = tokens[idx + 2:]
    clean: list[str] = []
    skip = False
    for pos, tok in enumerate(argv):
        if skip:
            skip = False
            continue
        if tok == "--out-dir":
            skip = True
            continue
        if tok.startswith(("--emit=", "--json=", "--error-format=", "--out-dir=")):
            continue
        if tok == "-C" and pos + 1 < len(argv) and argv[pos + 1].startswith(
            ("incremental=", "extra-filename=", "metadata=")
        ):
            skip = True
            continue
        clean.append(tok)
    return {"argv": clean, "env": crate_env, "cwd": str(work_repo)}


_WORKER_CTX: dict[str, object] = {}


def _run_adapter(rel_str: str) -> tuple[str, str, str, str | None]:
    mirror: Path = _WORKER_CTX["mirror"]  # type: ignore[assignment]
    charon: Path = _WORKER_CTX["charon"]  # type: ignore[assignment]
    aeneas: Path = _WORKER_CTX["aeneas"]  # type: ignore[assignment]
    base_env: dict[str, str] = _WORKER_CTX["env"]  # type: ignore[assignment]
    crate_info: dict[str, dict[str, object]] = _WORKER_CTX["crates"]  # type: ignore[assignment]

    adapter = mirror / rel_str
    _, package, *_ = Path(rel_str).parts
    spec = runpy.run_path(str(adapter))
    module = adapter.with_name(spec["MODULE"])
    module_rel = module.relative_to(mirror).as_posix()
    info = crate_info[package]
    env = dict(base_env, **info["env"])  # type: ignore[arg-type]
    env["RAYON_NUM_THREADS"] = "1"
    cwd = str(info["cwd"])
    clean_argv: list[str] = info["argv"]  # type: ignore[assignment]

    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp)
        llbc_dir = out / "llbc"
        llbc_dir.mkdir()
        llbc_file = llbc_dir / (package.replace("-", "_") + ".llbc")
        charon_only = bool(spec.get("CHARON_ONLY"))
        use_aeneas_preset = (not charon_only) or (not spec.get("CHARON_DEFAULTS"))
        extra_starts = HAX_CORE_STARTS if not charon_only else ()
        cmd = [
            str(charon), "rustc", "--sysroot", "default",
            *(["--preset=aeneas"] if use_aeneas_preset else []),
            "--dest-file", str(llbc_file),
            "--rustc-arg=--cfg=hax_compilation",
            "--rustc-arg=--cfg=hax_backend_lean",
            *extra_starts,
            *shlex.split(spec["ARGS"]),
            "--", *clean_argv,
        ]
        rc = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
        if rc.returncode != 0:
            return (rel_str, module_rel, "", f"charon failed for {module_rel}:\n{rc.stderr}")
        if charon_only:
            folder = llbc_dir
        else:
            subdir = package.title().replace("-", "") + "/Extraction"
            ra = subprocess.run([
                str(aeneas), "-backend", "lean", "-core-models-lib",
                "-split-files", "-specs", "hax", "-sequential",
                str(llbc_file), "-dest", str(out), "-subdir", subdir,
            ], cwd=cwd, env=env, text=True, capture_output=True)
            if ra.returncode != 0:
                return (
                    rel_str, module_rel, "",
                    f"aeneas failed for {module_rel}:\n{ra.stdout}\n{ra.stderr}",
                )
            folder = out / subdir
        result = spec["specialize"](folder)

    if "BEGIN" in spec:
        before, rest = module.read_text(encoding="utf-8").split(spec["BEGIN"])
        _, after = rest.split(spec["END"])
        result = before + spec["BEGIN"] + result + spec["END"] + after
    return (rel_str, module_rel, result, None)


def check_generated(path: Path, result: str, write: bool) -> None:
    if write:
        path.write_text(result, encoding="utf-8")
        return
    previous = path.read_text(encoding="utf-8")
    if previous != result:
        print("".join(difflib.unified_diff(
            previous.splitlines(True), result.splitlines(True),
            "checked in", "regenerated",
        )))
        raise SystemExit(f"{path.name} changed. Regenerate with --write and review the proof.")
    print(f"{path.name} matches the Rust extraction.")


def load_cache(cache_file: Path) -> dict[str, str]:
    if not cache_file.is_file():
        return {}
    try:
        data = json.loads(cache_file.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def save_cache(cache_file: Path, entries: dict[str, str]) -> None:
    try:
        cache_file.parent.mkdir(parents=True, exist_ok=True)
        tmp = cache_file.with_suffix(".tmp")
        tmp.write_text(json.dumps(entries, sort_keys=True), encoding="utf-8")
        tmp.replace(cache_file)
    except PermissionError:
        print(f"Skipping extraction cache write ({cache_file}): permission denied")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="refresh generated definitions")
    parser.add_argument("--only", help="run one adapter by name, for example effects")
    parser.add_argument("--no-cache", action="store_true", help="ignore cached extraction verdicts")
    parser.add_argument(
        "-j", "--jobs", type=int, default=min(48, os.cpu_count() or 4),
        help="maximum parallel adapter workers",
    )
    args = parser.parse_args()

    real_repo = ROOT.parent
    real_mirror = ROOT / "Runvil"
    real_adapters = sorted(real_mirror.rglob("extract_*.py"))
    if args.only:
        real_adapters = [p for p in real_adapters if p.stem == "extract_" + args.only]
    if not real_adapters:
        parser.error("no matching extractors")
    for adapter in real_adapters:
        _, _, src, *_ = adapter.relative_to(real_mirror).parts
        if src != "src":
            raise ValueError(f"expected <group>/<crate>/src under {real_mirror}")

    env = toolchain_env()
    work_repo = sync_to_native_fs(real_repo)
    if work_repo != real_repo and "CARGO_TARGET_DIR" not in os.environ:
        env["CARGO_TARGET_DIR"] = str(cache_root() / "runvil-lean/target")
    elif work_repo != real_repo and fs_type(Path(env["CARGO_TARGET_DIR"])) in ("9p", "drvfs"):
        env["CARGO_TARGET_DIR"] = str(cache_root() / "runvil-lean/target")

    work_mirror = work_repo / "lean/Runvil"
    rel_list = [p.relative_to(real_mirror).as_posix() for p in real_adapters]
    work_adapters = [work_mirror / rel for rel in rel_list]

    cache_file = cache_root() / "runvil-lean/extraction-cache.json"
    cached = {} if (args.write or args.no_cache) else load_cache(cache_file)
    digests = compute_digests(work_repo, work_adapters, work_mirror)

    pending_rels: list[str] = []
    for rel in rel_list:
        if cached.get(rel) == digests[rel]:
            spec = runpy.run_path(str(work_mirror / rel))
            print(f"{spec['MODULE']} matches the Rust extraction (cached).")
        else:
            pending_rels.append(rel)

    if not pending_rels:
        return

    charon, aeneas = ensure_tools(work_repo, env)

    needed_crates = sorted({
        (Path(rel).parts[0], Path(rel).parts[1]) for rel in pending_rels
    })
    ordered_crates = sorted(
        needed_crates,
        key=lambda gp: CRATE_CAPTURE_ORDER.index(gp[1])
        if gp[1] in CRATE_CAPTURE_ORDER
        else len(CRATE_CAPTURE_ORDER),
    )
    crate_info: dict[str, dict[str, object]] = {}
    for group, pkg in ordered_crates:
        crate_info[pkg] = capture_crate_rustc(work_repo, charon, env, group, pkg)

    _WORKER_CTX.update({
        "mirror": work_mirror,
        "charon": charon,
        "aeneas": aeneas,
        "env": env,
        "crates": crate_info,
    })

    workers = max(1, min(args.jobs, len(pending_rels)))
    if workers == 1:
        outcomes = [_run_adapter(rel) for rel in pending_rels]
    else:
        ctx = multiprocessing.get_context("fork")
        with concurrent.futures.ProcessPoolExecutor(max_workers=workers, mp_context=ctx) as pool:
            outcomes = list(pool.map(_run_adapter, pending_rels))

    updated_cache = dict(cached)
    for rel_str, module_rel, result, error in outcomes:
        print(f"Extracting {module_rel}")
        if error is not None:
            raise SystemExit(error)
        real_module = real_mirror / module_rel
        check_generated(real_module, result, args.write)
        if not args.write:
            updated_cache[rel_str] = digests[rel_str]

    if args.write:
        refreshed = compute_digests(sync_to_native_fs(real_repo), work_adapters, work_mirror)
        for rel_str in pending_rels:
            updated_cache[rel_str] = refreshed[rel_str]
    save_cache(cache_file, updated_cache)


if __name__ == "__main__":
    main()
