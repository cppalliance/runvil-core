//! Exercise the doctor's pipe format without real assets, FFmpeg or a network.

#![cfg(not(miri))]

use std::process::Command;

fn doctor() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_runvil-speech-doctor"));
    cmd.env("PATH", "");
    cmd
}

#[test]
fn missing_cache_reports_all_models_without_creating_files() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = dir.path().join("empty cache");
    let output = doctor()
        .env("RUNVIL_SPEECH_CACHE", &cache)
        .arg("--load")
        .output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    assert!(!cache.exists());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut checks = std::collections::HashMap::new();
    for line in stdout.lines() {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 3, "{line:?}");
        assert!(matches!(fields[0], "ok" | "info" | "warn" | "fail"));
        assert!(!fields[2].is_empty());
        assert!(checks.insert(fields[1], fields[0]).is_none());
    }
    assert_eq!(checks["cache"], "info");
    assert_eq!(checks["ffmpeg"], "warn");
    for key in ["interim", "final", "vad"] {
        assert_eq!(checks[key], "fail");
    }
    if checks["target"] == "ok" {
        assert_eq!(checks["runtime"], "fail");
    }
    assert!(!checks.contains_key("session"));
    Ok(())
}

#[test]
fn help_and_invalid_options_use_separate_streams() -> std::io::Result<()> {
    let help = doctor().arg("--help").output()?;
    assert!(help.status.success());
    assert!(help.stderr.is_empty());
    assert!(String::from_utf8_lossy(&help.stdout).contains("--load"));

    let bad = doctor().arg("--unknown").output()?;
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("--unknown"));
    Ok(())
}

#[test]
fn empty_override_does_not_fall_back_to_a_different_cache() -> std::io::Result<()> {
    let output = doctor().env("RUNVIL_SPEECH_CACHE", "").output()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("fail\tcache\t"));
    Ok(())
}

#[test]
fn invalid_cache_reports_the_folder_once() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = dir.path().join("file");
    std::fs::write(&cache, b"leave me alone")?;
    let output = doctor().env("RUNVIL_SPEECH_CACHE", &cache).output()?;
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("fail\tfolder\t"));
    assert!(!stdout.contains("\tinterim\t"));
    assert!(stdout.contains("RUNVIL_SPEECH_CACHE"));
    assert_eq!(std::fs::read(cache)?, b"leave me alone");
    Ok(())
}

#[cfg(unix)]
#[test]
fn paths_cannot_inject_records_or_terminal_commands() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let cache = dir.path().join("a\tb\nfail\r\\c\x1b[31m");
    let output = doctor().env("RUNVIL_SPEECH_CACHE", cache).output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r"a\tb\nfail\r\\c\u{1b}[31m"));
    assert!(stdout.lines().all(|line| line.split('\t').count() == 3));
    assert!(!stdout.contains('\x1b'));
    Ok(())
}
