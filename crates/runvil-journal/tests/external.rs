//! A backend implementing only the public core, even with SQLite disabled.

use runvil_journal::{
    Batch, Cursor, Entry, Error, Head, Journal, Position, Result, Revision, RunId, RunView,
    RunWriter,
};
use std::{
    ops::Range,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone)]
struct Record(Head, Vec<Entry>);

#[derive(Default)]
struct Backend(Arc<Mutex<Vec<Record>>>);

struct Writer(RunId, Arc<Mutex<Vec<Record>>>);

fn lock(data: &Mutex<Vec<Record>>) -> Result<MutexGuard<'_, Vec<Record>>> {
    data.lock().map_err(|_| Error::Storage {
        run: None,
        source: Box::new(std::io::Error::other("interrupted backend")),
    })
}

fn index(id: RunId) -> Result<usize> {
    usize::try_from(id.get() - 1).map_err(|_| Error::Unknown(id))
}

impl Journal for Backend {
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>> {
        let mut records = lock(&self.0)?;
        let id = RunId::try_from(
            i64::try_from(records.len() + 1).map_err(|_| Error::Invalid("too many runs".into()))?,
        )?;
        records.push(Record(
            Head {
                id,
                end: Position(0),
                input: input.to_owned(),
                state: None,
                terminal: None,
            },
            Vec::new(),
        ));
        Ok(Box::new(Writer(id, self.0.clone())))
    }

    fn snapshot(&self, run: RunId) -> Result<Box<dyn RunView + '_>> {
        let record = lock(&self.0)?
            .get(index(run)?)
            .cloned()
            .ok_or(Error::Unknown(run))?;
        Ok(Box::new(record))
    }
}

impl RunWriter for Writer {
    fn id(&self) -> RunId {
        self.0
    }

    fn commit(&mut self, batch: &Batch) -> Result<Position> {
        let mut records = lock(&self.1)?;
        let Record(head, entries) = &mut records[index(self.0)?];
        if head.terminal.is_some() {
            return Err(Error::Ended(self.0));
        }
        if batch == &Batch::default() {
            return Err(Error::Invalid("empty commit".into()));
        }
        entries.extend_from_slice(&batch.entries);
        if batch.state.is_some() {
            head.state.clone_from(&batch.state);
        }
        head.terminal.clone_from(&batch.terminal);
        head.end = Position(entries.len() as u64);
        Ok(head.end)
    }
}

impl RunView for Record {
    fn head(&self) -> &Head {
        &self.0
    }

    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>> {
        let invalid = || Error::Invalid("invalid range".into());
        let start = usize::try_from(range.start.0).map_err(|_| invalid())?;
        let end = usize::try_from(range.end.0).map_err(|_| invalid())?;
        Ok(self.1.get(start..end).ok_or_else(invalid)?.to_vec())
    }
}

fn exercise(journal: &dyn Journal) -> Result<()> {
    let mut writer = journal.start("private input")?;
    let run = writer.id();
    assert_eq!(RunId::try_from(run.get())?, run);
    assert!(matches!(
        writer.commit(&Batch::default()),
        Err(Error::Invalid(_))
    ));
    let state = Batch {
        state: Some("ready".into()),
        ..Batch::default()
    };
    assert_eq!(writer.commit(&state)?, Position(0));
    let snapshot = journal.snapshot(run)?;
    let end = Batch {
        entries: ["a", "b"]
            .map(|body| Entry {
                kind: "value".into(),
                body: body.into(),
            })
            .into(),
        terminal: Some("done".into()),
        ..Batch::default()
    };
    assert_eq!(writer.commit(&end)?, Position(2));
    assert!(matches!(writer.commit(&state),Err(Error::Ended(id)) if id==run));
    assert_eq!(snapshot.head().end, Position(0));
    assert!(snapshot.head().terminal.is_none());
    assert!(snapshot.entries(Position(0)..Position(1)).is_err());
    let updated = journal.snapshot(run)?;
    assert_eq!(updated.head().input, "private input");
    assert_eq!(updated.head().state, state.state);
    assert_eq!(updated.head().terminal, end.terminal);
    assert_eq!(updated.entries(Position(0)..Position(2))?, end.entries);
    assert_eq!(updated.entries(Position(1)..Position(2))?, end.entries[1..]);
    assert!(updated.entries(Position(2)..Position(1)).is_err());
    Ok(())
}

#[test]
fn external_implementation_and_checked_tokens() -> Result<()> {
    let journal: Box<dyn Journal> = Box::new(Backend::default());
    exercise(&*journal)?;
    assert!(RunId::try_from(0).is_err());
    assert!(RunId::try_from(-1).is_err());
    assert!(Cursor::try_from(Vec::new()).is_err());
    assert!(Revision::try_from(Vec::new()).is_err());
    let token = vec![1, 2, 3];
    assert_eq!(Cursor::try_from(token.clone())?.as_ref(), token);
    assert_eq!(Revision::try_from(token.clone())?.as_ref(), token);
    Ok(())
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_implements_the_same_contract() -> Result<()> {
    exercise(&runvil_journal::SqliteJournal::memory()?)
}

#[test]
fn reader_handles_do_not_grant_recovery_or_recording() {
    use runvil_journal::{ArchiveReader, StreamReader};

    // If a reader gains Journal as a supertrait, both markers match and
    // the compiler can no longer infer the unique implementation.
    trait Restricted<Marker> {
        fn check() {}
    }
    struct Privileged;
    impl<T: ?Sized> Restricted<()> for T {}
    impl<T: Journal + ?Sized> Restricted<Privileged> for T {}

    <dyn StreamReader as Restricted<_>>::check();
    <dyn ArchiveReader as Restricted<_>>::check();
}

#[test]
fn external_archive_reader_inherits_default_unfinished_runs() -> Result<()> {
    use runvil_journal::{ArchiveInfo, ArchiveReader, ArchiveView};

    struct ExternalArchives(Vec<ArchiveInfo>);

    impl ArchiveReader for ExternalArchives {
        fn runs(&self) -> Result<Vec<ArchiveInfo>> {
            Ok(self.0.clone())
        }

        fn archive(&self, run: RunId) -> Result<Box<dyn ArchiveView + '_>> {
            Err(Error::Unknown(run))
        }
    }

    let rev = Revision::try_from(vec![7_u8])?;
    let item = |id: i64, finished: bool| -> Result<ArchiveInfo> {
        Ok(ArchiveInfo {
            id: RunId::try_from(id)?,
            revision: rev.clone(),
            parent: None,
            end: Position(0),
            summary: format!("run-{id}"),
            finished,
        })
    };
    let reader = ExternalArchives(vec![
        item(1, true)?,
        item(2, false)?,
        item(3, true)?,
        item(4, false)?,
    ]);
    let unfinished = reader.unfinished_runs()?;
    assert_eq!(
        unfinished
            .iter()
            .map(|info| info.id.get())
            .collect::<Vec<_>>(),
        [2, 4]
    );
    Ok(())
}
