//! Run Rust workspace tests.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};

const HELP: &str = "usage: cargo xtask verify
  Run Rust workspace tests. Lean verification is paused.";

#[derive(Debug)]
enum VerifyError {
    Spawn { command: String, source: io::Error },
    Failed { command: String, status: ExitStatus },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { command, source } => write!(f, "{command}: {source}"),
            Self::Failed { command, status } => write!(f, "{command}: {status}"),
        }
    }
}

impl Error for VerifyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Spawn { source, .. } => Some(source),
            Self::Failed { .. } => None,
        }
    }
}

pub(super) fn run(root: &Path, args: &[String]) -> ExitCode {
    match args {
        [] => {}
        [flag] if flag == "--full" => {
            eprintln!("Lean verification is paused. Run cargo xtask verify for Rust tests.");
            return ExitCode::from(2);
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{HELP}");
            return ExitCode::from(2);
        }
    };
    match execute(&mut workspace_tests(root)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("verify failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn workspace_tests(root: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root).args([
        "nextest",
        "run",
        "--locked",
        "--workspace",
        "--all-features",
    ]);
    cmd
}

fn execute(cmd: &mut Command) -> Result<(), VerifyError> {
    eprintln!("verify: {cmd:?}");
    let status = cmd.status().map_err(|source| VerifyError::Spawn {
        command: format!("{cmd:?}"),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(VerifyError::Failed {
            command: format!("{cmd:?}"),
            status,
        })
    }
}

#[cfg(test)]
#[path = "verify-tests.rs"]
mod tests;
