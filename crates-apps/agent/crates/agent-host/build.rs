//! Stamp the shared host once so the CLI and daemon report the same UTC minute
//! and optional release commit.
//!
//! ## Invariants
//! - A cached build keeps its original timestamp. No Git checkout is required.

fn main() {
    for path in ["..", "../../Cargo.toml", "../../Cargo.lock", "../../docs"] {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-env-changed=RUNVIL_BUILD_COMMIT");

    let version = env!("CARGO_PKG_VERSION");
    let now = time::OffsetDateTime::now_utc();
    let built_at = format!("{} {:02}:{:02} UTC", now.date(), now.hour(), now.minute());
    let commit = read_build_commit();
    let display = format_display_version(version, &built_at, commit.as_deref());

    println!("cargo:rustc-env=RUNVIL_BUILT_AT={built_at}");
    println!(
        "cargo:rustc-env=RUNVIL_EMBEDDED_COMMIT={}",
        commit.as_deref().unwrap_or("")
    );
    println!("cargo:rustc-env=RUNVIL_DISPLAY_VERSION={display}");
}

fn read_build_commit() -> Option<String> {
    match std::env::var("RUNVIL_BUILD_COMMIT") {
        Ok(raw) => parse_build_commit(&raw).map(str::to_owned),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(value)) => {
            panic!(
                "invalid RUNVIL_BUILD_COMMIT (must be UTF-8): {}",
                value.display()
            );
        }
    }
}

fn parse_build_commit(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    assert!(
        trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')),
        "invalid RUNVIL_BUILD_COMMIT: {trimmed:?}"
    );
    Some(trimmed)
}

fn format_display_version(version: &str, built_at: &str, commit: Option<&str>) -> String {
    match commit {
        Some(commit) => format!("{version} ({commit}, {built_at})"),
        None => format!("{version} ({built_at})"),
    }
}
