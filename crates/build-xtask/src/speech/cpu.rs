//! Build a local CPU runtime without modifying the managed runtime cache.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

use super::{native::Fixtures, run, whisper};

pub(super) fn build() -> Result<()> {
    let fixtures = Fixtures::new()?;
    runvil_speech_assets::Runtime::for_host()?;
    let src = whisper::unpack(&fixtures)?;
    let cpu = src.join("ggml/src/ggml-cpu");
    let files = Path::new(env!("CARGO_MANIFEST_DIR")).join("native");
    fs::copy(files.join("runvil.h"), cpu.join("runvil.h"))
        .context("copying the CPU kernel header")?;
    run(Command::new("patch")
        .current_dir(&cpu)
        .args(["--batch", "--forward", "--silent", "--fuzz=0", "-p0", "-i"])
        .arg(files.join("b4938.patch")))?;

    // Only the tile uses AVX-512. Compiling all of ggml for the host changes
    // reduction order in other kernels and invalidates the AVX2 reference.
    // Stable paths in ggml assertions make builds independent of the checkout.
    let remap = format!("-ffile-prefix-map={}=whisper.cpp", src.display());
    let bin = whisper::build(
        &src,
        &[
            "-DCMAKE_BUILD_TYPE=Release",
            "-DCMAKE_C_COMPILER=gcc",
            "-DCMAKE_CXX_COMPILER=g++",
            // Keep glibc's C headers from inlining atoi into a call to
            // __isoc23_strtol (glibc 2.38). The package targets 2.34.
            &format!("-DCMAKE_C_FLAGS={remap} -D__NO_INLINE__"),
            &format!("-DCMAKE_CXX_FLAGS={remap}"),
            "-DGGML_OPENMP=ON",
            "-DGGML_LLAMAFILE=OFF",
            "-DGGML_AVX=ON",
            "-DGGML_AVX2=ON",
            "-DGGML_FMA=ON",
            "-DGGML_F16C=ON",
        ],
    )?;

    // Move the complete set of SONAMEs and relative symlinks together.
    let output = tempfile::Builder::new()
        .prefix("whisper-cpu-")
        .tempdir_in(
            std::env::current_dir()
                .context("locating the workspace")?
                .join("target"),
        )
        .context("creating the local CPU runtime directory")?;
    let lib = output.path().join("lib");
    fs::rename(bin, &lib).with_context(|| format!("moving libraries to {}", lib.display()))?;
    fs::copy(src.join("LICENSE"), output.path().join("LICENSE"))
        .context("copying the whisper.cpp license")?;
    let check = fixtures.work().join("check");
    run(Command::new("gcc")
        .arg("-O2")
        .arg("-I")
        .arg(src.join("ggml/include"))
        .arg(files.join("check.c"))
        .arg("-L")
        .arg(&lib)
        .args(["-lggml-cpu", "-lggml-base", "-o"])
        .arg(&check))?;
    for disable in ["1", "0"] {
        run(Command::new(&check)
            .env("LD_LIBRARY_PATH", &lib)
            .env("RUNVIL_WHISPER_DISABLE_AVX512", disable))?;
    }
    println!("{}", output.keep().join("lib/libwhisper.so").display());
    Ok(())
}
