//! Repository checks shared by local development and Speech CI.

use std::env;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail, ensure};

mod cpu;
mod native;
mod tsan;
mod whisper;

const NIGHTLY: &str = "+nightly-2026-09-05";
pub(crate) const USAGE: &str = "\
cargo xtask miri                         Check Rust ownership and shutdown schedules
cargo xtask tsan                         Instrument Rust, whisper.cpp and ggml (Linux x86-64)
cargo xtask speech managed               Exercise managed CPU assets on this host
cargo xtask speech cpu build             Build a local AVX2 / AVX-512 runtime (Linux x86-64)
cargo xtask speech cpu controlled        Replay the CPU omission with and without guidance
cargo xtask speech cpu|cuda smoke|replay|accuracy
                                         Run packaged native tests (Linux x86-64)
cargo xtask doctor [--cuda] [--load]     Check the local speech installation";

pub(crate) fn dispatch(root: &Path, args: &[String]) -> Result<ExitCode> {
    env::set_current_dir(root).with_context(|| format!("entering {}", root.display()))?;
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["doctor", options @ ..] => return doctor(options),
        ["miri"] => miri(),
        ["speech", "managed"] => native::managed(),
        ["speech", "cpu", "build"] => cpu::build(),
        ["speech", "cpu", "controlled"] => native::packaged("cpu", "controlled"),
        [
            "speech",
            backend @ ("cpu" | "cuda"),
            suite @ ("smoke" | "replay" | "accuracy"),
        ] => native::packaged(backend, suite),
        ["tsan"] => tsan::check(),
        _ => bail!("Unknown task or arguments.\n{USAGE}"),
    }?;
    Ok(ExitCode::SUCCESS)
}

// Keep the doctor's tab-separated stdout and distinct usage error exit code.
fn doctor(options: &[&str]) -> Result<ExitCode> {
    let status = Command::new("cargo")
        .args([
            "run",
            "-p",
            "runvil-speech",
            "--locked",
            "--quiet",
            "--features",
            "doctor",
            "--bin",
            "runvil-speech-doctor",
            "--",
        ])
        .args(options)
        .status()
        .context("starting runvil-speech-doctor")?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

fn run(command: &mut Command) -> Result<()> {
    eprintln!("+ {command:?}");
    let status = command
        .status()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(status.success(), "{command:?} failed with {status}");
    Ok(())
}

// Cargo returns success for a filter matching zero tests. Check the harness
// summary too, so a renamed native test cannot silently disable a CI check.
fn exact_test(command: &mut Command, name: &str) -> Result<()> {
    filtered_tests(command.args(["--", "--ignored", "--exact", name, "--nocapture"]))
}

fn filtered_tests(command: &mut Command) -> Result<()> {
    eprintln!("+ {command:?}");
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    ensure!(
        output.status.success(),
        "{command:?} failed with {}",
        output.status
    );
    ensure!(
        stdout.contains("test result: ok.") && !stdout.contains("test result: ok. 0 passed;"),
        "no tests ran for a filter in {command:?}"
    );
    Ok(())
}

fn miri() -> Result<()> {
    run(Command::new("cargo").args([NIGHTLY, "miri", "setup"]))?;
    for (package, filter, seeds) in [
        ("runvil-speech-engine", "miri_", None),
        ("runvil-speech", "miri_", None),
        (
            "runvil-speech",
            "miri_job_admission_racing_shutdown",
            Some("-Zmiri-many-seeds=0..8"),
        ),
    ] {
        let mut tests = Command::new("cargo");
        if let Some(flags) = seeds {
            tests.env("MIRIFLAGS", flags);
        }
        run(tests.args([
            NIGHTLY,
            "miri",
            "test",
            "--locked",
            "-p",
            package,
            "--features",
            "test-fixtures",
            "--lib",
            filter,
        ]))?;
    }
    Ok(())
}
