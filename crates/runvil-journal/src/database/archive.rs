//! Unkeyed recording and archive-specific changes share one publication path.

use super::{Error, Lease, Result, RunId, Sql, SqliteJournal, number, sql_number, view};
use crate::{
    AbandonGuard, ArchiveBatch, ArchiveWriter, Batch, ForkJournal, Journal, Origin, Position,
    Prefix, RunView, RunWriter,
};
use rusqlite::{Connection, OptionalExtension as _, params};

struct Writer {
    journal: SqliteJournal,
    id: RunId,
    end: Position,
    epoch: i64,
    pending: Option<Prefix>,
    lease: Option<Lease>,
}

impl Journal for SqliteJournal {
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>> {
        self.write(None, |tx| {
            tx.execute("INSERT INTO runs(input) VALUES(?)", [input])?;
            let id = RunId::try_from(tx.last_insert_rowid())?;
            let writer = Writer::new(self, id, self.lease(Some(id))?, None);
            Ok(Box::new(writer) as Box<dyn RunWriter>)
        })
    }

    fn snapshot(&self, run: RunId) -> Result<Box<dyn RunView + '_>> {
        view::snapshot(self, run)
    }
}

impl ForkJournal for SqliteJournal {
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>> {
        let pending = match origin {
            Origin::Root => None,
            Origin::Fork(prefix) => Some(prefix),
        };
        let parent = pending.as_ref().map(|p| p.parent);
        let lease = super::operation(parent, || self.lease(None))?;
        self.write(None, |tx| {
            if let Some(prefix) = &pending {
                let id = prefix.parent;
                let (revision, size): (Vec<u8>, u64) = tx
                    .query_row(
                        "SELECT revision,size FROM archives JOIN runs ON id=run WHERE run=?",
                        [id.get()],
                        |r| Ok((r.get(0)?, number(r, 1)?)),
                    )
                    .optional()?
                    .ok_or(Error::Unknown(id))?;
                if revision != prefix.revision.as_ref() {
                    return Err(Error::Changed(id).into());
                }
                if prefix.end.0 > size {
                    return Err(
                        Error::Invalid(format!("prefix exceeds run {id:?} length {size}")).into(),
                    );
                }
            } else {
                reject_unfinished(tx, None)?;
            }
            tx.execute("INSERT INTO runs(input) VALUES(?)", [input])?;
            let id = RunId::try_from(tx.last_insert_rowid())?;
            // Only the live writer remembers the requested cut. A crash or
            // failure before verification leaves an independent empty history.
            tx.execute(
                "INSERT INTO archives(run,summary) VALUES(?,?)",
                params![id.get(), input],
            )?;
            let writer = Writer::new(self, id, lease, pending);
            Ok(Box::new(writer) as Box<dyn ArchiveWriter>)
        })
    }

    fn abandon(&self, run: RunId, guard: AbandonGuard, outcome: &str) -> Result<()> {
        // Keep the archive lease until COMMIT returns, including ambiguous I/O.
        let lease = super::operation(Some(run), || self.lease(None))?;
        self.write(Some(run), |tx| {
            let ended: bool = tx
                .query_row(
                    "SELECT terminal IS NOT NULL FROM archives JOIN runs ON id=run WHERE run=?",
                    [run.get()],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Error::Unknown(run))?;
            if ended {
                return Err(Error::Ended(run).into());
            }
            if guard == AbandonGuard::OnlyUnfinished {
                reject_unfinished(tx, Some(run))?;
            }
            tx.execute(
                "UPDATE runs SET terminal=?,epoch=epoch+1 WHERE id=?",
                params![outcome, run.get()],
            )?;
            update_summary(tx, run, Some(outcome))
        })?;
        drop(lease);
        Ok(())
    }
}

