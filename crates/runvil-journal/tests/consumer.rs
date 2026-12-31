//! Independent Host. Only the Plugin touches the external resource.
#![cfg(feature = "sqlite")]
use runvil_journal::{
    Admission, Error, Journal, SqliteJournal, StreamBatch, StreamJournal, StreamWriter,
};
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
fn admit(j: &dyn StreamJournal, name: &str) -> Test<Box<StreamWriter>> {
    let Admission::New(writer) = j.admit(&name.parse()?, &"turn".parse()?, "private input")? else {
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
    fn call(
        &mut self,
        writer: &mut StreamWriter,
        file: &Path,
        questions: u32,
        stage: &str,
    ) -> Test {
        writer.commit(&StreamBatch::new(
            "intent".parse()?,
            "attempt A: target revision 7",
        ))?;
        stop_at("intent", stage);
        self.entered += 1;
        for n in 0..questions {
            writer.commit(&StreamBatch::new(
                format!("question-{n}").parse()?,
                format!("ask A/{n}"),
            ))?;
            stop_at("question", stage);
            // A refusal to persist propagates to the Plugin before AllowOnce.
            writer.commit(&StreamBatch::new(
                format!("decision-{n}").parse()?,
                format!("allow once A/{n}"),
            ))?;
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
        writer.commit(&StreamBatch::new("result".parse()?, "A confirmed"))?;
        stop_at("result", stage);
        let mut final_batch = StreamBatch::new("final".parse()?, "reply");
        final_batch.private = Some("private input + reply".into());
        final_batch.snapshot = Some("reply".into());
        final_batch.terminal = Some("completed".into());
        writer.commit(&final_batch)?;
        stop_at("terminal", stage);
        Ok(())
    }
}

#[test]
fn child() -> Test {
    let Some(file) = env::var_os("JOURNAL_FIXTURE") else {
        return Ok(());
    };
    let path = Path::new(&file);
    let stage = env::var("JOURNAL_STOP")?;
    let j = SqliteJournal::open_or_create(path)?;
    if stage == "compete" {
        let Admission::Existing(run) =
            j.admit(&"first".parse()?, &"turn".parse()?, "private input")?
        else {
            panic!("lost admission")
        };
        assert!(matches!(j.resume(run),Err(Error::Busy(Some(id))) if id==run));
        let mut second = admit(&j, "second")?;
        second.commit(&StreamBatch::new("intent".parse()?, "independent"))?;
        return Ok(());
    }
    let mut writer = admit(&j, "first")?;
    stop_at("input", &stage);
    Plugin::default().call(&mut *writer, path, 2, &stage)
}

fn worker(file: &Path, stage: &str) -> Test<Command> {
    let exe = env::current_exe().map_err(|err| io_err("locate", "current test binary", &err))?;
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "child", "--nocapture"])
        .env("JOURNAL_FIXTURE", file)
        .env("JOURNAL_STOP", stage);
    Ok(cmd)
}

struct ParkedChild(Option<process::Child>);

impl ParkedChild {
    fn spawn(file: &Path, stage: &str) -> Test<Self> {
        let mut process = worker(file, stage)?
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|err| io_err("spawn child for", stage, &err))?;
        let stdout = process.stdout.take().ok_or("child pipe")?;
        for line in BufReader::new(stdout).lines() {
            let line = line.map_err(|err| io_err("read child output for", stage, &err))?;
            if line.contains("READY") {
                return Ok(Self(Some(process)));
            }
        }
        let status = process
            .wait()
            .map_err(|err| io_err("wait for child", stage, &err))?;
        Err(format!("child stopped before {stage}: {status}").into())
    }

    fn kill(&mut self, stage: &str) -> Test {
        if let Some(mut process) = self.0.take() {
            process
                .kill()
                .map_err(|err| io_err("kill child for", stage, &err))?;
            let status = process
                .wait()
                .map_err(|err| io_err("wait for child", stage, &err))?;
            assert!(!status.success());
        }
        Ok(())
    }
}

