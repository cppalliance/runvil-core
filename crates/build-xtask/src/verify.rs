//! Run workspace tests and check the Lean project from its pinned toolchain directory.

use std::path::Path;
use std::process::{Command, ExitCode};

const HELP: &str = "usage: cargo xtask verify [--full]
  Run workspace tests, build Lean proofs and test shared traces.
  --full  Also compare Rust extractions (Linux x86-64 or WSL) and replay proofs in a fresh kernel.";

pub(super) fn run(root: &Path, args: &[String]) -> ExitCode {
    let full = match args {
        [] => false,
        [flag] if flag == "--full" => true,
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match verify(root, full, execute) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("verify failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn verify(
    root: &Path,
    full: bool,
    mut run: impl FnMut(&mut Command) -> Result<(), String>,
) -> Result<(), String> {
    let lean = root.join("lean");
    run(Command::new("cargo").current_dir(root).args([
        "nextest",
        "run",
        "--locked",
        "--workspace",
        "--all-features",
    ]))?;
    if full {
        run(extraction().current_dir(root))?;
    }
    run(Command::new("lake").current_dir(&lean).arg("build"))?;
    run(Command::new("lake").current_dir(&lean).arg("test"))?;
    if full {
        run(Command::new("lake").current_dir(&lean).args([
            "env",
            "leanchecker",
            "--fresh",
            "Runvil",
        ]))?;
    }
    Ok(())
}

fn extraction() -> Command {
    if cfg!(windows) {
        // Load rustup from the default distribution's login profile and keep
        // Linux artifacts separate from the native Windows Cargo target.
        let mut cmd = Command::new("wsl.exe");
        cmd.args([
            "--exec", "bash", "-lc",
            r#"CARGO_TARGET_DIR="$HOME/.cache/runvil-lean/target" exec bash lean/check-extraction.sh"#,
        ]);
        cmd
    } else {
        let mut cmd = Command::new("bash");
        cmd.arg("lean/check-extraction.sh");
        cmd
    }
}

fn execute(cmd: &mut Command) -> Result<(), String> {
    eprintln!("verify: {cmd:?}");
    let status = cmd.status().map_err(|error| format!("{cmd:?}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{cmd:?}: {status}"))
    }
}

#[cfg(test)]
#[path = "verify-tests.rs"]
mod tests;
