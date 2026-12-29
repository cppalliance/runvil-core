use std::fs;
use std::path::Path;
use std::sync::Arc;

use runvil_context::OfflineBroker;
use runvil_harness::harness::{FindTextPrompt, PromptSet, RunId, StopAt, StopCheck};
use runvil_harness::{Harness, Host, PromptFinder, RunSeed, RunSetup};
use runvil_types::Timestamp;
use serde_json::{Value, json};

use super::{NoTimer, append, launch, setup, temp_dir, timer};
use crate::{ForkPoint, Journal, JournalError, Session};

const ENTRY: &str = "\u{feff}---\r\nname: root\r\ndescription: Root\nrunvil: 0\r\nprompts: [Part, part]\r\n---\n\n## Run\n\n```lua\nreturn execute('Part', {})\n```\n";
const PART: &str = "---\nname: first\ndescription: First\nrunvil: 0\nprompts: ['../leaf.md']\n---\n\n## Run\n\n```lua\nreturn execute('../leaf.md', {})\n```\n";
const UNUSED: &str = "---\nname: second\ndescription: Second\nrunvil: 0\nprompts:\n  - ../leaf.md\n---\n\n## Run\n\n```lua\nerror('unused')\n```\n";
const LEAF: &str = "---\nname: leaf\ndescription: Leaf\nrunvil: 0\nprompts: [Entry]\n---\n\n## Run\n\n```lua\nreturn 'saved'\n```\r\n  \t";
const GRAPH: [(&str, &str); 4] = [
    ("Entry", ENTRY),
    ("Part", PART),
    ("part", UNUSED),
    ("../leaf.md", LEAF),
];

fn options(session: &Session) -> RunSetup {
    session.setup(Arc::new(OfflineBroker), Arc::new(NoTimer))
}

