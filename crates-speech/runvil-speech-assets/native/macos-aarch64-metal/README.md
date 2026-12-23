# Apple Silicon

Use the [patched source](../README.md). Built on x86-64 Linux with Zig
0.14.1, LLVM tools 18 and ld64.lld from Rust's gcc-ld directory. The
cross build uses Zig's Darwin headers and libc++, the b4938 ggml-base
dylib and link stubs limited to the original system imports. The
[Accelerate declarations](../../../../crates/build-xtask/native/macos/Accelerate/Accelerate.h)
cover the vDSP calls in b4938. The Metal and BLAS libraries stay intact.

~~~sh
export PATH="$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld:$PATH"
curl -fLSs https://github.com/cppalliance/runvil-gateway/releases/download/whisper-lib-b4938/whisper-b4938-macos-aarch64-metal.zip -o mac.zip
echo '3afe9e7b5754af9bb0231e6b817f2a3dc164e8d72f7e5dab11aaab529cd0e37f  mac.zip' | sha256sum -c -
unzip -q mac.zip -d original
python3 "$native/apple.py" whisper.cpp-b4938 original build
sha256sum build/libggml-cpu.0.dylib
llvm-objdump-18 --macho --dylibs-used build/libggml-cpu.0.dylib
~~~

The NEON path uses baseline Apple Silicon FP16 instructions. Compare the
tile with the original, self-contained ggml_vec_dot_f16 function using
QEMU user mode. These offsets are specific to the verified release above.
The check covers the multiple-of-32 widths accepted by the tile, including
padded strides and unaligned inputs. Native transcription must also pass
on an arm64 Mac.

~~~sh
echo '2981db6f8dbf540b7af45c3fa8f7c1a62927e449d21b793b7c31f1f3aaa4ba1b  original/libggml-cpu.0.dylib' | sha256sum -c -
echo '15fc47841d12c5bb830438156b7f069b6ffa165fc9118b084282df4f1ee5d2cd  build/libggml-cpu.0.dylib' | sha256sum -c -
zig cc -target aarch64-linux-musl -mcpu=apple_m1 -O3 -ffp-contract=on -static -DCHECK_MACHO "$native/check-neon.c" "$native/check-apple.S" -o check
qemu-aarch64-static -cpu max ./check
~~~

The [assembly wrapper](../../../../crates/build-xtask/native/check-apple.S) sets up
registers for the inlined tile and runs the relevant instructions directly
from both Mach-O files. Recheck all offsets after any rebuild. To test a
new header before packaging, omit -DCHECK_MACHO. The C harness then
compiles the tile from source alongside the reference function.
