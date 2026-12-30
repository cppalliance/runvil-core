use super::{
    Lease, Sql, SqliteJournal,
    read::{Reader, Watermark},
};
use crate::{
    Admission, BatchId, Error, Receipt, Result, RunId, RunWriter, Status, Stream, StreamBatch,
    StreamJournal, StreamReader, StreamWriter, Submission,
};
use rusqlite::{Connection, OptionalExtension, params};

struct Writer {
    journal: SqliteJournal,
    run: RunId,
    epoch: i64,
    lease: Option<Lease>,
    cursor: Watermark,
    size: i64,
}

struct Stored {
    watermark: Watermark,
    first: i64,
}

impl Stored {
    fn receipt(&self, run: RunId) -> Sql<Receipt> {
        Ok(Receipt {
            run,
            first: self.watermark.token(self.first, 0)?,
            last: self.watermark.token(self.watermark.position, 0)?,
        })
    }
}

fn stored(db: &Connection, run: RunId, id: &BatchId) -> Sql<Option<Stored>> {
    let row = db
        .query_row(
            "SELECT stream,generation,first,last,head,
                    (SELECT count(*) FROM facts f WHERE f.stream=runs.stream
                     AND f.run=batches.run AND f.pos BETWEEN batches.first AND batches.last)
             FROM batches JOIN runs ON runs.id=batches.run JOIN streams ON streams.name=runs.stream
             WHERE run=? AND token=?",
            params![run.get(), id.as_ref()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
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
        return Err(Error::Corrupt(format!("invalid batch range for run {run:?}")).into());
    }
    Ok(Some(Stored {
        watermark: Watermark {
            stream: name.try_into()?,
            generation,
            position: end,
        },
        first: start,
    }))
}

impl StreamJournal for SqliteJournal {
    fn admit(&self, stream: &Stream, key: &Submission, input: &str) -> Result<Admission> {
        self.write(None, |tx| {
            let prior = tx.query_row("SELECT id,input FROM runs WHERE stream=? AND submission=?",
                params![stream.as_ref(), key.as_ref()], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).optional()?;
            if let Some((id, original)) = prior {
                let run = id.try_into()?;
                if input != original {
                    return Err(Error::Conflict(run).into());
                }
                return Ok(Admission::Existing(run));
            }
            if let Some(id) = tx.query_row("SELECT id FROM runs WHERE stream=? AND terminal IS NULL", [stream.as_ref()], |r| r.get::<_, i64>(0)).optional()? {
                return Err(Error::Unfinished(id.try_into()?).into());
            }
            tx.execute("INSERT INTO streams(name,generation) VALUES(?,randomblob(16)) ON CONFLICT(name) DO NOTHING", [stream.as_ref()])?;
            tx.execute("INSERT INTO runs(stream,submission,input) VALUES(?,?,?)", params![stream.as_ref(), key.as_ref(), input])?;
            let run = RunId::try_from(tx.last_insert_rowid())?;
            Ok(Admission::New(Box::new(Writer {
                journal: self.clone(),
                run,
                epoch: 1,
                size: 0,
                lease: Some(self.lease(Some(run))?),
                cursor: Watermark::load(tx,stream.clone())?,
            })))
        })
    }

    fn resume(&self, run: RunId) -> Result<Box<StreamWriter>> {
        self.write(Some(run), |tx| {
            let (name, ended, size) = tx
                .query_row(
                    "SELECT stream,terminal IS NOT NULL,size FROM runs WHERE id=? AND stream IS NOT NULL",
                    [run.get()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or(Error::Unknown(run))?;
            if ended {
                return Err(Error::Ended(run).into());
            }
            let lease = Some(self.lease(Some(run))?);
            let cursor = Watermark::load(tx, name.try_into()?)?;
            let epoch = tx.query_row(
                "UPDATE runs SET epoch=epoch+1 WHERE id=? RETURNING epoch",
                [run.get()],
                |r| r.get(0),
            )?;
            Ok(Box::new(Writer {
                journal: self.clone(), run, epoch, size, lease, cursor,
            }) as Box<StreamWriter>)
        })
    }

    fn status(&self, stream: &Stream, key: &Submission) -> Result<Option<Status>> {
        self.read(None, |db| {
            let result = db
                .query_row(
                    "SELECT id,terminal FROM runs WHERE stream=? AND submission=?",
                    params![stream.as_ref(), key.as_ref()],
                    |r| Ok((r.get::<_, i64>(0)?, r.get(1)?)),
                )
                .optional()?;
            result
                .map(|(id, terminal)| {
                    Ok(Status {
                        run: id.try_into()?,
                        terminal,
                    })
                })
                .transpose()
        })
    }

    fn unfinished(&self, stream: &Stream) -> Result<Vec<RunId>> {
        self.read(None, |db| {
            let mut stmt =
                db.prepare("SELECT id FROM runs WHERE stream=? AND terminal IS NULL ORDER BY id")?;
            stmt.query_map([stream.as_ref()], |r| r.get::<_, i64>(0))?
                .map(|id| Ok(RunId::try_from(id?)?))
                .collect()
        })
    }

    fn reader(&self, stream: &Stream) -> Result<Box<dyn StreamReader>> {
        Ok(Box::new(Reader {
            journal: self.clone(),
            stream: stream.clone(),
        }))
    }

    fn receipt(&self, run: RunId, id: &BatchId) -> Result<Option<Receipt>> {
        self.read(Some(run), |db| {
            stored(db, run, id)?.map(|s| s.receipt(run)).transpose()
        })
    }
}

impl RunWriter<StreamBatch, Receipt> for Writer {
    fn id(&self) -> RunId {
        self.run
    }

    fn commit(&mut self, batch: &StreamBatch) -> Result<Receipt> {
        let run = self.run;
        let head = &self.cursor;
        let count = i64::try_from(batch.rest.len() + 1)
            .map_err(|_| Error::Invalid("batch size overflow".into()))?;
        let result = self.journal.write(Some(run), |tx| {
            if let Some(prior) = stored(tx, run, &batch.id)? {
                if prior.watermark.generation != head.generation || prior.watermark.stream != head.stream {
                    return Err(Error::Changed(run).into());
                }
                let same: bool = tx.query_row(
                    "SELECT private IS ? AND snapshot IS ? AND terminal IS ? FROM batches WHERE run=? AND token=?",
                    params![batch.private,batch.snapshot,batch.terminal,run.get(),batch.id.as_ref()],
                    |r| r.get(0),
                )?;
                if !same || prior.watermark.position - prior.first + 1 != count {
                    return Err(Error::Conflict(run).into());
                }
                let mut query = tx.prepare(
                    "SELECT value FROM facts WHERE stream=? AND run=? AND pos BETWEEN ? AND ? ORDER BY pos"
                )?;
                let mut facts = query.query(params![head.stream.as_ref(),run.get(),prior.first,prior.watermark.position])?;
                for expected in std::iter::once(&batch.first).chain(&batch.rest) {
                    let row = facts.next()?.ok_or(Error::Gap)?;
                    if row.get_ref(0)? != rusqlite::types::ValueRef::Text(expected.as_bytes()) {
                        return Err(Error::Conflict(run).into());
                    }
                }
                return Ok((prior.receipt(run)?, None));
            }
            if self.lease.is_none() {
                return Err(Error::Ended(run).into());
            }
            let end = head.position.checked_add(count)
                .ok_or_else(|| Error::Invalid("stream position overflow".into()))?;
            let size = self.size.checked_add(count)
                .ok_or_else(|| Error::Invalid("run position overflow".into()))?;
            if tx.prepare_cached(
                "UPDATE streams SET head=? WHERE name=? AND generation=? AND head=?"
            )?.execute(params![end,head.stream.as_ref(),head.generation,head.position])? != 1
                || tx.prepare_cached(
                    "UPDATE runs SET size=?,state=coalesce(?,state),terminal=?
                     WHERE id=? AND stream=? AND epoch=? AND size=? AND terminal IS NULL"
                )?.execute(params![size,batch.private,batch.terminal,run.get(),head.stream.as_ref(),self.epoch,self.size])? != 1 {
                return Err(Error::Changed(run).into());
            }
            let mut insert = tx.prepare_cached(
                "INSERT INTO facts(run,seq,kind,value,stream,pos) VALUES(?,?,'fact',?,?,?)"
            )?;
            for (offset, value) in (0..count).zip(std::iter::once(&batch.first).chain(&batch.rest)) {
                insert.execute(params![run.get(),self.size+offset,value,head.stream.as_ref(),head.position+1+offset])?;
            }
            tx.prepare_cached(
                "INSERT INTO batches(run,token,first,last,private,snapshot,terminal) VALUES(?,?,?,?,?,?,?)"
            )?.execute(params![run.get(),batch.id.as_ref(),head.position+1,end,batch.private,batch.snapshot,batch.terminal])?;
            let receipt = Receipt { run, first: head.token(head.position+1,0)?, last: head.token(end,0)? };
            Ok((receipt,Some((end,size))))
        });
        if matches!(result, Err(Error::CommitUnknown { .. })) {
            self.lease = None;
        }
        let (receipt, advance) = result?;
        // Recovering an earlier receipt never rewinds the writer.
        if let Some((end, size)) = advance {
            self.cursor.position = end;
            self.size = size;
            if batch.terminal.is_some() {
                self.lease = None;
            }
        }
        Ok(receipt)
    }
}