impl Drop for ParkedChild {
    fn drop(&mut self) {
        if let Some(mut process) = self.0.take() {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

fn kill_at(file: &Path, stage: &str) -> Test {
    ParkedChild::spawn(file, stage)?.kill(stage)
}

#[test]
fn inspector_first_live_wal_never_yields_unwritable_journal() -> Test {
    let file = Store::new("inspector-wal")?;
    let mut child = ParkedChild::spawn(&file.0, "intent")?;
    let mut inspector = Some(SqliteJournal::open_read_only(&file.0)?);
    let writable = match SqliteJournal::open_existing(&file.0) {
        Ok(writable) => writable,
        Err(Error::Busy(None)) => {
            assert!(matches!(
                SqliteJournal::open_or_create(&file.0),
                Err(Error::Busy(None))
            ));
            inspector.take();
            SqliteJournal::open_existing(&file.0)?
        }
        Err(other) => return Err(format!("unexpected open error: {other}").into()),
    };
    let mut writer = writable.start("after inspector")?;
    writer.commit(&runvil_journal::Batch {
        state: Some("committed".into()),
        ..runvil_journal::Batch::default()
    })?;
    let mut stream_writer = admit(&writable, "second")?;
    stream_writer.commit(&StreamBatch::new("intent".parse()?, "after inspector"))?;
    drop((stream_writer, writer, writable, inspector));
    child.kill("intent")?;
    Ok(())
}

#[test]
fn competing_process_and_independent_chat() -> Test {
    let file = Store::new("race")?;
    let j = SqliteJournal::open_or_create(&file.0)?;
    let mut writer = admit(&j, "first")?;
    let status = worker(&file.0, "compete")?
        .status()
        .map_err(|err| io_err("run child for", "compete", &err))?;
    assert!(status.success());
    writer.commit(&StreamBatch::new("intent".parse()?, "owned"))?;
    assert_eq!(j.unfinished(&"first".parse()?)?, [writer.id()]);
    let ids = j.unfinished(&"second".parse()?)?;
    assert_eq!(ids.len(), 1);
    j.resume(ids[0])?;
    Ok(())
}

#[test]
fn kill_and_reopen_at_each_barrier() -> Test {
    let stream = "first".parse()?;
    for stage in [
        "input", "intent", "question", "decision", "effect", "result", "terminal",
    ] {
        let file = Store::new(stage)?;
        kill_at(&file.0, stage)?;
        let changed = matches!(stage, "effect" | "result" | "terminal");
        for _ in 0..2 {
            let journal = SqliteJournal::open_existing(&file.0)?;
            let status = journal
                .status(&stream, &"turn".parse()?)?
                .ok_or("missing submission")?;
            let run = status.run;
            let recovery = journal.snapshot(run)?.head().clone();
            assert_eq!(recovery.input, "private input");
            let reader = journal.reader(&stream)?;
            let page = reader.read(None, NonZeroU32::MAX)?;
            if stage == "terminal" {
                assert_eq!(status.terminal.as_deref(), Some("completed"));
                assert_eq!(recovery.state.as_deref(), Some("private input + reply"));
                assert_eq!(page.snapshot.ok_or("missing snapshot")?.value, "reply");
                assert!(page.facts.is_empty());
                assert!(journal.receipt(run, &"final".parse()?)?.is_some());
                assert!(matches!(journal.resume(run),Err(Error::Ended(id)) if id==run));
                continue;
            }
            assert_eq!(journal.unfinished(&stream)?, [run]);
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
                    .receipt(run, &"decision-1".parse()?)?
                    .ok_or("decision")?
                    .last;
                let result = reader.read(Some(&cursor), NonZeroU32::MAX)?;
                assert_eq!(result.facts.len(), 1);
                assert_eq!(result.facts[0].value, "A confirmed");
                assert!(
                    reader
                        .read(Some(&result.next), NonZeroU32::MAX)?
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
            let journal = SqliteJournal::open_existing(&file.0)?;
            let mut writer = journal.resume(journal.unfinished(&stream)?[0])?;
            let mut reconciled = StreamBatch::new("review".parse()?, "A manually confirmed");
            reconciled.terminal = Some("reconciled".into());
            writer.commit(&reconciled)?;
            assert!(journal.unfinished(&stream)?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn persistence_failure_stops_invocation_or_approval() -> Test {
    for token in ["intent", "decision-0", "decision-1"] {
        let file = Store::new(token)?;
        let journal = SqliteJournal::open_or_create(&file.0)?;
        let mut writer = admit(&journal, "first")?;
        let db = rusqlite::Connection::open(&file.0)?;
        db.execute_batch(&format!("CREATE TRIGGER refuse BEFORE INSERT ON batches WHEN NEW.token='{token}' BEGIN SELECT RAISE(ABORT,'injected'); END;"))?;
        let mut plugin = Plugin::default();
        assert!(plugin.call(&mut *writer, &file.0, 2, "").is_err());
        assert_eq!(plugin.entered, u32::from(token != "intent"));
        assert_eq!(plugin.released, u32::from(token == "decision-1"));
        assert!(!file.0.with_extension("resource").exists());
        assert!(journal.receipt(writer.id(), &token.parse()?)?.is_none());
    }
    Ok(())
}

#[test]
fn repeated_submission_and_frozen_pages() -> Test {
    let journal = SqliteJournal::memory()?;
    let mut writer = admit(&journal, "first")?;
    let run = writer.id();
    let stream = "first".parse()?;
    let reader = journal.reader(&stream)?;
    assert!(
        matches!(journal.admit(&stream,&"turn".parse()?,"changed"),Err(Error::Conflict(id)) if id==run)
    );
    assert!(
        matches!(journal.admit(&stream,&"next".parse()?,"queued"),Err(Error::Unfinished(id)) if id==run)
    );
    assert!(matches!(journal.resume(run), Err(Error::Busy(_))));
    let mut batch = StreamBatch::new("one".parse()?, "a");
    batch.push("b");
    batch.push("c");
    batch.private = Some("secret".into());
    let original = writer.commit(&batch)?;
    let page = reader.read(None, NonZeroU32::MIN)?;
    assert_eq!(page.facts[0].value, "a");
    assert!(page.snapshot.is_none());
    assert_eq!(
        journal.snapshot(run)?.head().state.as_deref(),
        Some("secret")
    );
    assert_eq!(page.high_water, original.last);
    let mut final_batch = StreamBatch::new("two".parse()?, "d");
    final_batch.snapshot = Some("abcd".into());
    final_batch.terminal = Some("cancelled".into());
    let end = writer.commit(&final_batch)?;
    assert_eq!(writer.commit(&final_batch)?, end);
    assert_eq!(writer.commit(&batch)?, original);
    batch.private = None;
    assert!(matches!(writer.commit(&batch), Err(Error::Conflict(_))));
    assert!(matches!(
        writer.commit(&StreamBatch::new("three".parse()?, "extra")),
        Err(Error::Ended(_))
    ));
    assert!(
        matches!(journal.admit(&stream,&"turn".parse()?,"private input")?,Admission::Existing(id) if id==run)
    );
    let cursor = serde_json::from_str(&serde_json::to_string(&page.next)?)?;
    let rest = reader.read(Some(&cursor), NonZeroU32::MAX)?;
    assert_eq!(rest.next, page.high_water);
    assert_eq!(
        rest.facts
            .iter()
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["b", "c"]
    );
    let latest = reader.read(Some(&rest.next), NonZeroU32::MAX)?;
    assert_eq!(latest.next, end.last);
    assert_eq!(latest.facts[0].value, "d");
    let reload = reader.read(None, NonZeroU32::MIN)?;
    assert_eq!(reload.snapshot.ok_or("snapshot")?.value, "abcd");
    let other = admit(&journal, "second")?;
    assert!(matches!(
        journal
            .reader(&"second".parse()?)?
            .read(Some(&latest.next), NonZeroU32::MIN),
        Err(Error::Gap)
    ));
    drop(other);
    let replacement = SqliteJournal::memory()?;
    let mut next = admit(&replacement, "first")?;
    next.commit(&StreamBatch::new("one".parse()?, "other"))?;
    assert!(matches!(
        replacement
            .reader(&stream)?
            .read(Some(&original.first), NonZeroU32::MIN),
        Err(Error::Gap)
    ));
    assert!(serde_json::from_str::<runvil_journal::RunId>("-1").is_err());
    assert!(serde_json::from_str::<runvil_journal::BatchId>("\" \"").is_err());
    Ok(())
}

#[test]
fn checkpoint_is_independent_and_gaps_require_reload() -> Test {
    let file = Store::new("checkpoint")?;
    assert!(matches!(
        SqliteJournal::open_existing(&file.0),
        Err(Error::Storage { .. })
    ));
    let journal = SqliteJournal::open_or_create(&file.0)?;
    let mut writer = admit(&journal, "first")?;
    let db = rusqlite::Connection::open(&file.0)?;
    db.execute_batch("BEGIN; SELECT * FROM streams")?;
    let mut intent = StreamBatch::new("one".parse()?, "a");
    intent.push("b");
    let first = writer.commit(&intent)?;
    assert!(matches!(journal.checkpoint(), Err(Error::Busy(None))));
    let reader = journal.reader(&"first".parse()?)?;
    assert_eq!(
        journal.receipt(writer.id(), &intent.id)?,
        Some(first.clone())
    );
    db.execute_batch("COMMIT")?;
    journal.checkpoint()?;
    db.execute_batch("UPDATE runs SET epoch=epoch+1")?;
    assert_eq!(writer.commit(&intent)?, first);
    assert!(matches!(
        writer.commit(&StreamBatch::new("two".parse()?, "c")),
        Err(Error::Changed(_))
    ));
    let run = writer.id();
    drop(writer);
    let mut next = journal.resume(run)?;
    let mut update = StreamBatch::new("two".parse()?, "c");
    update.snapshot = Some("abc".into());
    next.commit(&update)?;
    db.execute_batch("DELETE FROM facts WHERE pos=2")?;
    assert!(matches!(
        reader.read(Some(&first.first), NonZeroU32::MAX),
        Err(Error::Gap)
    ));
    assert_eq!(
        reader
            .read(None, NonZeroU32::MIN)?
            .snapshot
            .ok_or("fresh")?
            .value,
        "abc"
    );
    db.execute_batch("DROP TABLE facts")?;
    assert!(matches!(
        SqliteJournal::open_or_create(&file.0),
        Err(Error::Corrupt(_))
    ));
    Ok(())
}

#[test]
fn zero_one_and_many_approvals() -> Test {
    for count in 0..=2 {
        let file = Store::new("approval")?;
        let journal = SqliteJournal::open_or_create(&file.0)?;
        let mut writer = admit(&journal, "first")?;
        let mut plugin = Plugin::default();
        plugin.call(&mut *writer, &file.0, count, "")?;
        assert_eq!((plugin.entered, plugin.released), (1, count));
    }
    Ok(())
}

#[test]
fn measure_full_sync_turn_trace() -> Test {
    let file = Store::new("timing")?;
    let journal = SqliteJournal::open_or_create(&file.0)?;
    let mut timings = Vec::new();
    let start = Instant::now();
    for turn in 0..20 {
        let Admission::New(mut writer) =
            journal.admit(&"chat".parse()?, &format!("turn-{turn}").parse()?, "input")?
        else {
            panic!("duplicate")
        };
        for fact in ["intent", "question", "decision", "result", "reply"] {
            let mut batch = StreamBatch::new(fact.parse()?, fact);
            if fact == "reply" {
                batch.push("usage");
                batch.snapshot = Some("s".repeat(2048));
                batch.private = Some("h".repeat(4096));
                batch.terminal = Some("done".into());
            }
            let before = Instant::now();
            writer.commit(&batch)?;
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
                    && name != "tokio"
                    && name != "journal-storage"
                    && (!name.starts_with("runvil-") || name == "runvil-journal"),
                "unexpected dependency {line}"
            );
        }
    }
    Ok(())
}

#[test]
fn filesystem_failures_preserve_os_error_and_path_context() -> Test {
    use runvil_journal::{ForkJournal as _, Origin};

    fn io_cause(err: &dyn std::error::Error) -> Option<&std::io::Error> {
        std::iter::successors(err.source(), |cause| (*cause).source())
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
    }

    let store = Store::new("os-error")?;
    let journal = SqliteJournal::open_or_create(&store.0)?;
    let lock_dir = PathBuf::from(format!("{}-lck", store.0.display()));
    fs::create_dir(&lock_dir).map_err(|err| io_err("create lock dir", lock_dir.display(), &err))?;

    let Err(err @ Error::Storage { run: None, .. }) = journal.begin_archive(Origin::Root, "root")
    else {
        return Err("expected lock file storage error".into());
    };
    let rendered = err.to_string();
    assert!(
        rendered.contains("open lock file") && rendered.contains("turns.db-lck"),
        "expected lock operation and path in '{rendered}'"
    );
    let lock_io = io_cause(&err).ok_or("missing io::Error in lock error chain")?;
    assert!(
        lock_io.raw_os_error().is_some(),
        "expected raw_os_error on lock failure, got {lock_io:?}"
    );

    let missing = store
        .0
        .parent()
        .ok_or("missing parent")?
        .join("missing-turns.db");
    let Err(missing_err @ Error::Storage { run: None, .. }) =
        SqliteJournal::open_existing(&missing)
    else {
        return Err("expected missing journal storage error".into());
    };
    let missing_rendered = missing_err.to_string();
    assert!(
        missing_rendered.contains("resolve path") && missing_rendered.contains("missing-turns.db"),
        "expected resolve operation and path in '{missing_rendered}'"
    );
    let missing_io = io_cause(&missing_err).ok_or("missing io::Error in open_existing chain")?;
    assert!(
        missing_io.raw_os_error().is_some(),
        "expected raw_os_error on missing file, got {missing_io:?}"
    );
    Ok(())
}
