//! The `glob` and `type` filters, and the one case where neither applies.

use runvil_plugin_sdk::testing::Files;
use serde_json::json;

use super::{grep, seeded, text_of};

/// The paths of the files in `tree` with a match for `x` under `args`.
fn files(tree: &Files, mut args: serde_json::Value) -> String {
    args["pattern"] = json!("x");
    args["output_mode"] = json!("files_with_matches");
    text_of(grep(tree, &args))
}

#[test]
fn a_glob_without_a_leading_slash_matches_at_any_depth() {
    let tree = seeded(&[("/a.js", "x\n"), ("/d/e/b.js", "x\n"), ("/c.ts", "x\n")]);
    assert_eq!(files(&tree, json!({ "glob": "*.js" })), "/a.js\n/d/e/b.js");
}

#[test]
fn a_glob_with_a_leading_slash_is_a_full_path() {
    let tree = seeded(&[
        ("/src/a.rs", "x\n"),
        ("/src/deep/b.rs", "x\n"),
        ("/other/c.rs", "x\n"),
        ("/src/d.txt", "x\n"),
    ]);
    assert_eq!(
        files(&tree, json!({ "glob": "/src/**/*.rs" })),
        "/src/a.rs\n/src/deep/b.rs"
    );
}

#[test]
fn a_type_keeps_the_files_with_its_extensions() {
    let tree = seeded(&[
        ("/lib.rs", "x\n"),
        ("/main.RS", "x\n"),
        ("/notes.md", "x\n"),
        ("/sub/mod.rs", "x\n"),
    ]);
    assert_eq!(
        files(&tree, json!({ "type": "rust" })),
        "/lib.rs\n/sub/mod.rs"
    );
}

#[test]
fn a_glob_and_a_type_together_keep_only_what_passes_both() {
    let tree = seeded(&[("/a/x.rs", "x\n"), ("/b/x.rs", "x\n"), ("/a/y.txt", "x\n")]);
    assert_eq!(
        files(&tree, json!({ "glob": "/a/**", "type": "rust" })),
        "/a/x.rs"
    );
}

#[test]
fn a_named_single_file_ignores_both_filters() {
    let tree = seeded(&[("/c.ts", "x\n")]);
    let output = files(
        &tree,
        json!({ "path": "/c.ts", "glob": "*.js", "type": "rust" }),
    );
    assert_eq!(output, "/c.ts");
}

#[test]
fn a_file_a_filter_drops_is_neither_searched_nor_a_skip() {
    let tree = seeded(&[("/a.js", "x\n"), ("/b.bin.ts", "x\n")]);
    let output =
        grep(&tree, &json!({ "pattern": "zzz", "glob": "*.js" })).expect("the search succeeds");
    assert!(
        output
            .text()
            .starts_with("No matches found. Searched 1 file."),
        "{}",
        output.text()
    );
    assert!(!output.text().contains("Skipped"), "{}", output.text());
}

#[test]
fn filters_accept_alternatives_classes_and_question_marks() {
    let tree = seeded(&[("/a.ts", "x\n")]);
    for glob in ["*.{ts,tsx}", "*.[jt]s", "*.t?"] {
        let output = grep(&tree, &json!({"pattern":"x","glob":glob})).expect("valid filter");
        assert!(
            output.text().starts_with("/a.ts"),
            "{glob}: {}",
            output.text()
        );
    }
    let empty = grep(&tree, &json!({"pattern":"x","glob":"*.{rs,toml}"})).expect("valid filter");
    assert!(empty.text().contains("literal punctuation"));
}

#[test]
fn a_result_with_matches_carries_no_hint() {
    let tree = seeded(&[("/a.ts", "x\n")]);
    let output = text_of(grep(&tree, &json!({ "pattern": "x", "glob": "*.ts" })));
    assert_eq!(output, "/a.ts\n  1:x");
}
