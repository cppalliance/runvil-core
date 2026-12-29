//! The shape of the tree ListDir answers with: the layout, the order, what
//! is skipped, how a link is listed, and what each failure says.

use runvil_plugin_sdk::testing::Files;
use runvil_plugin_sdk::{DirEntry, FileError, FileErrorKind, FileType, Stat};
use serde_json::json;

use super::{failure_of, list, seeded, text_of, walk_listed};
use crate::dir::check_directory;
use crate::dir::render::render;
use crate::dir::walk::Failure;
use crate::fake::{FakeSource, Node};
use crate::matcher::Matcher;
use crate::refusal::refusal;

/// The listing ListDir answers for `target`.
fn tree(files: &[&str], target: &str) -> String {
    text_of(list(&seeded(files), &json!({ "target_directory": target })))
}

/// A directory entry of kind `file_type`.
fn entry(name: &str, file_type: FileType) -> DirEntry {
    DirEntry::new(name, Stat::new(file_type, 0))
}

#[test]
fn the_posix_tree_lists_every_level_in_byte_order() {
    // The parent report shows `package.json` before `README.md`, because
    // Cursor sorts with `localeCompare`. Byte order governs here, so
    // `README.md` comes first.
    let text = tree(
        &[
            "/home/dev/proj/README.md",
            "/home/dev/proj/package.json",
            "/home/dev/proj/docs/guide.md",
            "/home/dev/proj/src/app.tsx",
            "/home/dev/proj/src/index.ts",
            "/home/dev/proj/src/utils/math.ts",
        ],
        "/home/dev/proj",
    );
    let expected = "\
/home/dev/proj/
  - README.md
  - docs/
    - guide.md
  - package.json
  - src/
    - app.tsx
    - index.ts
    - utils/
      - math.ts";
    assert_eq!(text, expected);
}

#[test]
fn the_output_has_no_trailing_newline() {
    let text = tree(&["/p/a.md"], "/p");
    assert_eq!(text, "/p/\n  - a.md");
    assert!(!text.ends_with('\n'));
}

#[test]
fn an_empty_directory_says_it_has_no_children() {
    let files = Files::new().dir("/home/dev/proj/empty");
    assert_eq!(
        text_of(list(
            &files,
            &json!({ "target_directory": "/home/dev/proj/empty" })
        )),
        "/home/dev/proj/empty/\n... no children found ..."
    );
}

#[test]
fn a_root_holding_only_dot_git_says_it_has_no_children() {
    let files = seeded(&["/repo/.git/HEAD", "/repo/.git/objects/ab"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/repo" }))),
        "/repo/\n... no children found ..."
    );
}

#[test]
fn a_root_whose_children_are_all_ignored_says_it_has_no_children() {
    let files = seeded(&["/p/a.log", "/p/b.log"]);
    assert_eq!(
        text_of(list(
            &files,
            &json!({ "target_directory": "/p", "ignore_globs": ["*.log"] })
        )),
        "/p/\n... no children found ..."
    );
}

#[test]
fn a_directory_that_is_empty_below_the_root_is_still_listed() {
    let files = seeded(&["/p/a.md"]).dir("/p/empty");
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/p" }))),
        "/p/\n  - a.md\n  - empty/"
    );
}

#[test]
fn a_file_as_the_target_is_not_a_directory() {
    let files = seeded(&["/home/dev/proj/README.md"]);
    assert_eq!(
        failure_of(list(
            &files,
            &json!({ "target_directory": "/home/dev/proj/README.md" })
        )),
        "Path is not a directory: /home/dev/proj/README.md"
    );
}

#[test]
fn a_missing_path_does_not_exist() {
    let files = Files::new();
    assert_eq!(
        failure_of(list(&files, &json!({ "target_directory": "/nope" }))),
        "Path does not exist: /nope"
    );
}

#[test]
fn a_failure_echoes_the_path_as_the_model_wrote_it() {
    let files = seeded(&["/notes/a.md"]);
    assert_eq!(
        failure_of(list(&files, &json!({ "target_directory": "nope" }))),
        "Path does not exist: nope"
    );
    assert_eq!(
        failure_of(list(&files, &json!({ "target_directory": "notes/a.md" }))),
        "Path is not a directory: notes/a.md"
    );
}

#[test]
fn a_blank_target_is_refused_before_any_io() {
    let files = Files::new();
    for blank in ["", "  ", "\t\n"] {
        assert_eq!(
            failure_of(list(&files, &json!({ "target_directory": blank }))),
            format!(
                "std_ListDir: `target_directory` is empty or only whitespace, \
                 and the call passed \"{blank}\""
            )
        );
    }
}

