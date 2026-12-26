//! Tests for the stock prompt finders: [`FindTextPrompt`], [`FindFilePrompt`],
//! and [`PromptSet`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use runvil_engine::PromptFinder;
use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::json;

use super::{FindFilePrompt, FindTextPrompt, PromptSet};
use crate::host::Host;

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Scratch {
        let n = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join("runvil-tests")
            .join(format!("{label}-{}-{n}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).expect("a stale scratch directory is removed");
        }
        fs::create_dir_all(&path).expect("the scratch directory is made");
        Scratch { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir(&path).expect("the subdirectory is made");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let removed = fs::remove_dir_all(&self.path);
        assert!(
            removed.is_ok() || std::thread::panicking(),
            "the scratch directory {} must be removed: {removed:?}",
            self.path.display()
        );
    }
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, text).expect("the file is written");
    path
}

fn missing(name: &str) -> Error {
    let mut error = Error::new(
        ErrorCode::NotFound,
        format!("no prompt named {name}"),
        "No prompt has that name.",
    );
    error.facts.insert(ErrorFact::Name, json!(name));
    error
}

#[track_caller]
fn assert_ends_with_a_reason(message: &str, start: &str) {
    let reason = message
        .strip_prefix(start)
        .and_then(|rest| rest.strip_prefix(": "));
    assert!(
        reason.is_some_and(|reason| !reason.is_empty()),
        "required `{start}: <the system's reason>`, actual `{message}`"
    );
}

#[track_caller]
fn assert_read_failure(found: Result<String, Error>, code: ErrorCode, name: &str, path: &Path) {
    let error = found.expect_err("the read fails");
    assert_eq!(error.code, code, "{error:?}");
    assert_ends_with_a_reason(
        &error.message,
        &format!("prompt {name}: cannot read {}", path.display()),
    );
    assert_eq!(error.prose, code.prose());
    assert_eq!(error.at, None);
    assert_eq!(
        error.facts,
        BTreeMap::from([
            (ErrorFact::Name, json!(name)),
            (ErrorFact::Path, json!(path.display().to_string())),
        ])
    );
}

#[track_caller]
fn assert_list_failure(error: &Error, directory: &Path) {
    assert_eq!(error.code, ErrorCode::NotFound, "{error:?}");
    assert_ends_with_a_reason(
        &error.message,
        &format!("cannot list prompt directory {}", directory.display()),
    );
    assert_eq!(error.prose, ErrorCode::NotFound.prose());
    assert_eq!(error.at, None);
    assert_eq!(
        error.facts,
        BTreeMap::from([(ErrorFact::Path, json!(directory.display().to_string()))])
    );
}

#[track_caller]
fn rescan_all(set: &PromptSet) {
    let failures = set.rescan();
    assert!(failures.is_empty(), "every directory lists: {failures:?}");
}

fn set_over(directory: &Path) -> PromptSet {
    let mut set = PromptSet::new();
    set.insert_dir(directory).expect("the directory lists");
    set
}

#[test]
fn find_text_and_find_file_prompts_serve_matching_names_and_report_read_errors() {
    let text_finder = FindTextPrompt::new("greet.md", "Say hi.");
    assert_eq!(text_finder.find("greet.md").as_deref(), Ok("Say hi."));
    assert_eq!(text_finder.find("other.md"), Err(missing("other.md")));

    let dir = Scratch::new("find_file_prompt_cases");
    let path = write(dir.path(), "draft.txt", "first");
    let file_finder = FindFilePrompt::new("greet.md", &path);
    assert_eq!(file_finder.find("greet.md").as_deref(), Ok("first"));
    write(dir.path(), "draft.txt", "second");
    assert_eq!(file_finder.find("greet.md").as_deref(), Ok("second"));
    assert_eq!(file_finder.find("other.md"), Err(missing("other.md")));

    let bad_utf8 = dir.path().join("bad.md");
    fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).expect("written");
    let missing_path = dir.path().join("missing.md");

    for (target, expected_code) in [
        (missing_path.as_path(), ErrorCode::NotFound),
        (bad_utf8.as_path(), ErrorCode::NotUtf8),
        (dir.path(), ErrorCode::Io),
    ] {
        let f = FindFilePrompt::new("greet.md", target);
        assert_read_failure(f.find("greet.md"), expected_code, "greet.md", target);
        assert_eq!(f.find("other.md"), Err(missing("other.md")));
    }
}