#[tokio::test]
async fn standalone_sources_replay_the_executed_parse_with_an_independent_host() {
    let dir = temp_dir();
    let path = dir.join("journal.db");
    let copy = dir.join("copy.db");
    let writer = Journal::open(&path).await.unwrap();
    let host = Host::builder(Arc::new(PromptSet::new())).build();
    let prompt = {
        let mut finder = PromptSet::new();
        for (name, text) in GRAPH {
            finder.insert(name, text);
        }
        finder.insert("entry.md", "historical launch path, not the entry name");
        host.parse_with(&finder, "Entry").unwrap()
    };
    let session = writer.start(launch());
    let parent = Harness::new(host, prompt, options(&session))
        .run()
        .await
        .unwrap();
    assert_eq!(parent.result.unwrap(), "saved");
    assert!(!session.checkpoint_pending());
    fs::copy(&path, &copy).unwrap();
    drop(session);
    drop(writer);

    let reader = Journal::open_read_only(&copy).await.unwrap().unwrap();
    let (entry, sources) = reader.prompt_sources(parent.run_id).await.unwrap().unwrap();
    assert_eq!(entry, "Entry");
    assert_eq!(sources.names(), ["../leaf.md", "Entry", "Part", "part"]);
    for (name, text) in GRAPH {
        assert_eq!(sources.find(name).unwrap(), text);
    }
    assert!(sources.find("entry.md").is_err());
    assert!(sources.find("leaf.md").is_err());
    let records = reader.records(parent.run_id).await.unwrap();
    assert!(!records.is_empty());
    drop(reader);

    let journal = Journal::open_existing(&copy).await.unwrap().unwrap();
    let host = Host::builder(Arc::new(PromptSet::new())).build();
    let prompt = host.parse_with(&sources, &entry).unwrap();
    let fork = journal
        .fork(parent.run_id, ForkPoint::PauseOrEnd, None)
        .await
        .unwrap();
    assert_eq!(fork.replayed_prefix_len(), records.len());
    let child = Harness::new(host, prompt, options(&fork))
        .run()
        .await
        .unwrap();
    assert_eq!(child.result.unwrap(), "saved");
    assert_eq!(journal.records(child.run_id).await.unwrap(), records);
    drop(fork);
    drop(journal);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn graph_errors_name_the_missing_or_unreachable_source_before_replay() {
    let journal = Journal::open(Path::new(":memory:")).await.unwrap();
    for missing in [true, false] {
        let mut saved = setup();
        saved["entry"] = json!("Entry");
        saved["sources"] = GRAPH.into_iter().collect::<Value>();
        if missing {
            // Preserve the source count and the entry. Only an unused branch
            // needs the missing name; the other branch can still run.
            saved["sources"]["part"] = json!(UNUSED.replace("../leaf.md", "Leaf.md"));
        } else {
            saved["sources"]["unrelated.md"] = json!("not even a prompt");
        }
        let run = {
            let mut db = journal.writer.lock().await;
            let id = db
                .begin_archive(
                    &launch(),
                    RunSeed::from_bytes([1; 32]),
                    Timestamp::UNIX_EPOCH,
                    None,
                    0,
                    &saved,
                )
                .unwrap();
            append(&mut db, id, &[timer(1)]);
            RunId::from_raw(id)
        };
        assert_eq!(journal.manifest(run).await.unwrap(), Some(saved));
        for error in [
            journal.prompt_sources(run).await.unwrap_err(),
            journal.resume(run).await.unwrap_err(),
            journal
                .fork(run, ForkPoint::PauseOrEnd, None)
                .await
                .unwrap_err(),
        ] {
            let JournalError::Corrupt(reason) = error else {
                panic!("unexpected error: {error}");
            };
            if missing {
                assert!(
                    reason.contains("Leaf.md") && reason.contains("part:"),
                    "{reason}"
                );
            } else {
                assert!(
                    reason.contains("unreachable") && reason.contains("unrelated.md"),
                    "{reason}"
                );
            }
        }
    }
    assert_eq!(journal.runs().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_legacy_row_is_inspectable_and_can_restart_with_an_explicit_program() {
    let dir = temp_dir();
    let path = dir.join("legacy.db");
    let seed = RunSeed::from_bytes([4; 32]);
    let parent = {
        let writer = Journal::open(&path).await.unwrap();
        let mut db = writer.writer.lock().await;
        let mut old = launch();
        old.model = Some("retired".to_owned());
        let id = db
            .begin(&old, seed, Timestamp::UNIX_EPOCH, None, 0)
            .unwrap();
        db.stop(
            id,
            StopAt {
                after: 0,
                check: 1,
                at: StopCheck::BeforeStep,
                reached: 0,
            },
        )
        .unwrap();
        append(&mut db, id, &[timer(1)]);
        RunId::from_raw(id)
    };
    let before = fs::read(&path).unwrap();
    let reader = Journal::open_read_only(&path).await.unwrap().unwrap();
    assert!(reader.prompt_sources(parent).await.unwrap().is_none());
    assert_eq!(reader.records(parent).await.unwrap().len(), 1);
    assert!(matches!(
        reader.prompt_sources(RunId::from_raw(99)).await,
        Err(JournalError::UnknownRun(99))
    ));
    drop(reader);
    assert_eq!(fs::read(&path).unwrap(), before);

    let journal = Journal::open_existing(&path).await.unwrap().unwrap();
    assert!(matches!(
        journal.fork(parent, ForkPoint::PauseOrEnd, None).await,
        Err(JournalError::Corrupt(_))
    ));
    assert!(matches!(
        journal.resume(parent).await,
        Err(JournalError::Corrupt(_))
    ));
    let mut replacement = launch();
    replacement.prompt = "new.md".into();
    let restart = journal
        .fork(parent, ForkPoint::Record(0), Some(replacement))
        .await
        .unwrap();
    assert_eq!(restart.replayed_prefix_len(), 0);
    assert!(!restart.replay_ready().unwrap());
    let setup = options(&restart);
    assert_eq!(setup.seed, Some(seed));
    assert!(setup.stops.is_empty());
    assert!(setup.selected_model.is_none());
    let source = LEAF.replace("prompts: [Entry]", "prompts: []");
    let host = Host::builder(FindTextPrompt::new("new.md", &source)).build();
    let prompt = host.parse("new.md").unwrap();
    let child = Harness::new(host, prompt, setup).run().await.unwrap();
    assert_eq!(child.result.unwrap(), "saved");
    let info = journal.run_info(child.run_id).await.unwrap();
    assert_eq!(info.parent_run_id, Some(parent));
    assert_eq!(info.replayed_records, 0);
    let (entry, sources) = journal.prompt_sources(child.run_id).await.unwrap().unwrap();
    assert_eq!(entry, "new.md");
    assert_eq!(sources.find(&entry).unwrap(), source);
    assert!(journal.prompt_sources(parent).await.unwrap().is_none());
    drop(restart);
    drop(journal);
    fs::remove_dir_all(dir).unwrap();
}