fn reject_unfinished(db: &Connection, except: Option<RunId>) -> Sql<()> {
    let other = db
        .query_row(
            "SELECT run FROM archives JOIN runs ON id=run
         WHERE terminal IS NULL AND run IS NOT ? ORDER BY run LIMIT 1",
            [except.map(RunId::get)],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    if let Some(other) = other {
        return Err(Error::Unfinished(other.try_into()?).into());
    }
    Ok(())
}

fn update_summary(db: &Connection, run: RunId, summary: Option<&str>) -> Sql<()> {
    if db
        .prepare_cached(
            "UPDATE archives SET revision=randomblob(16),summary=coalesce(?,summary) WHERE run=?",
        )?
        .execute(params![summary, run.get()])?
        != 1
    {
        return Err(Error::Unknown(run).into());
    }
    Ok(())
}

impl Writer {
    fn new(journal: &SqliteJournal, id: RunId, lease: Lease, pending: Option<Prefix>) -> Self {
        Self {
            journal: journal.clone(),
            id,
            end: Position(0),
            epoch: 1,
            pending,
            lease: Some(lease),
        }
    }

    fn apply(&mut self, batch: &Batch, archive: Option<&ArchiveBatch>) -> Result<Position> {
        if self.lease.is_none() {
            return Err(Error::Ended(self.id));
        }
        if batch.entries.is_empty()
            && batch.state.is_none()
            && batch.terminal.is_none()
            && archive.is_none_or(|a| {
                a.summary.is_none() && a.notes.is_empty() && a.attachments.is_empty()
            })
        {
            return Err(Error::Invalid("empty commit".into()));
        }
        if self.pending.is_some()
            && (!batch.entries.is_empty() || archive.is_some_and(|a| !a.notes.is_empty()))
        {
            return Err(Error::Invalid(
                "publish the verified prefix before recording history".into(),
            ));
        }
        let start = self.end.0;
        let end = start
            .checked_add(batch.entries.len() as u64)
            .filter(|&n| n < i64::MAX.unsigned_abs())
            .ok_or_else(|| Error::Invalid("entry position overflow".into()))?;
        self.publish(
            end,
            batch.state.as_deref(),
            batch.terminal.as_deref(),
            |db, id| {
                if !batch.entries.is_empty() {
                    let mut stmt =
                        db.prepare_cached("INSERT INTO facts(run,seq,kind,value) VALUES(?,?,?,?)")?;
                    for (seq, entry) in (start..end).zip(&batch.entries) {
                        stmt.execute(params![id.get(), sql_number(seq)?, entry.kind, entry.body])?;
                    }
                }
                if let Some(extra) = archive {
                    append_details(db, id, start, extra)?;
                }
                Ok(())
            },
        )
    }

    fn publish(
        &mut self,
        end: u64,
        state: Option<&str>,
        terminal: Option<&str>,
        append: impl FnOnce(&Connection, RunId) -> Sql<()>,
    ) -> Result<Position> {
        let id = self.id;
        let result = self.journal.write(Some(id), |tx| {
            if tx
                .prepare_cached(
                    "UPDATE runs SET size=?,state=coalesce(?,state),terminal=?,epoch=epoch+1
                 WHERE id=? AND epoch=? AND size=? AND terminal IS NULL",
                )?
                .execute(params![
                    sql_number(end)?,
                    state,
                    terminal,
                    id.get(),
                    self.epoch,
                    sql_number(self.end.0)?
                ])?
                != 1
            {
                return Err(Error::Changed(id).into());
            }
            append(tx, id)
        });
        if matches!(result, Err(Error::CommitUnknown { .. })) {
            self.lease = None;
        }
        result?;
        self.end = Position(end);
        self.epoch += 1;
        if terminal.is_some() {
            self.lease = None;
        }
        Ok(self.end)
    }
}

fn append_details(db: &Connection, run: RunId, start: u64, batch: &ArchiveBatch) -> Sql<()> {
    update_summary(db, run, batch.summary.as_deref())?;
    if !batch.notes.is_empty() {
        let start = sql_number(start)?;
        let ordinal: i64 = db
            .prepare_cached("SELECT coalesce(max(ordinal)+1,0) FROM notes WHERE run=? AND at=?")?
            .query_row(params![run.get(), start], |row| row.get(0))?;
        let mut insert =
            db.prepare_cached("INSERT INTO notes(run,at,ordinal,body) VALUES(?,?,?,?)")?;
        for (index, note) in (ordinal..).zip(&batch.notes) {
            insert.execute(params![run.get(), start, index, note])?;
        }
    }
    if !batch.attachments.is_empty() {
        let mut insert = db.prepare_cached(
            "INSERT INTO attachments(run,collection,name,bytes) VALUES(?,?,?,?)
             ON CONFLICT(run,collection,name) DO UPDATE SET bytes=excluded.bytes",
        )?;
        for file in &batch.attachments {
            insert.execute(params![run.get(), file.group, file.name, file.bytes])?;
        }
    }
    Ok(())
}

impl RunWriter for Writer {
    fn id(&self) -> RunId {
        self.id
    }
    fn commit(&mut self, batch: &Batch) -> Result<Position> {
        self.apply(batch, None)
    }
}

impl RunWriter<ArchiveBatch> for Writer {
    fn id(&self) -> RunId {
        self.id
    }
    fn commit(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        self.apply(&batch.changes, Some(batch))
    }
}

impl ArchiveWriter for Writer {
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if !batch.changes.entries.is_empty() || batch.changes.terminal.is_some() {
            return Err(Error::Invalid(
                "prefix publication cannot append entries or close the run".into(),
            ));
        }
        if self.lease.is_none() {
            return Err(Error::Ended(self.id));
        }
        let Some(prefix) = self.pending.clone() else {
            return Err(Error::Invalid("expected an unpublished fork".into()));
        };
        let end = prefix.end.0;
        let position = self.publish(end, batch.changes.state.as_deref(), None, |db, id| {
            if db.execute(
                "UPDATE archives SET parent=?,selected=?,inherited=?,revision=randomblob(16)
                 WHERE run=? AND parent IS NULL",
                params![
                    prefix.parent.get(),
                    prefix.revision.as_ref(),
                    sql_number(end)?,
                    id.get()
                ],
            )? != 1
            {
                return Err(Error::Changed(id).into());
            }
            append_details(db, id, end, batch)
        })?;
        self.pending = None;
        Ok(position)
    }
}
