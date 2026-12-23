# Windows x86-64

Use the [patched source, runvil-avx512.asm and check.c](../README.md)
in a short path without spaces. Built with VS 2022 Community, MSVC and
MASM 14.44.35207, CMake 3.31.6 and the release's AVX2 baseline. In an
x64 Developer PowerShell from the directory containing whisper.cpp-b4938,
add the assembly object once to the fresh source tree, then build and test.

~~~powershell
Add-Content -Encoding ASCII "whisper.cpp-b4938\CMakeLists.txt" @'

enable_language(ASM_MASM)
add_library(runvil-avx512 OBJECT runvil-avx512.asm)
target_sources(ggml-cpu PRIVATE $<TARGET_OBJECTS:runvil-avx512>)
'@
$env:CL="/experimental:deterministic /pathmap:$PWD\whisper.cpp-b4938=whisper.cpp"
$env:LINK="/Brepro"
cmake -S whisper.cpp-b4938 -B build -G "Visual Studio 17 2022" -A x64 -DBUILD_SHARED_LIBS=ON -DGGML_NATIVE=OFF -DGGML_OPENMP=OFF -DWHISPER_BUILD_EXAMPLES=OFF -DWHISPER_BUILD_TESTS=OFF -DWHISPER_BUILD_SERVER=OFF
cmake --build build --clean-first --config Release --target ggml-cpu --parallel 4
Get-FileHash build\bin\Release\ggml-cpu.dll
cl /nologo /O2 /MD /std:c11 /Iwhisper.cpp-b4938\ggml\include check.c build\ggml\src\Release\ggml-cpu.lib build\ggml\src\Release\ggml-base.lib /Fe:build\bin\Release\check.exe
foreach ($cap in "1","0") {
    $env:RUNVIL_WHISPER_DISABLE_AVX512=$cap
    .\build\bin\Release\check.exe
    if ($LASTEXITCODE) { throw "matrix mismatch" }
}
~~~

The DLL checks CPUID and OS support for saving XMM, YMM, opmask and
ZMM registers before entering the AVX-512F function. Leave the global
compiler target at AVX2 so the dispatcher and other kernels run on the
same machines as the release.

Use a clean build when changing runvil.h. In a Windows temporary
directory MSBuild can reuse a stale object after a header change.
Check the DLL hash against pins.rs.

## AVX-512F verification

The [MASM kernel](../../../../crates/build-xtask/native/runvil-avx512.asm) uses only
volatile registers in the Windows x64 ABI. No AVX-512 compiler flags are
needed. Inspect the object with the following command.

~~~powershell
dumpbin /disasm build\runvil-avx512.dir\Release\runvil-avx512.obj
~~~

The loop contains twelve FP16 conversions and sixteen register-only FMAs.
Only three instructions read the stack, all for incoming arguments.
There are no vector spills or function calls. Run the matrix check on
an AVX-512F host with normal dispatch to exercise this path. See the
[AVX-512 results](../../../../scripts/bench/native.md#windows-avx-512-investigation).

## AVX2 verification

Compare the generated inner loop with the
[AVX2 measurements](../../../../scripts/bench/native.md#windows-avx2-investigation).
With MSVC 14.44 there are six vcvtph2ps loads and eight register-only
vfmadd231ps instructions per step. The partial sums are stored after the
loop exits.

To isolate matrix execution from worker scheduling, copy check.exe beside
each CPU DLL and its matching ggml-base.dll. Run in separate processes
with RUNVIL_WHISPER_DISABLE_AVX512 set to 1 for AVX2 or 0 for automatic
dispatch.

~~~powershell
$env:RUNVIL_WHISPER_DISABLE_AVX512="1"
.\build\bin\Release\check.exe --bench
~~~

Each row gives elapsed nanoseconds per output on one thread. The probe
checks every resulting float against the unmodified b4938 dot product
outside the timed section and exits with a nonzero status on mismatch.
