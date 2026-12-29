//! Optional review and progress through the SDK's test Host.

use std::sync::mpsc;

use plugin_std::Std;
use runvil_plugin_sdk::testing::{self, Decision, Files};
use runvil_plugin_sdk::{Caller, FileError, FileErrorKind, PermissionRequest, ToolErrorKind};
use serde_json::json;

use crate::tools::PACK;

#[test]
fn review_precedes_every_file_operation_and_allows_one_attempt() {
    let loaded = testing::load::<Std>().expect("load");
    let pack = loaded
        .new_pack(PACK)
        .expect("pack")
        .with_files(Files::new().file("/src/main.rs", "TODO.\n"));
    let scope = "List paths recursively except .git";
    for (tool, args, expected) in [
        (
            "read",
            json!({"path":"/src/main.rs","offset":0,"limit":1}),
            PermissionRequest::new("files.read", "/src/main.rs")
                .detail("Access", "May read the entire file to select output lines")
                .detail("First output line", "1")
                .detail("Maximum lines", "1"),
        ),
        (
            "dir",
            json!({"target_directory":"/src","ignore_globs":["target","*.log"]}),
            PermissionRequest::new("files.list", "/src")
                .detail("Scope", scope)
                .detail("Ignore glob", "target")
                .detail("Ignore glob", "*.log"),
        ),
        (
            "glob",
            json!({"target_directory":"","glob_pattern":"*.rs"}),
            PermissionRequest::new("files.glob", "/")
                .detail("Scope", scope)
                .detail("Include glob", "*.rs"),
        ),
        (
            "grep",
            json!({"pattern":"todo.","literal":true,"-i":true,"multiline":true,
            "glob":"*.rs","type":"rust","-C":2,"-B":1,"head_limit":3}),
            PermissionRequest::new("files.search", "/")
                .detail(
                    "Scope",
                    "Read the named file regardless of filters, or search recursively except .git",
                )
                .detail("Literal text", "todo.")
                .detail("Ignore case", "true")
                .detail("Multiline", "true")
                .detail("Include glob", "*.rs")
                .detail("Include extensions", "rs")
                .detail("Output", "Matching lines with 1 before and 2 after")
                .detail("Skip entries", "0")
                .detail("Maximum entries", "3"),
        ),
    ] {
        let args = args.to_string();
        for caller in [Caller::Model, Caller::Script] {
            let start = || pack.start(tool, &args).with_caller(caller);
            let normal = start().run().expect("protocol").expect("success");
            let (tx, rx) = mpsc::channel();
            let approved = start()
                .with_approval(move |question| {
                    tx.send(question.clone()).expect("record");
                    Decision::AllowOnce
                })
                .run()
                .expect("protocol")
                .expect("approved");
            assert_eq!(approved, normal);
            assert_eq!(
                rx.try_iter().collect::<Vec<_>>(),
                std::slice::from_ref(&expected)
            );

            // Each file operation would require another pending step.
            let mut denied = start().with_approval(|_| Decision::Deny);
            assert_eq!(denied.step(), Ok(None));
            let error = denied
                .step()
                .expect("protocol")
                .expect("finished")
                .expect_err("denied");
            assert_eq!(error.kind(), ToolErrorKind::Backend);
        }
    }
}

#[test]
fn approval_does_not_override_file_policy() {
    let loaded = testing::load::<Std>().expect("load");
    let files = Files::new().fails("/vault", FileError::new(FileErrorKind::Denied, "private"));
    let pack = loaded.new_pack(PACK).expect("pack").with_files(files);
    let args = json!({"path":"/vault","pattern":"x"}).to_string();
    let start = || pack.start("grep", &args).with_caller(Caller::Script);
    let denied = start().run().expect("protocol").expect_err("policy");
    assert!(denied.message().contains("private"));
    let reviewed = start()
        .with_approval(|_| Decision::AllowOnce)
        .with_output(|_| panic!("the search cannot start"))
        .run()
        .expect("protocol")
        .expect_err("policy");
    assert_eq!(reviewed, denied);
}

#[test]
fn invalid_arguments_finish_before_review() {
    let loaded = testing::load::<Std>().expect("load");
    let pack = loaded.new_pack(PACK).expect("pack");
    for (tool, args) in [
        ("read", json!({"path":"a","limit":0})),
        ("grep", json!({"pattern":"("})),
        (
            "dir",
            json!({"target_directory":"/","ignore_globs":["***"]}),
        ),
        ("glob", json!({"glob_pattern":"***"})),
    ] {
        let mut call = pack
            .start(tool, &args.to_string())
            .with_caller(Caller::Script)
            .with_approval(|_| Decision::Deny);
        let error = call
            .step()
            .expect("protocol")
            .expect("finished")
            .expect_err("invalid");
        assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    }
}

#[test]
fn progress_counts_only_searched_files_and_never_changes_results() {
    let files = (0..96).fold(Files::new(), |files, n| {
        let ext = if n % 2 == 0 { "txt" } else { "rs" };
        files.file(&format!("/src/{n:02}.{ext}"), "x")
    });
    let loaded = testing::load::<Std>().expect("load");
    let pack = loaded.new_pack(PACK).expect("pack").with_files(files);
    let args = json!({"path":"/src","pattern":"x","glob":"*.rs"}).to_string();
    for caller in [Caller::Script, Caller::Model] {
        let start = || pack.start("grep", &args).with_caller(caller);
        let normal = start().run().expect("protocol").expect("search");
        for keep in [0, 1, 2] {
            let (tx, rx) = mpsc::channel();
            let result = start()
                .with_output(move |text| {
                    if keep == 2 || (keep == 1 && text.starts_with("32 ")) {
                        tx.send(text.to_owned()).expect("record");
                    }
                })
                .run()
                .expect("protocol")
                .expect("search");
            assert_eq!(result, normal);
            let expected = match keep {
                0 => vec![],
                1 => vec!["32 files searched\n"],
                _ => vec![
                    "16 files searched\n",
                    "32 files searched\n",
                    "48 files searched\n",
                ],
            };
            assert_eq!(rx.try_iter().collect::<Vec<_>>(), expected);
        }
    }
}
