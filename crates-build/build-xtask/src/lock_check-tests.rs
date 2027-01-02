use std::fmt::Write as _;
use std::fs;

use super::{lock_check_violations, semver_series};

fn lock_entry(name: &str, version: &str, source: Option<&str>) -> String {
    let mut block = format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n");
    if let Some(src) = source {
        writeln!(block, "source = \"{src}\"").expect("write source");
    }
    block.push('\n');
    block
}

#[test]
fn semver_series_groups_compatible_versions() {
    assert_eq!(semver_series("1.54.1"), "1");
    assert_eq!(semver_series("1.55.0+spec-1.1.0"), "1");
    assert_eq!(semver_series("2.0.0-alpha.1"), "2");
    assert_eq!(semver_series("0.13.4"), "0.13");
    assert_eq!(semver_series("0.13.6"), "0.13");
    assert_eq!(semver_series("0.12.2"), "0.12");
}

#[test]
fn reports_drift_within_series_and_ignores_cross_series_and_path_crates() {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let root = temp.path();
    let ws_a = root.join("ws-a");
    let ws_b = root.join("ws-b");
    fs::create_dir_all(&ws_a).expect("create ws-a");
    fs::create_dir_all(&ws_b).expect("create ws-b");

    let crates_io = Some("registry+https://github.com/rust-lang/crates.io-index");
    let lock_a = [
        lock_entry("serde", "1.0.230", crates_io),
        lock_entry("tokio", "1.54.1", crates_io),
        lock_entry("pulldown-cmark", "0.12.2", crates_io),
        lock_entry("local-pkg", "0.1.0", None),
    ]
    .concat();
    let lock_b = [
        lock_entry("serde", "1.0.230", crates_io),
        lock_entry("tokio", "1.55.1", crates_io),
        lock_entry("pulldown-cmark", "0.13.6", crates_io),
        lock_entry("local-pkg", "0.2.0", None),
    ]
    .concat();

    fs::write(ws_a.join("Cargo.lock"), &lock_a).expect("write ws-a lock");
    fs::write(ws_b.join("Cargo.lock"), &lock_b).expect("write ws-b lock");

    let violations = lock_check_violations(root);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("tokio [1]"), "{violations:?}");
    assert!(violations[0].contains("1.54.1"), "{violations:?}");
    assert!(violations[0].contains("1.55.1"), "{violations:?}");

    // Align tokio and verify clean pass.
    let aligned_a = lock_a.replace("1.54.1", "1.55.1");
    fs::write(ws_a.join("Cargo.lock"), aligned_a).expect("rewrite ws-a lock");
    assert!(lock_check_violations(root).is_empty());
}
