//! Independent Host. Only the Plugin touches the external resource.
use runvil_journal::{Batch, Begin, Error, Journal, Writer};
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::Instant,
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn io_err(
    op: &str,
    target: impl std::fmt::Display,
    err: &std::io::Error,
) -> Box<dyn std::error::Error> {
    format!("{op} {target}: {err}").into()
}

struct Store(PathBuf);
impl Store {
    fn new(name: &str) -> Test<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "journal-{name}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).map_err(|err| io_err("create dir", dir.display(), &err))?;
        Ok(Self(dir.join("turns.db")))
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent()
            && let Err(err) = fs::remove_dir_all(dir)
        {
            eprintln!("cleanup {}: {err}", dir.display());
        }
    }
}
async fn admit(j: &Journal, name: &str) -> Test<Writer> {
    let Begin::New(writer) = j
        .begin(name.parse()?, "turn".parse()?, "private input")
        .await?
    else {
        return Err("unexpected duplicate".into());
    };
    Ok(writer)
}

fn stop_at(point: &str, stage: &str) {
    if point == stage {
        println!("READY");
        std::thread::park();
        panic!("expected process termination")
    }
}

#[derive(Default)]
struct Plugin {
    entered: u32,
    released: u32,
}

impl Plugin {
    async fn call(
        &mut self,
        writer: &mut Writer,
        file: &Path,
        questions: u32,
        stage: &str,
    ) -> Test {
        writer
            .commit(Batch::new(
                "intent".parse()?,
                "attempt A: target revision 7",
            ))
            .await?;
        stop_at("intent", stage);
        self.entered += 1;
        for n in 0..questions {
            writer
                .commit(Batch::new(
                    format!("question-{n}").parse()?,
                    format!("ask A/{n}"),
                ))
                .await?;
            stop_at("question", stage);
            // A refusal to persist propagates to the Plugin before AllowOnce.
            writer
                .commit(Batch::new(
                    format!("decision-{n}").parse()?,
                    format!("allow once A/{n}"),
                ))
                .await?;
            stop_at("decision", stage);
            self.released += 1;
        }
        let resource_path = file.with_extension("resource");
        let mut resource = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&resource_path)
            .map_err(|err| io_err("open", resource_path.display(), &err))?;
        resource
            .write_all(b"x")
            .map_err(|err| io_err("write", resource_path.display(), &err))?;
        resource
            .sync_all()
            .map_err(|err| io_err("sync", resource_path.display(), &err))?;
        stop_at("effect", stage);
        writer
            .commit(Batch::new("result".parse()?, "A confirmed"))
            .await?;
        stop_at("result", stage);
        let mut final_batch = Batch::new("final".parse()?, "reply");
        final_batch.private = Some("private input + reply".into());
        final_batch.snapshot = Some("reply".into());
        final_batch.terminal = Some("completed".into());
        writer.commit(final_batch).await?;
        stop_at("terminal", stage);
        Ok(())
    }
}

#[tokio::test]
async fn child() -> Test {
    let Some(file) = env::var_os("JOURNAL_FIXTURE") else {
        // lint-allow(test-cannot-fail): subprocess entry point invoked with JOURNAL_FIXTURE set
        return Ok(());
    };
    let path = Path::new(&file);
    let stage = env::var("JOURNAL_STOP")?;
    let j = Journal::open_or_create(path).await?;
    if stage == "compete" {
        let Begin::Existing(run) = j
            .begin("first".parse()?, "turn".parse()?, "private input")
            .await?
        else {
            panic!("lost admission")
        };
        assert!(matches!(j.resume(run).await,Err(Error::Busy(id)) if id==run));
        let mut second = admit(&j, "second").await?;
        second
            .commit(Batch::new("intent".parse()?, "independent"))
            .await?;
        return Ok(());
    }
    let mut writer = admit(&j, "first").await?;
    stop_at("input", &stage);
    Plugin::default().call(&mut writer, path, 2, &stage).await
}

fn worker(file: &Path, stage: &str) -> Test<Command> {
    let exe = env::current_exe().map_err(|err| io_err("locate", "current test binary", &err))?;
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "child", "--nocapture"])
        .env("JOURNAL_FIXTURE", file)
        .env("JOURNAL_STOP", stage);
    Ok(cmd)
}