#[test]
fn prompt_set_precedence_filtering_and_rescan_rules_hold() {
    let empty = PromptSet::new();
    assert_eq!(empty.find("greet.md"), Err(missing("greet.md")));
    assert!(empty.names().is_empty());

    let dir = Scratch::new("prompt_set_precedence");
    let file = write(dir.path(), "draft.txt", "the file");
    let prompts = dir.dir("prompts");
    write(&prompts, "greet.md", "the directory");

    let mut set = PromptSet::new();
    rescan_all(&set);
    set.insert("greet.md", "the first text");
    set.insert("greet.md", "the second text");
    assert_eq!(set.find("greet.md").as_deref(), Ok("the second text"));
    set.insert_file("greet.md", &file);
    assert_eq!(set.find("greet.md").as_deref(), Ok("the file"));
    write(dir.path(), "draft.txt", "updated file");
    assert_eq!(set.find("greet.md").as_deref(), Ok("updated file"));
    set.insert_dir(&prompts).expect("the directory lists");
    assert_eq!(set.find("greet.md").as_deref(), Ok("the directory"));
    set.insert("greet.md", "the third text");
    assert_eq!(set.find("greet.md").as_deref(), Ok("the third text"));
    rescan_all(&set);
    assert_eq!(set.find("greet.md").as_deref(), Ok("the third text"));

    // Failed newest file read does not fall back to older text insert
    let absent_file = dir.path().join("missing.md");
    let mut no_fallback = PromptSet::new();
    no_fallback.insert("greet.md", "older");
    no_fallback.insert_file("greet.md", &absent_file);
    assert_read_failure(
        no_fallback.find("greet.md"),
        ErrorCode::NotFound,
        "greet.md",
        &absent_file,
    );
}

#[test]
fn insert_dir_filters_top_level_md_files_and_rejects_missing_directory() {
    let dir = Scratch::new("insert_dir_takes_the_md_files");
    write(dir.path(), "research.md", "Look it up.");
    write(dir.path(), "greet.md", "Say hi.");
    let others = ["notes.txt", "shout.MD", "greet.md.bak", "md", ".md"];
    for other in others {
        write(dir.path(), other, "not a prompt");
    }
    for sub in ["sub", "x.md"] {
        write(&dir.dir(sub), "inner.md", "too deep");
    }

    let set = set_over(dir.path());
    assert_eq!(set.names(), ["greet.md", "research.md"]);
    assert_eq!(set.find("greet.md").as_deref(), Ok("Say hi."));
    write(dir.path(), "greet.md", "Updated hi.");
    assert_eq!(set.find("greet.md").as_deref(), Ok("Updated hi."));
    for name in others.into_iter().chain(["sub", "x.md", "inner.md"]) {
        assert_eq!(set.find(name), Err(missing(name)));
    }

    // Missing directory is rejected and not kept
    let absent = dir.path().join("absent");
    let mut bad_set = PromptSet::new();
    let error = bad_set.insert_dir(&absent).expect_err("missing dir");
    assert_list_failure(&error, &absent);
    assert!(bad_set.names().is_empty());
    rescan_all(&bad_set);
}

