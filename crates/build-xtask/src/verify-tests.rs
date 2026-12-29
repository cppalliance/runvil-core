use super::*;

#[test]
fn verify_runs_workspace_tests() {
    let root = Path::new("workspace");
    let cmd = workspace_tests(root);
    assert_eq!(cmd.get_current_dir(), Some(root));
    assert_eq!(cmd.get_program(), "cargo");
    assert!(cmd.get_args().eq([
        "nextest",
        "run",
        "--locked",
        "--workspace",
        "--all-features"
    ]));
}

#[test]
fn full_verification_is_paused() {
    assert_eq!(
        run(Path::new("."), &["--full".to_owned()]),
        ExitCode::from(2)
    );
}

#[test]
fn verification_rejects_unknown_flags_instead_of_running_fewer_checks() {
    assert_eq!(
        run(Path::new("."), &["--ful".to_owned()]),
        ExitCode::from(2)
    );
}

#[test]
fn spawn_error_preserves_io_source_and_formats_command() {
    let error = VerifyError::Spawn {
        command: "\"lake\" \"build\"".to_owned(),
        source: io::Error::new(io::ErrorKind::NotFound, "missing binary"),
    };
    assert_eq!(error.to_string(), "\"lake\" \"build\": missing binary");
    assert_eq!(
        error.source().map(ToString::to_string).as_deref(),
        Some("missing binary")
    );
}
