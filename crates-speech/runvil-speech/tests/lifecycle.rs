//! Check both service lifecycle restrictions from a consumer crate.

use std::fs;
use std::process::Command;

#[test]
fn cannot_open_sessions_before_load_or_after_shutdown() {
    let consumer = tempfile::tempdir().expect("temporary consumer directory");
    let root = consumer.path();
    let speech = env!("CARGO_MANIFEST_DIR").replace('\\', "/");
    // Offline CI may have cached only the versions in the workspace lockfile.
    fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .expect("seed consumer dependencies from the workspace");
    fs::create_dir(root.join("src")).expect("consumer source directory");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "speech-lifecycle-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
runvil-speech = {{ path = {speech:?} }}
"#
        ),
    )
    .expect("write consumer manifest");
    fs::write(
        root.join("src/lib.rs"),
        r"use runvil_speech::{Ready, SpeechService};

fn before_load() {
    let _session = SpeechService::new().open_session();
}

fn after_shutdown(service: SpeechService<Ready>) {
    service.shutdown();
    let _session = service.open_session();
}
",
    )
    .expect("write consumer source");

    let output = Command::new(env!("CARGO"))
        .args(["check", "--offline", "--quiet"])
        .current_dir(root)
        .output()
        .expect("check consumer");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "invalid consumer compiled");
    assert!(
        stderr.contains("no method named `open_session`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("borrow of moved value: `service`"),
        "{stderr}"
    );
}
