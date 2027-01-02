//! Shared fixtures for the product-boundary tests and the Engine guards.

use std::path::{Path, PathBuf};

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("build-xtask lives at <root>/crates-build/build-xtask")
        .to_path_buf()
}

/// Writes a minimal crate manifest into a fake workspace at `<root>/<rel_dir>/`.
pub(crate) fn write_crate_at(root: &Path, rel_dir: &str, package: &str, deps: &str) {
    let dir = rel_dir
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part));
    std::fs::create_dir_all(&dir).expect("the crate directory creates");
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{package}\"\n{deps}"),
    )
    .expect("the manifest writes");
}

/// Writes a minimal crate manifest into `<root>/crates/<dir_name>/`.
pub(crate) fn write_crate(root: &Path, dir_name: &str, package: &str, deps: &str) {
    write_crate_at(root, &format!("crates/{dir_name}"), package, deps);
}

pub(crate) fn write_contract(root: &Path, package: &str, deps: &str) {
    write_crate_at(root, &format!("crates-contracts/{package}"), package, deps);
}

/// Writes a fake workspace root holding each `(path, text)`.
pub(crate) fn tree(files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let root = tempfile::TempDir::new().expect("tempdir");
    for (path, text) in files {
        let file = path
            .split('/')
            .fold(root.path().to_path_buf(), |dir, part| dir.join(part));
        let dir = file.parent().expect("a fixture file has a directory");
        std::fs::create_dir_all(dir).expect("the fixture directory creates");
        std::fs::write(&file, text).expect("the fixture file writes");
    }
    root
}

/// Writes a crate at `<root>/crates/<dir>/` holding each `(path, text)` under
/// its `src/`.
pub(crate) fn write_crate_files(root: &Path, dir: &str, files: &[(&str, &str)]) {
    let krate = dir
        .split('/')
        .fold(root.join("crates"), |path, part| path.join(part));
    let src = krate.join("src");
    std::fs::create_dir_all(&src).expect("the crate source directory creates");
    std::fs::write(
        krate.join("Cargo.toml"),
        format!("[package]\nname = \"{}\"\n", dir.replace('/', "-")),
    )
    .expect("the manifest writes");
    for (path, text) in files {
        std::fs::write(src.join(path), text).expect("the source file writes");
    }
}

/// Asserts `check_fn("lib.rs", text)` returns one violation at `line` for `rule`.
pub(crate) fn assert_line_violation(
    check_fn: fn(&Path, &str) -> Vec<String>,
    rule: &str,
    text: &str,
    line: usize,
) {
    let violations = check_fn(Path::new("lib.rs"), text);
    assert_eq!(violations.len(), 1, "{text}\n{violations:?}");
    assert!(
        violations[0].starts_with(&format!("lib.rs:{line}: {rule}: required ")),
        "{text}\n{violations:?}"
    );
}

/// A fixture root `clippy.toml`: one setting and one `disallowed-methods`
/// entry for the Engine file to repeat.
pub(crate) const ROOT_CLIPPY_TOML: &str = "allow-unwrap-in-tests = true\n\
    disallowed-methods = [\n    \
    { path = \"std::panic::set_hook\", reason = \"use a returned error instead\" },\n\
    ]\n";

/// An Engine `clippy.toml` that repeats [`ROOT_CLIPPY_TOML`] and holds
/// every determinism ban, one entry per line, without the lines that
/// contain `omit`.
pub(crate) fn engine_clippy_toml(omit: Option<&str>) -> String {
    let mut lines = vec![
        "allow-unwrap-in-tests = true".to_owned(),
        "disallowed-methods = [".to_owned(),
        "    { path = \"std::panic::set_hook\", reason = \"use a returned error instead\" },"
            .to_owned(),
    ];
    lines.extend(crate::engine_clippy::DETERMINISM_BANS.iter().map(|path| {
        format!("    {{ path = \"{path}\", reason = \"use the deterministic form instead\" }},")
    }));
    lines.push("]".to_owned());
    lines.retain(|line| omit.is_none_or(|omit| !line.contains(omit)));
    lines.join("\n") + "\n"
}

/// Writes [`ROOT_CLIPPY_TOML`] at `root` and a passing Engine `clippy.toml`
/// at `crates-engine/clippy.toml`.
pub(crate) fn write_engine_clippy_tomls(root: &Path) {
    std::fs::write(root.join("clippy.toml"), ROOT_CLIPPY_TOML)
        .expect("the root clippy.toml writes");
    let dir = root.join(crate::inventory::Family::Engine.dir());
    std::fs::create_dir_all(&dir).expect("the Engine clippy.toml directory creates");
    std::fs::write(dir.join("clippy.toml"), engine_clippy_toml(None))
        .expect("the Engine clippy.toml writes");
}