fn kill_at(file: &Path, stage: &str) -> Test {
    let mut process = worker(file, stage)?
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| io_err("spawn child for", stage, &err))?;
    let stdout = process.stdout.take().ok_or("child pipe")?;
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|err| io_err("read child output for", stage, &err))?;
        if line.contains("READY") {
            process
                .kill()
                .map_err(|err| io_err("kill child for", stage, &err))?;
            let status = process
                .wait()
                .map_err(|err| io_err("wait for child", stage, &err))?;
            assert!(!status.success());
            return Ok(());
        }
    }
    let status = process
        .wait()
        .map_err(|err| io_err("wait for child", stage, &err))?;
    Err(format!("child stopped before {stage}: {status}").into())
}

#[tokio::test]
async fn competing_process_and_independent_chat() -> Test {
    let file = Store::new("race")?;
    let j = Journal::open_or_create(&file.0).await?;
    let mut writer = admit(&j, "first").await?;
    let status = worker(&file.0, "compete")?
        .status()
        .map_err(|err| io_err("run child for", "compete", &err))?;
    assert!(status.success());
    writer
        .commit(Batch::new("intent".parse()?, "owned"))
        .await?;
    let ids = j.unfinished().await?;
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], writer.run());
    j.resume(ids[1]).await?;
    Ok(())
}

#[tokio::test]
async fn kill_and_reopen_at_each_barrier() -> Test {
    for stage in [
        "input", "intent", "question", "decision", "effect", "result", "terminal",
    ] {
        let file = Store::new(stage)?;
        kill_at(&file.0, stage)?;
        let changed = matches!(stage, "effect" | "result" | "terminal");
        for _ in 0..2 {
            let journal = Journal::open_existing(&file.0).await?;
            let status = journal
                .status("first".parse()?, "turn".parse()?)
                .await?
                .ok_or("missing submission")?;
            let run = status.run;
            let recovery = journal.recover(run).await?;
            assert_eq!(recovery.submission, "turn".parse()?);
            assert_eq!(recovery.input, "private input");
            let page = journal
                .read("first".parse()?, None, NonZeroU32::MAX)
                .await?;
            if stage == "terminal" {
                assert_eq!(status.terminal.as_deref(), Some("completed"));
                assert_eq!(recovery.private.as_deref(), Some("private input + reply"));
                assert_eq!(page.snapshot.ok_or("missing snapshot")?.value, "reply");
                assert!(page.facts.is_empty());
                assert!(journal.receipt(run, "final".parse()?).await?.is_some());
                assert!(matches!(journal.resume(run).await,Err(Error::Ended(id)) if id==run));
                continue;
            }
            assert_eq!(journal.unfinished().await?, [run]);
            let mut pending = Vec::new();
            let mut questions = Vec::new();
            for fact in &page.facts {
                match fact.value.as_str() {
                    "attempt A: target revision 7" => pending.push("A"),
                    "A confirmed" => pending.clear(),
                    ask if ask.starts_with("ask ") => questions.push(ask),
                    answer if answer.starts_with("allow once ") => {
                        questions.pop().ok_or("unmatched decision")?;
                    }
                    _ => return Err("unexpected transient data".into()),
                }
            }
            assert_eq!(
                pending.len(),
                usize::from(!matches!(stage, "input" | "result"))
            );
            // Pending questions expire; replay never releases a grant.
            assert_eq!(questions.len(), usize::from(stage == "question"));
            if stage == "result" {
                let cursor = journal
                    .receipt(run, "decision-1".parse()?)
                    .await?
                    .ok_or("decision")?
                    .last;
                let result = journal
                    .read("first".parse()?, Some(cursor), NonZeroU32::MAX)
                    .await?;
                assert_eq!(result.facts.len(), 1);
                assert_eq!(result.facts[0].value, "A confirmed");
                assert!(
                    journal
                        .read("first".parse()?, Some(result.next), NonZeroU32::MAX)
                        .await?
                        .facts
                        .is_empty()
                );
            }
        }
        let resource = file.0.with_extension("resource");
        assert_eq!(resource.exists(), changed);
        if changed {
            let bytes =
                fs::read(&resource).map_err(|err| io_err("read", resource.display(), &err))?;
            assert_eq!(bytes, b"x");
        }
        if stage == "effect" {
            let journal = Journal::open_existing(&file.0).await?;
            let mut writer = journal.resume(journal.unfinished().await?[0]).await?;
            let mut reconciled = Batch::new("review".parse()?, "A manually confirmed");
            reconciled.terminal = Some("reconciled".into());
            writer.commit(reconciled).await?;
            assert!(journal.unfinished().await?.is_empty());
        }
    }
    Ok(())
}

