use super::{Sql, SqliteJournal};
use crate::{Cursor, Error, Fact, Page, Result, RunId, Stream, StreamReader};
use rusqlite::{OptionalExtension, params};
use std::num::NonZeroU32;

pub(super) struct Reader {
    pub journal: SqliteJournal,
    pub stream: Stream,
}

pub(super) struct Watermark {
    pub stream: Stream,
    pub generation: [u8; 16],
    pub position: i64,
}

impl Watermark {
    pub(super) fn load(db: &rusqlite::Connection, stream: Stream) -> Sql<Self> {
        let (generation, position) = db
            .query_row(
                "SELECT generation,head FROM streams WHERE name=?",
                [stream.as_ref()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(Error::Gap)?;
        Ok(Self {
            stream,
            generation,
            position,
        })
    }

    // A zero upper bound denotes a polling cursor, including receipts.
    pub(super) fn token(&self, pos: i64, until: i64) -> Sql<Cursor> {
        let mut bytes = Vec::with_capacity(32 + self.stream.as_ref().len());
        bytes.extend(self.generation);
        bytes.extend(pos.to_be_bytes());
        bytes.extend(until.to_be_bytes());
        bytes.extend(self.stream.as_ref().as_bytes());
        Ok(Cursor::try_from(bytes)?)
    }

    fn page_token(&self, pos: i64) -> Sql<Cursor> {
        self.token(
            pos,
            if pos < self.position {
                self.position
            } else {
                0
            },
        )
    }

    fn resume(&mut self, token: &Cursor) -> Sql<i64> {
        let bytes = token.as_ref();
        if bytes.get(..16) != Some(self.generation.as_slice())
            || bytes.get(32..) != Some(self.stream.as_ref().as_bytes())
        {
            return Err(Error::Gap.into());
        }
        let pos = i64::from_be_bytes(bytes[16..24].try_into().map_err(|_| Error::Gap)?);
        let until = i64::from_be_bytes(bytes[24..32].try_into().map_err(|_| Error::Gap)?);
        if pos < 0
            || pos > self.position
            || (until != 0 && (pos == 0 || pos >= until || until > self.position))
        {
            return Err(Error::Gap.into());
        }
        if until != 0 {
            self.position = until;
        }
        Ok(pos)
    }
}

const VALIDATE_BOUNDARY: &str =
    "SELECT (?2=0 OR EXISTS(SELECT 1 FROM facts WHERE stream=?1 AND pos=?2))
       AND (?3=0 OR EXISTS(SELECT 1 FROM facts f JOIN batches b ON b.run=f.run AND b.last=f.pos
                            WHERE f.stream=?1 AND f.pos=?3))";

fn validate_boundary(
    db: &rusqlite::Connection,
    stream: &Stream,
    position: i64,
    upper: i64,
) -> Sql<()> {
    let valid: bool = db.query_row(
        VALIDATE_BOUNDARY,
        params![stream.as_ref(), position, upper],
        |r| r.get(0),
    )?;
    if valid {
        Ok(())
    } else {
        Err(Error::Gap.into())
    }
}

#[test]
fn high_water_validation_is_independent_of_batch_count() -> Result<()> {
    use crate::{Admission, StreamBatch, StreamJournal};
    use rusqlite::StatementStatus;

    let journal = SqliteJournal::memory()?;
    let stream = "events".parse()?;
    let Admission::New(mut writer) = journal.admit(&stream, &"key".parse()?, "input")? else {
        panic!("expected new run")
    };
    let steps = |end: i64| {
        journal.read(None, |db| {
            let mut query = db.prepare(VALIDATE_BOUNDARY)?;
            assert!(query.query_row(params![stream.as_ref(), 1, end], |r| r.get::<_, bool>(0))?);
            Ok(query.get_status(StatementStatus::VmStep))
        })
    };
    writer.commit(&StreamBatch::new("first".parse()?, "first"))?;
    let one = steps(1)?;
    for n in 2..=256 {
        writer.commit(&StreamBatch::new(n.to_string().parse()?, "next"))?;
    }
    assert!(steps(256)? <= 2 * one);
    Ok(())
}

impl StreamReader for Reader {
    fn read(&self, after: Option<&Cursor>, limit: NonZeroU32) -> Result<Page> {
        self.journal.read(None, |tx| {
            let mut watermark = Watermark::load(tx, self.stream.clone())?;
            let mut snapshot = None;
            let mut start = 0;
            if let Some(cursor) = after {
                start = watermark.resume(cursor)?;
            } else if let Some((run, position, value)) = tx
                .query_row(
                    "SELECT run,last,snapshot FROM batches JOIN runs ON runs.id=run
                            WHERE stream=? AND snapshot IS NOT NULL ORDER BY last DESC LIMIT 1",
                    [self.stream.as_ref()],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get(2)?)),
                )
                .optional()?
            {
                if position < 1 || position > watermark.position {
                    return Err(Error::Gap.into());
                }
                start = position;
                snapshot = Some(Fact {
                    run: run.try_into()?,
                    cursor: watermark.page_token(position)?,
                    value,
                });
            }
            validate_boundary(tx, &self.stream, start, watermark.position)?;
            let end = watermark
                .position
                .min(start.saturating_add(i64::from(limit.get())));
            let mut query = tx.prepare(
                "SELECT pos,run,value FROM facts f WHERE stream=? AND pos>? AND pos<=?
                AND EXISTS (SELECT 1 FROM runs WHERE id=f.run AND stream=f.stream) ORDER BY pos",
            )?;
            let mut rows = query.query(params![self.stream.as_ref(), start, end])?;
            let mut facts = Vec::new();
            for offset in start..end {
                let row = rows.next()?.ok_or(Error::Gap)?;
                if row.get::<_, i64>(0)? != offset + 1 {
                    return Err(Error::Gap.into());
                }
                facts.push(Fact {
                    run: RunId::try_from(row.get::<_, i64>(1)?)?,
                    cursor: watermark.page_token(offset + 1)?,
                    value: row.get(2)?,
                });
            }
            Ok(Page {
                snapshot,
                facts,
                next: watermark.page_token(end)?,
                high_water: watermark.page_token(watermark.position)?,
            })
        })
    }
}