#[test]
fn the_file_type_decision_covers_every_kind_of_node() {
    assert_eq!(check_directory("/p", FileType::Directory), Ok(()));
    assert_eq!(check_directory("/p", FileType::Symlink), Ok(()));
    // A pipe, a socket, and a device all reach the Plugin as `Other`.
    for other in [FileType::File, FileType::Other] {
        assert_eq!(
            check_directory("/p", other),
            Err("Path is not a directory: /p".to_owned()),
            "{other:?}"
        );
    }
}

#[test]
fn a_relative_target_gets_a_leading_slash_on_the_root_line() {
    let files = seeded(&["/home/dev/a.md"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "home/dev" }))),
        "/home/dev/\n  - a.md"
    );
}

#[test]
fn a_trailing_slash_on_the_target_is_not_doubled() {
    let files = seeded(&["/home/dev/a.md"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/home/dev/" }))),
        "/home/dev/\n  - a.md"
    );
}

#[test]
fn the_filesystem_root_is_a_single_slash() {
    let files = seeded(&["/a.md", "/b/c.md"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/" }))),
        "/\n  - a.md\n  - b/\n    - c.md"
    );
}

#[test]
fn dot_git_is_skipped_while_other_dotfiles_are_listed() {
    let files = seeded(&[
        "/p/.git/HEAD",
        "/p/.env",
        "/p/.gitignore",
        "/p/src/.hidden",
        "/p/src/.git/config",
        "/p/src/a.rs",
    ]);
    let expected = "\
/p/
  - .env
  - .gitignore
  - src/
    - .hidden
    - a.rs";
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/p" }))),
        expected
    );
}

#[test]
fn a_dot_git_that_is_a_file_is_skipped_too() {
    let files = seeded(&["/p/.git", "/p/a.md", "/p/sub/.git"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/p" }))),
        "/p/\n  - a.md\n  - sub/"
    );
}

#[test]
fn a_name_that_only_starts_with_dot_git_is_listed() {
    let files = seeded(&["/p/.github/ci.yml", "/p/.gitmodules"]);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/p" }))),
        "/p/\n  - .github/\n    - ci.yml\n  - .gitmodules"
    );
}

#[test]
fn the_sort_order_is_the_bytewise_order_of_the_full_paths() {
    // The Engine's `Access::glob` sorts full path strings bytewise, and a
    // walk lists the same paths in the same sequence.
    let mut paths = ["/b", "/a/x", "/a.txt", "/a-b/x", "/B"];
    let files = seeded(&paths);
    assert_eq!(
        text_of(list(&files, &json!({ "target_directory": "/" }))),
        "/\n  - B\n  - a-b/\n    - x\n  - a.txt\n  - a/\n    - x\n  - b"
    );
    paths.sort_unstable();
    assert_eq!(paths, ["/B", "/a-b/x", "/a.txt", "/a/x", "/b"]);
}

#[test]
fn a_directory_sorts_by_its_name_with_a_slash_added() {
    // `a` the directory sorts as `a/`, which is after `a-b` and `a.txt`,
    // because `/` is 0x2f and `-` and `.` are lower.
    let files = seeded(&["/a/x", "/a-b", "/a.txt", "/a0"]);
    let text = text_of(list(&files, &json!({ "target_directory": "/" })));
    let names: Vec<&str> = text
        .lines()
        .skip(1)
        .filter(|line| line.starts_with("  - "))
        .collect();
    assert_eq!(names, ["  - a-b", "  - a.txt", "  - a/", "  - a0"]);
}

#[test]
fn a_symlink_is_listed_by_name_without_a_slash_and_is_never_entered() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        match path {
            "/p" => Ok(vec![
                entry("link", FileType::Symlink),
                entry("sub", FileType::Directory),
                entry("file", FileType::File),
            ]),
            "/p/sub" => Ok(vec![entry("inner", FileType::File)]),
            other => panic!("the walk entered {other}"),
        }
    };
    let tree = walk_listed("/p", &[], 15_000, lister).expect("the walk succeeds");
    assert_eq!(
        render(&tree),
        "/p/\n  - file\n  - link\n  - sub/\n    - inner"
    );
}

#[test]
fn every_other_kind_of_node_is_listed_as_a_plain_name() {
    let lister = |_: &str| -> Result<Vec<DirEntry>, FileError> {
        Ok(vec![
            entry("fifo", FileType::Other),
            entry("sock", FileType::Other),
        ])
    };
    let tree = walk_listed("/dev", &[], 15_000, lister).expect("the walk succeeds");
    assert_eq!(render(&tree), "/dev/\n  - fifo\n  - sock");
}