#[test]
fn rescan_tracks_added_and_removed_files_and_recovers_lost_or_file_replaced_directories() {
    let dir = Scratch::new("rescan_tracks_changes");
    let shipped = dir.dir("shipped");
    let user = dir.dir("user");
    write(&shipped, "greet.md", "the shipped one");
    let user_greet = write(&user, "greet.md", "the user's one");
    let mut set = set_over(&shipped);
    set.insert_dir(&user).expect("lists");
    assert_eq!(set.find("greet.md").as_deref(), Ok("the user's one"));

    // Adding a file is invisible until rescan; removing a file fails read until rescan falls back
    write(&user, "research.md", "Look it up.");
    assert_eq!(set.find("research.md"), Err(missing("research.md")));
    fs::remove_file(&user_greet).expect("removed");
    assert_read_failure(
        set.find("greet.md"),
        ErrorCode::NotFound,
        "greet.md",
        &user_greet,
    );
    assert_eq!(set.names(), ["greet.md"]);

    rescan_all(&set);
    assert_eq!(set.find("greet.md").as_deref(), Ok("the shipped one"));
    assert_eq!(set.find("research.md").as_deref(), Ok("Look it up."));
    assert_eq!(set.names(), ["greet.md", "research.md"]);

    // Lost directory reports failure on rescan while sibling directory and text prompts still work,
    // and recovers when recreated.
    let lost = dir.dir("lost");
    let kept = dir.dir("kept");
    write(&lost, "lost.md", "Lost.");
    write(&kept, "greet.md", "Kept.");
    let mut multi = set_over(&lost);
    multi.insert("pinned.md", "Pinned.");
    multi.insert_dir(&kept).expect("lists");
    fs::remove_dir_all(&lost).expect("removed");
    write(&kept, "plan.md", "Plan.");

    let failures = multi.rescan();
    assert_eq!(failures.len(), 1);
    assert_list_failure(&failures[0], &lost);
    assert_eq!(multi.find("lost.md"), Err(missing("lost.md")));
    assert_eq!(multi.find("plan.md").as_deref(), Ok("Plan."));
    assert_eq!(multi.find("pinned.md").as_deref(), Ok("Pinned."));
    assert_eq!(multi.names(), ["greet.md", "pinned.md", "plan.md"]);

    // Replacing `lost` with a regular file fails rescan with Io while keeping text/sibling entries
    write(dir.path(), "lost", "a regular file now");
    let file_failures = multi.rescan();
    assert_eq!(file_failures.len(), 1);
    assert_eq!(multi.find("pinned.md").as_deref(), Ok("Pinned."));
    fs::remove_file(dir.path().join("lost")).expect("remove regular file");

    // Recreating `lost` as a directory recovers on next rescan
    fs::create_dir(&lost).expect("recreated");
    write(&lost, "back.md", "Back.");
    assert_eq!(multi.find("back.md"), Err(missing("back.md")));
    rescan_all(&multi);
    assert_eq!(multi.find("back.md").as_deref(), Ok("Back."));
    assert_eq!(
        multi.names(),
        ["back.md", "greet.md", "pinned.md", "plan.md"]
    );
}

const GREET: &str = "---\nname: greet\ndescription: d\nrunvil: 0\n---\n\n## Only\n\nDone.\n";
const PLAN: &str =
    "---\nname: plan\ndescription: d\nrunvil: 0\nprompts: [greet.md]\n---\n\n## Only\n\nDone.\n";

fn host_over(prompts: Arc<dyn PromptFinder>) -> Arc<Host> {
    Host::builder(prompts).build()
}

#[test]
fn host_parses_prompts_and_linked_prompts_from_file_finder_and_rescanned_set() {
    let dir = Scratch::new("host_parses_prompts_from_set");
    let greet_path = write(dir.path(), "greet.md", GREET);
    let file_host = host_over(FindFilePrompt::new("greet.md", &greet_path));
    let parsed = file_host.parse("greet.md").expect("parses");
    assert_eq!(
        (parsed.file(), parsed.frontmatter().name()),
        ("greet.md", "greet")
    );

    fs::remove_file(&greet_path).expect("removed");
    let prompts = Arc::new(set_over(dir.path()));
    let host = host_over(prompts.clone());
    assert_eq!(host.parse("greet.md"), Err(missing("greet.md")));

    write(dir.path(), "plan.md", PLAN);
    rescan_all(&prompts);
    let mut expected = missing("greet.md");
    expected.at = Some(runvil_types::SourceSpan::line(
        "plan.md",
        std::num::NonZeroU32::new(5).expect("5 is non-zero"),
    ));
    assert_eq!(host.parse("plan.md"), Err(expected));

    let listed = write(dir.path(), "greet.md", GREET);
    rescan_all(&prompts);
    let plan = host.parse("plan.md").expect("set serves both prompts");
    let linked: Vec<&str> = plan.linked().map(|l| l.file()).collect();
    assert_eq!(linked, ["greet.md"]);

    // Removing `greet.md` and rescanning fails the next parse while keeping `plan` intact
    fs::remove_file(&listed).expect("removed");
    rescan_all(&prompts);
    assert_eq!(
        host.parse("plan.md").expect_err("missing").message,
        "no prompt named greet.md"
    );
    let still_linked: Vec<&str> = plan.linked().map(|l| l.file()).collect();
    assert_eq!(still_linked, ["greet.md"]);
}
