use super::*;
use runvil_plugin_sdk::{
    FileError, FileErrorKind,
    testing::{self, Files, PackRun, ToolResult},
};
use std::path::Path;

// Copy the CLI's source fixture into the fake Host. Only the test reads disk.
fn pages() -> BTreeMap<String, Vec<u8>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../help");
    let mut pending = vec![root.clone()];
    let mut pages = BTreeMap::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "md")
                && entry.file_name() != "AGENTS.md"
            {
                let key = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                pages.insert(key, std::fs::read(path).unwrap());
            }
        }
    }
    pages
}

fn lookup(pack: &PackRun<'_>, generation: &str, topics: &[&str]) -> ToolResult {
    let args = json!({"generation":generation,"topics":topics});
    pack.call("lookup", &args.to_string()).unwrap()
}

const BASE: &str = r#"{"generation":"baseline"}"#;
const CANDIDATE: &str = r#"{"generation":"round-1"}"#;

#[test]
fn trials_share_frozen_pages_only_in_their_run() {
    let plugin = testing::load::<Helpbench>().unwrap();
    assert_eq!(plugin.name(), "helpbench");
    let host = plugin.attach_host().unwrap();
    let run = host.begin_run().unwrap();
    let pages = pages();
    let mut files = Files::new().fails(
        "/help/AGENTS.md",
        FileError::new(FileErrorKind::Denied, "private"),
    );
    for (key, bytes) in &pages {
        files = files
            .file(&format!("/help/{key}"), bytes)
            .file(&format!("/help-work/round-1/{key}"), bytes);
    }
    files
        .append(
            "/help-work/round-1/manual/sections.md",
            "\nCandidate marker.\n",
        )
        .unwrap();
    let expected = Snapshot::new(pages).unwrap();
    let coordinator = run.new_pack(PACK).unwrap().with_files(files);
    let trial = run.new_pack(PACK).unwrap();
    assert_eq!(
        coordinator.call("prepare", BASE).unwrap().unwrap().text(),
        "ok"
    );
    assert!(coordinator.call("prepare", BASE).unwrap().is_err());
    coordinator
        .files()
        .write("/help/manual/sections.md", "broken")
        .unwrap();
    assert_eq!(
        coordinator
            .call("prepare", CANDIDATE)
            .unwrap()
            .unwrap()
            .text(),
        "ok"
    );
    for topics in [
        &[][..],
        &["manual/sections"][..],
        &["manual/sections", "manual/sectons"][..],
    ] {
        let query: Vec<String> = topics.iter().map(|topic| topic.to_string()).collect();
        let text = expected.render(&query).unwrap_or_else(|error| error.prose);
        assert_eq!(lookup(&trial, "baseline", topics).unwrap().text(), text);
    }
    let other = host.begin_run().unwrap().new_pack(PACK).unwrap();
    assert!(lookup(&other, "baseline", &[]).is_err());
    assert_eq!(
        coordinator.call("release", BASE).unwrap().unwrap().text(),
        "ok"
    );
    assert!(lookup(&trial, "baseline", &[]).is_err());
    assert!(
        lookup(&trial, "round-1", &["manual/sections"])
            .unwrap()
            .text()
            .contains("Candidate marker.")
    );
}

#[test]
fn setup_failures_never_publish_partial_trees() {
    let plugin = testing::load::<Helpbench>().unwrap();
    let files = Files::new().file("/help/index.md", "malformed").fails(
        "/help-work/round-1/index.md",
        FileError::new(FileErrorKind::Denied, "read denied"),
    );
    let pack = plugin.new_pack(PACK).unwrap().with_files(files);
    let denied = pack.call("prepare", CANDIDATE).unwrap().unwrap_err();
    assert!(denied.message().contains("/help-work/round-1/index.md"));
    assert!(denied.message().contains("read denied"));
    assert!(lookup(&pack, "round-1", &[]).is_err());
    let malformed = pack.call("prepare", BASE).unwrap().unwrap_err();
    assert_eq!(malformed.kind(), ToolErrorKind::Backend);
    assert!(lookup(&pack, "baseline", &[]).is_err());
}

#[test]
fn generations_are_single_names_and_topics_are_required() {
    let plugin = testing::load::<Helpbench>().unwrap();
    let pack = plugin.new_pack(PACK).unwrap();
    for generation in ["", ".", "..", "../help", "x/y", r"x\y", "/help", "C:"] {
        let args = json!({"generation":generation});
        let error = pack
            .call("prepare", &args.to_string())
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);
    }
    assert!(
        pack.call("lookup", BASE)
            .unwrap()
            .unwrap_err()
            .message()
            .contains("topics")
    );
}