#[test]
fn the_pack_sorts_each_listing_itself_because_list_promises_no_order() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        match path {
            "/p" => Ok(vec![
                entry("b", FileType::File),
                entry("a", FileType::Directory),
                entry("B", FileType::File),
                entry("a-b", FileType::File),
            ]),
            "/p/a" => Ok(vec![entry("z", FileType::File), entry("Z", FileType::File)]),
            other => panic!("the walk entered {other}"),
        }
    };
    let tree = walk_listed("/p", &[], 15_000, lister).expect("the walk succeeds");
    assert_eq!(
        render(&tree),
        "/p/\n  - B\n  - a-b\n  - a/\n    - Z\n    - z\n  - b"
    );
}

#[test]
fn a_failure_listing_the_root_is_returned_for_the_tool_to_word() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        Err(FileError::new(
            FileErrorKind::NotADirectory,
            format!("not a directory: {path}"),
        ))
    };
    let failure =
        walk_listed("/link/", &[], 15_000, lister).expect_err("the root cannot be listed");
    assert_eq!(
        failure,
        Failure {
            path: "/link/".to_owned(),
            error: FileError::new(FileErrorKind::NotADirectory, "not a directory: /link"),
        },
        "the root's path is the target exactly as written"
    );
}

#[test]
fn a_subdirectory_that_is_gone_or_no_longer_a_directory_is_shown_without_children() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        match path {
            "/p" => Ok(vec![
                entry("gone", FileType::Directory),
                entry("open", FileType::Directory),
                entry("swapped", FileType::Directory),
            ]),
            "/p/gone" => Err(FileError::new(FileErrorKind::NotFound, "not found")),
            "/p/open" => Ok(vec![entry("a", FileType::File)]),
            "/p/swapped" => Err(FileError::new(
                FileErrorKind::NotADirectory,
                "not a directory",
            )),
            other => panic!("the walk entered {other}"),
        }
    };
    let tree = walk_listed("/p", &[], 15_000, lister).expect("an empty look at these is true");
    assert_eq!(
        render(&tree),
        "/p/\n  - gone/\n  - open/\n    - a\n  - swapped/"
    );
}

#[test]
fn a_subdirectory_that_cannot_be_listed_for_any_other_reason_fails_the_walk() {
    for label in ["conflict", "denied", "io"] {
        let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
            match path {
                "/p" => Ok(vec![
                    entry("locked", FileType::Directory),
                    entry("open", FileType::Directory),
                ]),
                "/p/locked" => Err(listing_error(label)),
                "/p/open" => Ok(vec![entry("a", FileType::File)]),
                other => panic!("the walk entered {other}"),
            }
        };
        let failure = walk_listed("/p", &[], 15_000, lister).expect_err(label);
        assert_eq!(
            failure.path, "/p/locked",
            "{label}: the directory that failed"
        );
        assert_eq!(failure.error, listing_error(label), "{label}");
    }
}

/// The error a listing fails with, for the kind named by `label`.
fn listing_error(label: &str) -> FileError {
    match label {
        "conflict" => FileError::new(
            FileErrorKind::Conflict,
            "conflicting claim: another call holds a write claim",
        ),
        "denied" => FileError::new(
            FileErrorKind::Denied,
            "Reading /p/locked is denied by policy.",
        ),
        "io" => FileError::new(FileErrorKind::Io, "permission denied: access denied"),
        other => panic!("no listing error named {other}"),
    }
}

#[test]
fn a_conflict_below_the_root_is_worded_for_the_directory_that_conflicted() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        match path {
            "notes" => Ok(vec![entry("locked", FileType::Directory)]),
            "notes/locked" => Err(listing_error("conflict")),
            other => panic!("the walk entered {other}"),
        }
    };
    let failure =
        walk_listed("notes", &[], 15_000, lister).expect_err("the conflict fails the walk");
    assert_eq!(
        refusal("ListDir", &failure.path, &failure.error),
        "notes/locked was changed, or is being changed, by another call in this round, so it \
         cannot be read in this round. Call ListDir again in your next message."
    );
}

#[test]
fn a_listing_that_fails_below_the_root_fails_the_tool_in_the_words_for_its_kind() {
    let denied = FileError::new(
        FileErrorKind::Denied,
        "Reading /secret is denied by policy.",
    );
    let source = FakeSource::default()
        .file("/a.txt", "x")
        .with("/secret", Node::ListFails(denied));
    assert_eq!(
        failure_of(list(&source, &json!({ "target_directory": "/" }))),
        "Reading /secret is denied by policy."
    );
    let source = FakeSource::default().with("/locked", Node::ListFails(listing_error("conflict")));
    assert_eq!(
        failure_of(list(&source, &json!({ "target_directory": "/" }))),
        "/locked was changed, or is being changed, by another call in this round, so it \
         cannot be read in this round. Call ListDir again in your next message."
    );
}

