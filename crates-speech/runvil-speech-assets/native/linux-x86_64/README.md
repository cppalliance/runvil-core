# Managed Linux x86-64 CPU backend

`libggml-cpu.so.0` is the unstripped CPU library built from whisper.cpp
b4938 with [Runvil's FP16 kernels](../../../../crates/build-xtask/native/runvil.h).
See the accompanying [upstream license](LICENSE). This file is embedded
only in Linux x86-64 builds. Installation verifies the original release
archive and writes this backend under its three loader names. The two
SHA-256 pins together identify an installation. CUDA retains its own CPU
backend from the CUDA archive.

## Reproduce the binary

From the repository root on Linux x86-64, use a clean environment without
compiler or linker overrides. The build uses the [verified source
archive](../../../../crates/build-xtask/src/speech/whisper.rs), applies the [patch](../../../../crates/build-xtask/native/b4938.patch)
with zero fuzz, builds with an AVX2 baseline and runs the [matrix
check](../../../../crates/build-xtask/native/check.c) with AVX-512 disabled and with
automatic detection. An AVX-512F machine exercises both paths.

```sh
library=$(cargo xtask speech cpu build) || exit 1
built=$(dirname "$library")/libggml-cpu.so.0
cmp "$built" crates-speech/runvil-speech-assets/native/linux-x86_64/libggml-cpu.so.0
sha256sum "$built"
readelf -d "$built"
readelf --version-info "$built"
```

Two independent builds produced the same bytes on Ubuntu 24.04 with GCC
and G++ 13.3.0-6ubuntu2~24.04.2, binutils 2.42-4ubuntu2.12, libc6-dev
2.39-0ubuntu8.13, CMake 3.28.3 and Ninja 1.11.1. Other toolchains can
produce different bytes. The binary uses an origin-relative library
search path and requires glibc through 2.34, as does the released CPU
backend.

When updating, compare the dependencies and required symbol versions
with the published runtime. Keep this file, its license and the digest in
[pins.rs](../../src/pins.rs) together. Repeat the [Linux kernel comparisons](../../../../scripts/bench/native.md#linux-x86-64-register-use)
on both dispatch paths before shipping.
