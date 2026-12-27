use super::*;

#[test]
fn local_and_full_checks_use_the_workspace_and_pinned_lean_project() {
    let root = Path::new("workspace");
    for full in [false, true] {
        let mut steps = Vec::new();
        verify(root, full, |cmd| {
            let words = std::iter::once(cmd.get_program()).chain(cmd.get_args());
            let dir = if cmd.get_program() == "lake" {
                root.join("lean")
            } else {
                root.to_owned()
            };
            assert_eq!(cmd.get_current_dir(), Some(dir.as_path()));
            steps.push(
                words
                    .map(|word| word.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            Ok::<(), ()>(())
        })
        .expect("all verification commands succeed");

        assert_eq!(
            steps[0],
            "cargo nextest run --locked --workspace --all-features"
        );
        if full {
            assert!(steps[1].ends_with("bash lean/check-extraction.sh"));
            assert_eq!(
                &steps[2..],
                [
                    "lake build",
                    "lake test",
                    "lake env leanchecker --fresh Runvil"
                ]
            );
        } else {
            assert_eq!(&steps[1..], ["lake build", "lake test"]);
        }
    }
}

#[test]
fn a_failure_at_any_stage_stops_verification() {
    for fail_at in 1..=5 {
        let mut calls = 0;
        let result = verify(Path::new("."), true, |_| {
            calls += 1;
            if calls == fail_at {
                Err("failed check".to_owned())
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err("failed check".to_owned()));
        assert_eq!(calls, fail_at);
    }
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
