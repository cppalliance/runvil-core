#!/usr/bin/env python3
"""Cross-build b4938's macOS arm64 CPU library with Zig 0.14.1 and LLVM."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess


def build(src, original, out):
    src = src.resolve()
    original = original.resolve()
    out.mkdir(parents=True, exist_ok=True)
    out = out.resolve()
    base = src / "ggml"
    cpu = base / "src/ggml-cpu"
    defs = ["GGML_BACKEND_BUILD", "GGML_BACKEND_SHARED", "GGML_SHARED",
            "GGML_USE_CPU_REPACK", "GGML_SCHED_MAX_COPIES=4", "GGML_USE_ACCELERATE",
            "ACCELERATE_NEW_LAPACK", "ACCELERATE_LAPACK_ILP64"]
    includes = [base / "include", base / "src", cpu, Path(__file__).resolve().parent / "macos"]
    flags = ["-target", "aarch64-macos.11.0", "-mcpu=apple_m1", "-O3", "-g0", "-DNDEBUG",
             "-fPIC", "-fno-fast-math", "-ffp-contract=on", f"-ffile-prefix-map={src}=whisper.cpp",
             *["-D"+d for d in defs], *["-I"+str(p) for p in includes]]
    sources = ["ggml-cpu.c", "ggml-cpu.cpp", "repack.cpp", "hbm.cpp", "quants.c",
               "traits.cpp", "amx/amx.cpp", "amx/mmq.cpp", "binary-ops.cpp", "unary-ops.cpp",
               "vec.cpp", "ops.cpp", "arch/arm/quants.c", "arch/arm/repack.cpp"]

    def compile_unit(name):
        obj = out / (name.replace("/", "-") + ".o")
        language = ["cc", "-std=gnu11"] if name.endswith(".c") else ["c++", "-std=c++17", "-fno-sized-deallocation"]
        subprocess.run(["zig", *language, *flags, "-c", cpu / name, "-o", obj], check=True)
        return obj

    with ThreadPoolExecutor(4) as pool:
        objects = list(pool.map(compile_unit, sources))

    imports = subprocess.check_output(["llvm-nm-18", "-um", original / "libggml-cpu.0.dylib"],
                                      text=True).splitlines()
    libraries = [original / "libggml-base.0.dylib"]
    for lib, path in [("libSystem", "/usr/lib/libSystem.B.dylib"),
                      ("libc++", "/usr/lib/libc++.1.dylib"),
                      ("Accelerate", "/System/Library/Frameworks/Accelerate.framework/Versions/A/Accelerate")]:
        symbols = [line.split()[-3] for line in imports if line.endswith(f"(from {lib})")]
        if not symbols:
            raise ValueError(f"no imports for {lib} in release")
        tbd = out / (lib + ".tbd")
        tbd.write_text(f"""--- !tapi-tbd
tbd-version: 4
targets: [ arm64-macos ]
install-name: '{path}'
exports:
  - targets: [ arm64-macos ]
    symbols: [ {", ".join(symbols)} ]
...
""")
        libraries.append(tbd)
    subprocess.run(["ld64.lld", "-arch", "arm64", "-dylib", "-platform_version", "macos",
                    "11.0", "11.0", "-install_name", "@rpath/libggml-cpu.0.dylib",
                    "-current_version", "0.20.2", "-rpath", "@loader_path", "-adhoc_codesign",
                    "-o", out / "libggml-cpu.0.dylib", *objects, *libraries], check=True)

    def exports(directory):
        return set(subprocess.check_output(
            ["llvm-nm-18", "-gUj", directory / "libggml-cpu.0.dylib"], text=True
        ).splitlines())

    changed = exports(original) ^ exports(out)
    if changed:
        raise ValueError(f"CPU library exports differ from release: {sorted(changed)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("src", type=Path, help="patched source root")
    parser.add_argument("original", type=Path, help="directory of verified release dylibs")
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    build(args.src, args.original, args.out)
