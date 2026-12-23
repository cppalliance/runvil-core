//! Linux ThreadSanitizer checks with a single runtime supplied by rustc.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use super::native::{self, Fixtures};
use super::{NIGHTLY, exact_test, filtered_tests, run, whisper};

pub(super) fn check() -> Result<()> {
    let fixtures = Fixtures::new()?;
    let lib = build_native(&fixtures)?;
    run(test_command().args([
        "-p",
        "runvil-speech-engine",
        "--features",
        "test-fixtures",
        "--lib",
        "--test",
        "startup_cleanup",
    ]))?;

    filtered_tests(test_command().args([
        "-p",
        "runvil-speech",
        "--lib",
        "--test",
        "it",
        "--",
        "admission::tests::",
        "initial_load::",
    ]))?;

    // A fresh process for each test keeps ggml's process-global C++
    // terminate handler from outliving a dlclose and subsequent reload.
    for name in [native::PROBES, native::STARTUP] {
        let mut test = test_command();
        test.args(["-p", "runvil-speech-whisper-ffi", "--lib"]);
        native::set_library(&mut test, &lib)?;
        if name == native::STARTUP {
            test.envs(fixtures.smoke()?);
        }
        exact_test(&mut test, name)?;
    }
    Ok(())
}

fn test_command() -> Command {
    let mut cargo = Command::new("cargo");
    cargo
        .args([
            NIGHTLY,
            "test",
            "--locked",
            "-Zbuild-std",
            "--target",
            "x86_64-unknown-linux-gnu",
        ])
        .env("CARGO_TARGET_DIR", "target/tsan/rust")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        // dlopen resolves the instrumented libraries' hooks in the test executable.
        .env(
            "RUSTFLAGS",
            "-Zsanitizer=thread -C link-arg=-Wl,--export-dynamic",
        )
        .env("TSAN_OPTIONS", "halt_on_error=1:exitcode=66");
    cargo
}

fn build_native(fixtures: &Fixtures) -> Result<PathBuf> {
    let src = whisper::unpack(fixtures)?;
    // b4938 forwards WHISPER_SANITIZE_THREAD to ggml, but whisper.cpp itself
    // needs the compile flags too. Leave the runtime out of the shared objects.
    let flags = "-O1 -g -DNDEBUG -fsanitize=thread -fno-omit-frame-pointer";
    let lib = whisper::build(
        &src,
        &[
            "-DCMAKE_C_COMPILER=clang",
            "-DCMAKE_CXX_COMPILER=clang++",
            "-DCMAKE_BUILD_TYPE=RelWithDebInfo",
            "-DGGML_OPENMP=OFF",
            &format!("-DCMAKE_C_FLAGS_RELWITHDEBINFO={flags}"),
            &format!("-DCMAKE_CXX_FLAGS_RELWITHDEBINFO={flags}"),
        ],
    )?;
    for name in ["whisper", "ggml", "ggml-base", "ggml-cpu"] {
        verify_instrumented(&lib.join(format!("lib{name}.so")))?;
    }
    Ok(lib)
}

fn verify_instrumented(library: &Path) -> Result<()> {
    let output = Command::new("nm")
        .args(["-D", "--undefined-only"])
        .arg(library)
        .output()
        .context("checking ThreadSanitizer instrumentation with nm")?;
    let imports = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success()
            && imports.contains("__tsan_read")
            && imports.contains("__tsan_write"),
        "{} lacks ThreadSanitizer memory access hooks: {}",
        library.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!("Verified ThreadSanitizer hooks in {}", library.display());
    Ok(())
}