#[test]
fn a_target_that_is_a_link_is_listed_through_when_it_leads_to_a_directory() {
    let source = FakeSource::default()
        .with("/dirlink", Node::Link)
        .file("/dirlink/a.txt", "x")
        .with("/filelink", Node::LinkToFile(b"x".to_vec()));
    assert_eq!(
        text_of(list(&source, &json!({ "target_directory": "/dirlink" }))),
        "/dirlink/\n  - a.txt"
    );
    assert_eq!(
        failure_of(list(&source, &json!({ "target_directory": "/filelink" }))),
        "Path is not a directory: /filelink"
    );
}

/// The note a listing ends with when it left `count` entries out for
/// their names.
fn left_out(count: &str) -> String {
    format!("{count} left out: a name that holds a control character is never shown.")
}

#[test]
fn a_name_with_a_control_character_is_left_out_and_counted() {
    let source = FakeSource::default()
        .file("/bad\u{1}name", "x")
        .file("/ok.txt", "x");
    assert_eq!(
        text_of(list(&source, &json!({ "target_directory": "/" }))),
        format!("/\n  - ok.txt\n\n{}", left_out("1 entry"))
    );
}

#[test]
fn a_name_with_a_line_feed_cannot_forge_a_line_of_the_tree() {
    let source = FakeSource::default()
        .file("/a\n  - forged.txt", "x")
        .file("/tab\there", "x")
        .file("/del\u{7f}", "x");
    let text = text_of(list(&source, &json!({ "target_directory": "/" })));
    assert_eq!(
        text,
        format!("/\n... no children found ...\n\n{}", left_out("3 entries"))
    );
    assert!(!text.contains("forged"), "{text}");
}

#[test]
fn a_directory_with_a_control_character_in_its_name_is_never_entered() {
    let lister = |path: &str| -> Result<Vec<DirEntry>, FileError> {
        match path {
            "/p" => Ok(vec![
                entry("bad\rdir", FileType::Directory),
                entry("sub", FileType::Directory),
            ]),
            "/p/sub" => Ok(vec![
                entry("in\0ner", FileType::File),
                entry("kept", FileType::File),
            ]),
            other => panic!("the walk entered {other:?}"),
        }
    };
    let tree = walk_listed("/p", &[], 15_000, lister).expect("the walk succeeds");
    assert_eq!(tree.unprintable, 2, "one at each level");
    assert_eq!(
        render(&tree),
        format!("/p/\n  - sub/\n    - kept\n\n{}", left_out("2 entries"))
    );
}

#[test]
fn an_ignored_entry_and_dot_git_are_not_counted_whatever_their_names() {
    let lister = |_: &str| -> Result<Vec<DirEntry>, FileError> {
        Ok(vec![
            entry(".git", FileType::Directory),
            entry("a\tb.log", FileType::File),
            entry("kept", FileType::File),
        ])
    };
    let ignore = [Matcher::new("*.log").expect("the pattern is valid")];
    let tree = walk_listed("/p", &ignore, 15_000, lister).expect("the walk succeeds");
    assert_eq!(tree.unprintable, 0);
    assert_eq!(render(&tree), "/p/\n  - kept");
}

#[test]
fn the_note_for_names_follows_the_note_of_a_cut_listing() {
    let lister = |_: &str| -> Result<Vec<DirEntry>, FileError> {
        Ok(vec![
            entry("a", FileType::File),
            entry("b", FileType::File),
            entry("c\n", FileType::File),
        ])
    };
    // The root line and the line of `a` fit, and the line of `b` does not.
    let tree = walk_listed("/p", &[], 10, lister).expect("the walk succeeds");
    assert!(tree.truncated);
    let text = render(&tree);
    assert!(
        text.starts_with("/p/\n  - a\n    ...\n\ntarget_directory is too large"),
        "{text}"
    );
    assert!(
        text.ends_with(&format!("\n\n{}", left_out("1 entry"))),
        "{text}"
    );
}

#[test]
fn a_target_that_is_a_pipe_is_not_a_directory() {
    let source = FakeSource::default().with("/pipe", Node::Pipe);
    assert_eq!(
        failure_of(list(&source, &json!({ "target_directory": "/pipe" }))),
        "Path is not a directory: /pipe"
    );
}

#[test]
fn every_successful_listing_is_trusted_output() {
    let files = seeded(&["/p/a.md", "/p/.git/HEAD"]).dir("/empty");
    for args in [
        json!({ "target_directory": "/p" }),
        json!({ "target_directory": "/empty" }),
        json!({ "target_directory": "/" }),
        json!({ "target_directory": "/p", "ignore_globs": ["*.md"] }),
    ] {
        let output = list(&files, &args).expect("the listing succeeds");
        assert!(output.is_trusted(), "{args}");
    }
}
