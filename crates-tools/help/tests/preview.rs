use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn tree() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../help"))
}

fn invoke(root: &Path, topics: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_runvil-help"))
        .args(topics)
        .env("RUNVIL_HELP_DIR", root)
        .output()
        .unwrap()
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for item in fs::read_dir(from).unwrap() {
        let entry = item.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn same_as_shipped() {
    let plugins = agent_host::PluginOptions {
        no_user: true,
        no_system: true,
        ..Default::default()
    };
    let topics = [
        "index",
        "all",
        "engine",
        "plugins",
        "manual",
        "reference",
        "guide",
        "agent",
        "quickstart",
        "agent/replay",
        "lexical",
        "std",
        "web/fetch",
        "rag/query",
        "reference/var",
        "agent/models",
        "guide/practices",
        "manual/sections",
    ];
    let globals = runvil_harness::engine_global_docs()
        .iter()
        .map(|(id, _)| format!("reference/{id}"));
    for topic in topics.into_iter().map(str::to_owned).chain(globals) {
        let query = [topic.clone()];
        let live = runvil_help::render(tree(), &query).unwrap();
        let shipped = agent_host::render_help(&plugins, &query).unwrap();
        assert!(
            live == shipped,
            "different bytes for {topic} (live {}, shipped {})",
            live.len(),
            shipped.len()
        );
    }
}

#[test]
fn cli_prints_only_recoverable_prose() {
    let err = invoke(tree(), &["reference/var", "manual/sectons"]);
    assert_eq!(err.status.code(), Some(1));
    assert!(err.stdout.is_empty());
    assert_eq!(
        err.stderr,
        b"Unknown help topic `manual/sectons`. Try `manual/sections`.\n"
    );
    let ok = invoke(tree(), &["manual/sections"]);
    assert!(ok.status.success() && ok.stderr.is_empty());
    assert_eq!(
        ok.stdout,
        runvil_help::render(tree(), &["manual/sections".into()])
            .unwrap()
            .as_bytes()
    );
    let tmp = tempfile::tempdir().unwrap();
    for (dir, args) in [
        (tmp.path().join("missing"), vec![]),
        (tree().to_owned(), vec![" "]),
    ] {
        let result = invoke(&dir, &args);
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        assert_eq!(result.stderr, if args.is_empty() {
            "Cannot read `help`. Check the help directory and file permissions.\n"
        } else {
            "Expected a nonempty UTF-8 topic. Run runvil-help with no arguments for the index.\n"
        }.as_bytes());
    }
}

#[test]
fn fresh_files_control_navigation_and_content() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy(tree(), root);
    let query = |topic| {
        let output = invoke(root, &[topic]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let card = root.join("plugins/lexical/index.md");
    let page = "---\nsummary: Candidate routing.\nkeywords: [private-key]\n---\n# Candidate\n";
    fs::write(&card, page).unwrap();
    fs::write(root.join("guide/demo.md"), page).unwrap();
    assert!(query("plugins").contains("Candidate routing."));
    assert!(query("lexical").contains("# Candidate"));
    assert!(query("guide").contains("guide/demo"));
    assert_eq!(query("guide/demo").trim(), "# Candidate");
    assert!(!query("all").contains("private-key"));
    fs::write(&card, "---\nsummary: ''\n---\n# Invalid").unwrap();
    let bad = invoke(root, &[]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());
    assert_eq!(bad.stderr, b"plugins/lexical/index.md: Help topic `plugins/lexical`: Provide a nonempty single-line string for summary.\n");
    fs::write(card, page).unwrap();
    fs::rename(root.join("reference/var.md"), root.join("var.saved")).unwrap();
    let missing = invoke(root, &[]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("reference/var"));
}
