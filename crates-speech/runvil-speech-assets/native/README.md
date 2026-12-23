# Managed CPU backends

The architecture-specific directories contain the b4938 CPU library and
its MIT license. Production builds embed only the host's library. See
[Linux](linux-x86_64/README.md), [Windows](windows-x86_64/README.md)
and [Apple Silicon](macos-aarch64-metal/README.md) for build details.
Compare the result with [the digest in pins.rs](../src/pins.rs) before use.
Compiler versions and build flags can affect the bytes and numerical results.

## Prepare Windows and Mac sources

Run from the checkout root in a POSIX shell with GNU patch and sha256sum.
Use a fresh build directory. The [source pin](../../../crates/build-xtask/src/speech/whisper.rs)
matches the Linux build.

~~~sh
set -e
native=$PWD/crates/build-xtask/native
mkdir -p target
cd "$(mktemp -d "$PWD/target/cpu.XXXXXXXX")"
curl -fLSs https://codeload.github.com/ggml-org/whisper.cpp/tar.gz/refs/tags/b4938 -o src.tar.gz
echo '6d8d70a014ca2b10f8a6d006b8f423e5f5ef2afcfbe92b57ab4e01107238112a  src.tar.gz' | sha256sum -c -
tar xzf src.tar.gz
cpu=whisper.cpp-b4938/ggml/src/ggml-cpu
cp "$native"/runvil*.h "$cpu/"
patch -d "$cpu" --batch --forward --fuzz=0 -p0 -i "$native/b4938.patch"
cp "$native/check.c" .
cp "$native/runvil-avx512.asm" whisper.cpp-b4938/
~~~

Keep the verified release's other libraries unchanged. Run the
[transcript comparisons](../../../scripts/bench/native.md) when updating.