#[tokio::test]
async fn persistence_failure_stops_invocation_or_approval() -> Test {
    for token in ["intent", "decision-0", "decision-1"] {
        let file = Store::new(token)?;
        let journal = Journal::open_or_create(&file.0).await?;
        let mut writer = admit(&journal, "first").await?;
        let db = rusqlite::Connection::open(&file.0)?;
        db.execute_batch(&format!("CREATE TRIGGER refuse BEFORE INSERT ON batches WHEN NEW.token='{token}' BEGIN SELECT RAISE(ABORT,'injected'); END;"))?;
        let mut plugin = Plugin::default();
        assert!(plugin.call(&mut writer, &file.0, 2, "").await.is_err());
        assert_eq!(plugin.entered, u32::from(token != "intent"));
        assert_eq!(plugin.released, u32::from(token == "decision-1"));
        assert!(!file.0.with_extension("resource").exists());
        assert!(
            journal
                .receipt(writer.run(), token.parse()?)
                .await?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn repeated_submission_and_frozen_pages() -> Test {
    let journal = Journal::memory().await?;
    let mut writer = admit(&journal, "first").await?;
    let run = writer.run();
    let stream = || "first".parse();
    assert!(
        matches!(journal.begin(stream()?,"turn".parse()?,"changed").await,Err(Error::Conflict(id)) if id==run)
    );
    assert!(
        matches!(journal.begin(stream()?,"next".parse()?,"queued").await,Err(Error::Unfinished(id)) if id==run)
    );
    assert!(matches!(journal.resume(run).await, Err(Error::Busy(_))));
    let mut batch = Batch::new("one".parse()?, "a");
    batch.push("b");
    batch.push("c");
    batch.private = Some("secret".into());
    let original = writer.commit(batch.clone()).await?;
    let page = journal.read(stream()?, None, NonZeroU32::MIN).await?;
    assert_eq!(page.high_water, original.last);
    let mut final_batch = Batch::new("two".parse()?, "d");
    final_batch.snapshot = Some("abcd".into());
    final_batch.terminal = Some("cancelled".into());
    let end = writer.commit(final_batch.clone()).await?;
    assert_eq!(writer.commit(final_batch).await?, end);
    assert_eq!(writer.commit(batch.clone()).await?, original);
    batch.private = None;
    assert!(matches!(
        writer.commit(batch).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        writer.commit(Batch::new("three".parse()?, "extra")).await,
        Err(Error::Ended(_))
    ));
    assert!(
        matches!(journal.begin(stream()?,"turn".parse()?,"private input").await?,Begin::Existing(id) if id==run)
    );
    let cursor = serde_json::from_str(&serde_json::to_string(&page.next)?)?;
    let rest = journal
        .read(stream()?, Some(cursor), NonZeroU32::MAX)
        .await?;
    assert_eq!(rest.next, page.high_water);
    assert_eq!(
        rest.facts
            .iter()
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["b", "c"]
    );
    let latest = journal
        .read(stream()?, Some(rest.next), NonZeroU32::MAX)
        .await?;
    assert_eq!(latest.next, end.last);
    assert_eq!(latest.facts[0].value, "d");
    let reload = journal.read(stream()?, None, NonZeroU32::MIN).await?;
    assert_eq!(reload.snapshot.ok_or("snapshot")?.value, "abcd");
    let other = admit(&journal, "second").await?;
    assert!(matches!(
        journal
            .read("second".parse()?, Some(latest.next), NonZeroU32::MIN)
            .await,
        Err(Error::Gap)
    ));
    drop(other);
    let replacement = Journal::memory().await?;
    let mut next = admit(&replacement, "first").await?;
    next.commit(Batch::new("one".parse()?, "other")).await?;
    assert!(matches!(
        replacement
            .read(stream()?, Some(original.first), NonZeroU32::MIN)
            .await,
        Err(Error::Gap)
    ));
    assert!(serde_json::from_str::<runvil_journal::RunId>("-1").is_err());
    assert!(serde_json::from_str::<runvil_journal::BatchId>("\" \"").is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoint_is_independent_and_gaps_require_reload() -> Test {
    let file = Store::new("checkpoint")?;
    assert!(matches!(
        Journal::open_existing(&file.0).await,
        Err(Error::File(_))
    ));
    let journal = Journal::open_or_create(&file.0).await?;
    let mut writer = admit(&journal, "first").await?;
    let db = rusqlite::Connection::open(&file.0)?;
    db.execute_batch("BEGIN; SELECT * FROM streams")?;
    let mut intent = Batch::new("one".parse()?, "a");
    intent.push("b");
    let first = writer.commit(intent.clone()).await?;
    assert!(matches!(
        journal.checkpoint().await,
        Err(Error::CheckpointBusy)
    ));
    let reader = Journal::open_read_only(&file.0).await?;
    assert_eq!(
        reader.receipt(writer.run(), "one".parse()?).await?,
        Some(first.clone())
    );
    db.execute_batch("COMMIT")?;
    journal.checkpoint().await?;
    db.execute_batch("UPDATE runs SET epoch=epoch+1")?;
    assert_eq!(writer.commit(intent).await?, first);
    assert!(matches!(
        writer.commit(Batch::new("two".parse()?, "c")).await,
        Err(Error::Stale(_))
    ));
    let run = writer.run();
    drop(writer);
    let mut next = journal.resume(run).await?;
    let mut update = Batch::new("two".parse()?, "c");
    update.snapshot = Some("abc".into());
    next.commit(update).await?;
    db.execute_batch("DELETE FROM facts WHERE pos=2")?;
    assert!(matches!(
        reader
            .read("first".parse()?, Some(first.first), NonZeroU32::MAX)
            .await,
        Err(Error::Gap)
    ));
    assert_eq!(
        reader
            .read("first".parse()?, None, NonZeroU32::MIN)
            .await?
            .snapshot
            .ok_or("fresh")?
            .value,
        "abc"
    );
    db.execute_batch("UPDATE runs SET submission=''; DROP TABLE facts")?;
    assert!(matches!(journal.recover(run).await, Err(Error::InvalidId)));
    assert!(matches!(
        Journal::open_or_create(&file.0).await,
        Err(Error::Corrupt(_))
    ));
    Ok(())
}

#[tokio::test]
async fn zero_one_and_many_approvals() -> Test {
    for count in 0..=2 {
        let file = Store::new("approval")?;
        let journal = Journal::open_or_create(&file.0).await?;
        let mut writer = admit(&journal, "first").await?;
        let mut plugin = Plugin::default();
        plugin.call(&mut writer, &file.0, count, "").await?;
        assert_eq!((plugin.entered, plugin.released), (1, count));
    }
    Ok(())
}

#[tokio::test]
async fn measure_full_sync_turn_trace() -> Test {
    let file = Store::new("timing")?;
    let journal = Journal::open_or_create(&file.0).await?;
    let mut timings = Vec::new();
    let start = Instant::now();
    for turn in 0..20 {
        let Begin::New(mut writer) = journal
            .begin("chat".parse()?, format!("turn-{turn}").parse()?, "input")
            .await?
        else {
            panic!("duplicate")
        };
        for fact in ["intent", "question", "decision", "result", "reply"] {
            let mut batch = Batch::new(fact.parse()?, fact);
            if fact == "reply" {
                batch.push("usage");
                batch.snapshot = Some("s".repeat(2048));
                batch.private = Some("h".repeat(4096));
                batch.terminal = Some("done".into());
            }
            let before = Instant::now();
            writer.commit(batch).await?;
            timings.push(before.elapsed());
        }
    }
    let elapsed = start.elapsed();
    timings.sort_unstable();
    eprintln!(
        "100 FULL batch commits plus 20 admissions in {elapsed:?}: {:.1} batches/s, p50 {:?}, p95 {:?}",
        100.0 / elapsed.as_secs_f64(),
        timings[49],
        timings[94]
    );
    Ok(())
}

#[test]
fn resolved_consumer_dependencies_are_independent() -> Test {
    let tree = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--locked",
            "--offline",
            "-p",
            "runvil-journal",
            "-e",
            "normal,build,dev",
            "--prefix",
            "none",
        ])
        .output()
        .map_err(|err| io_err("run", "cargo tree", &err))?;
    assert!(
        tree.status.success(),
        "{}",
        String::from_utf8_lossy(&tree.stderr)
    );
    for line in String::from_utf8(tree.stdout)?.lines() {
        if let Some(name) = line.split_whitespace().next() {
            assert!(
                !name.starts_with("harness-")
                    && (!name.starts_with("runvil-") || name == "runvil-journal"),
                "unexpected dependency {line}"
            );
        }
    }
    Ok(())
}
