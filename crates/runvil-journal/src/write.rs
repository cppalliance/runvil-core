use crate::{
    Batch, BatchId, Cursor, Error, Journal, Receipt, Result, RunId, Stream, Submission,
    database::Lease,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::{Arc, Mutex};

/// Admission is idempotent even after a run ends.
#[derive(Debug)]
pub enum Begin {
    /// Newly admitted input, ready to record.
    New(Writer),
    /// Previously admitted input. Inspect before deciding how to reconcile.
    Existing(RunId),
}

/// Exclusive recording handle. Dropping it leaves unfinished work recoverable.
#[derive(Debug)]
pub struct Writer {
    journal: Journal,
    run: RunId,
    epoch: i64,
    state: Arc<Mutex<State>>,
}
#[derive(Debug)]
struct State {
    lease: Option<Lease>,
    cursor: Cursor,
}

fn cursor(db: &Connection, stream: Stream) -> Result<Cursor> {
    let (generation, position) = db.query_row(
        "SELECT generation,head FROM streams WHERE name=?",
        [&stream.0],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Cursor {
        stream,
        generation,
        position,
        until: None,
    })
}

fn stored(db: &Connection, run: RunId, id: &BatchId) -> Result<Option<Receipt>> {
    let row = db
        .query_row(
            "SELECT stream,generation,first,last,head,
                    (SELECT count(*) FROM facts f WHERE f.stream=runs.stream
                     AND f.run=batches.run AND f.pos BETWEEN batches.first AND batches.last)
             FROM batches JOIN runs ON runs.id=batches.run JOIN streams ON streams.name=runs.stream
             WHERE run=? AND token=?",
            params![run.0.get(), id.0],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((name, generation, start, end, head, count)) = row else {
        return Ok(None);
    };
    if start < 1 || end < start || end > head || count != end - start + 1 {
        return Err(Error::Corrupt("invalid batch range"));
    }
    let first = Cursor {
        stream: name.try_into()?,
        generation,
        position: start,
        until: None,
    };
    Ok(Some(Receipt {
        run,
        last: Cursor {
            position: end,
            ..first.clone()
        },
        first,
    }))
}

impl Journal {
    /// Admit private input and acquire the stream in one transaction.
    ///
    /// # Errors
    /// Changed retries conflict. A competing submission reports the unfinished run.
    /// On ambiguous failure, look up the submission before dispatch.
    pub async fn begin(
        &self,
        stream: Stream,
        submission: Submission,
        input: impl Into<String>,
    ) -> Result<Begin> {
        let input = input.into();
        let journal = self.clone();
        self.call(move |db| {
            let tx = journal_storage::write(&mut db.db)?;
            let prior = tx.query_row("SELECT id,input FROM runs WHERE stream=? AND submission=?", params![stream.0, submission.0], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).optional()?;
            if let Some((id, original)) = prior {
                let run = id.try_into()?;
                if input != original {
                    return Err(Error::Conflict(run));
                }
                return Ok(Begin::Existing(run));
            }
            if let Some(id) = tx.query_row("SELECT id FROM runs WHERE stream=? AND terminal IS NULL", [&stream.0], |r| r.get::<_, i64>(0)).optional()? {
                return Err(Error::Unfinished(id.try_into()?));
            }
            tx.execute("INSERT INTO streams(name,generation) VALUES(?,randomblob(16)) ON CONFLICT(name) DO NOTHING", [&stream.0])?;
            tx.execute("INSERT INTO runs(stream,submission,input) VALUES(?,?,?)", params![stream.0, submission.0, input])?;
            let run = tx.last_insert_rowid().try_into()?;
            let lease = Some(db.locks.claim(run)?);
            let cursor = cursor(&tx, stream)?;
            tx.commit()?;
            Ok(Begin::New(Writer {
                journal,
                run,
                epoch: 1,
                state: Arc::new(Mutex::new(State { lease, cursor })),
            }))
        })
        .await
    }

    /// Reacquire recording only. Reread committed state before continuing.
    ///
    /// # Errors
    /// Returns [`Error::Ended`], [`Error::Unknown`] or [`Error::Busy`] if unavailable.
    pub async fn resume(&self, run: RunId) -> Result<Writer> {
        let journal = self.clone();
        self.call(move |db| {
            let tx = journal_storage::write(&mut db.db)?;
            let (name, ended) = tx
                .query_row(
                    "SELECT stream,terminal IS NOT NULL FROM runs WHERE id=?",
                    [run.0.get()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?
                .ok_or(Error::Unknown(run))?;
            if ended {
                return Err(Error::Ended(run));
            }
            let lease = Some(db.locks.claim(run)?);
            let cursor = cursor(&tx, name.try_into()?)?;
            let epoch = tx.query_row(
                "UPDATE runs SET epoch=epoch+1 WHERE id=? RETURNING epoch",
                [run.0.get()],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(Writer {
                journal,
                run,
                epoch,
                state: Arc::new(Mutex::new(State { lease, cursor })),
            })
        })
        .await
    }
}

impl crate::Reader {
    /// Resolve an acknowledgment, including after completion. Local handles
    /// for the same file queue behind accepted writes.
    ///
    /// # Errors
    /// Returns storage or invalid receipt errors.
    pub async fn receipt(&self, run: RunId, id: BatchId) -> Result<Option<Receipt>> {
        self.call(move |db| stored(&db.db, run, &id)).await
    }
}

impl Writer {
    /// The admitted run identity.
    #[must_use]
    pub fn run(&self) -> RunId {
        self.run
    }

    /// Commit one ordered barrier. Retry with identical content to recover its receipt.
    /// A canceled await can still commit. The worker retains the lease and advances
    /// this handle's position even if the caller drops the future.
    ///
    /// # Errors
    /// Changed retries conflict. After [`Error::Stale`] drop and reacquire.
    /// After storage errors, resolve the receipt before acting.
    pub async fn commit(&mut self, batch: Batch) -> Result<Receipt> {
        let state = self.state.clone();
        let run = self.run;
        let epoch = self.epoch;
        self.journal
            .call(move |db| {
                let mut owner = state.lock().map_err(|_| Error::Stale(run))?;
                let tx = journal_storage::write(&mut db.db)?;
                if let Some(receipt) = stored(&tx, run, &batch.id)? {
                    if receipt.first.generation != owner.cursor.generation || receipt.first.stream != owner.cursor.stream {
                        return Err(Error::Stale(run));
                    }
                    let same: bool = tx.query_row(
                        "SELECT private IS ? AND snapshot IS ? AND terminal IS ? FROM batches WHERE run=? AND token=?",
                        params![batch.private, batch.snapshot, batch.terminal, run.0.get(), batch.id.0],
                        |r| r.get(0),
                    )?;
                    let mut query = tx.prepare("SELECT value FROM facts WHERE stream=? AND run=? AND pos BETWEEN ? AND ? ORDER BY pos")?;
                    let facts = query.query_map(params![receipt.first.stream.0, run.0.get(), receipt.first.position, receipt.last.position], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                    if !same || batch.facts != facts {
                        return Err(Error::Conflict(run));
                    }
                    // A failed acknowledgment may have left the database one
                    // batch ahead. An older retry must never rewind the writer.
                    if owner.cursor.position.checked_add(1) == Some(receipt.first.position) {
                        owner.cursor.position = receipt.last.position;
                        if batch.terminal.is_some() {
                            owner.lease = None;
                        }
                    }
                    return Ok(receipt);
                }
                if owner.lease.is_none() {
                    return Err(Error::Ended(run));
                }
                let head = &owner.cursor;
                let end = head.position.checked_add(i64::try_from(batch.facts.len()).map_err(|_| Error::Corrupt("batch too large"))?).ok_or(Error::Corrupt("stream position overflow"))?;
                if tx.execute(
                    "UPDATE streams SET head=? WHERE name=? AND generation=? AND head=? AND EXISTS(SELECT 1 FROM runs WHERE stream=streams.name AND id=? AND epoch=? AND terminal IS NULL)",
                    params![end, head.stream.0, head.generation, head.position, run.0.get(), epoch],
                )? != 1
                {
                    return Err(Error::Stale(run));
                }
                {
                    let mut insert = tx.prepare("INSERT INTO facts(stream,pos,run,value) VALUES(?,?,?,?)")?;
                    for (pos, value) in (head.position + 1..=end).zip(&batch.facts) {
                        insert.execute(params![head.stream.0, pos, run.0.get(), value])?;
                    }
                }
                tx.execute(
                    "INSERT INTO batches(run,token,first,last,private,snapshot,terminal) VALUES(?,?,?,?,?,?,?)",
                    params![run.0.get(), batch.id.0, head.position + 1, end, batch.private, batch.snapshot, batch.terminal],
                )?;
                if batch.terminal.is_some() {
                    tx.execute("UPDATE runs SET terminal=? WHERE id=?", params![batch.terminal, run.0.get()])?;
                }
                #[cfg(test)]
                if let Some(fault) = db.commit_fault.take() {
                    fault(tx)?;
                    unreachable!("injected commit fault must return an error");
                }
                tx.commit()?;
                let first = Cursor { position: head.position + 1, ..head.clone() };
                owner.cursor.position = end;
                if batch.terminal.is_some() {
                    owner.lease = None;
                }
                Ok(Receipt { run, first, last: owner.cursor.clone() })
            })
            .await
    }
}
