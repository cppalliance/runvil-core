use crate::{
    Cursor, Error, Fact, Journal, Page, Reader, Recovery, Result, RunId, Status, Stream, Submission,
};
use rusqlite::{OptionalExtension, params};
use std::num::NonZeroU32;

fn validate_boundary(
    db: &rusqlite::Connection,
    stream: &Stream,
    position: i64,
    upper: i64,
) -> Result<()> {
    let valid: bool = db.query_row(
        "SELECT (?2=0 OR EXISTS(SELECT 1 FROM facts WHERE stream=?1 AND pos=?2))
           AND (?3=0 OR EXISTS(SELECT 1 FROM facts f JOIN batches b ON b.run=f.run AND b.last=f.pos
                                WHERE f.stream=?1 AND f.pos=?3))",
        params![stream.0, position, upper],
        |r| r.get(0),
    )?;
    if valid { Ok(()) } else { Err(Error::Gap) }
}

impl Reader {
    /// Resolve a submission after a lost admission or terminal acknowledgment.
    ///
    /// # Errors
    /// Returns storage and malformed identifier errors.
    pub async fn status(&self, stream: Stream, submission: Submission) -> Result<Option<Status>> {
        self.call(move |db| {
            let result = db
                .db
                .query_row(
                    "SELECT id,terminal FROM runs WHERE stream=? AND submission=?",
                    params![stream.0, submission.0],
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
        .await
    }

    /// List all unfinished runs in admission order, including live owners.
    ///
    /// # Errors
    /// Returns storage and malformed identifier errors.
    pub async fn unfinished(&self) -> Result<Vec<RunId>> {
        self.call(|db| {
            let mut query = db
                .db
                .prepare("SELECT id FROM runs WHERE terminal IS NULL ORDER BY id")?;
            query
                .query_map([], |r| r.get::<_, i64>(0))?
                .map(|id| id?.try_into())
                .collect()
        })
        .await
    }

    /// Start with `None` for the latest public snapshot and its suffix.
    /// Continue with [`Page::next`] until it equals [`Page::high_water`].
    /// Passing that final cursor polls for later commits.
    ///
    /// # Errors
    /// An unknown stream, foreign cursor, invalid bound or missing fact yields
    /// [`Error::Gap`]. Reload with `None`; a persistent gap needs investigation.
    pub async fn read(
        &self,
        stream: Stream,
        after: Option<Cursor>,
        limit: NonZeroU32,
    ) -> Result<Page> {
        self.call(move |db| {
            let tx = db.db.transaction()?;
            let (generation, head) = tx.query_row("SELECT generation,head FROM streams WHERE name=?", [&stream.0], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?))).optional()?.ok_or(Error::Gap)?;
            let mut high_water = Cursor { stream, generation, position: head, until: None };
            let mut snapshot = None;
            let mut start = 0;
            if let Some(cursor) = after {
                let upper = cursor.until.unwrap_or(head);
                if cursor.stream != high_water.stream || cursor.generation != generation
                    || cursor.position < 0 || cursor.position > upper || upper > head
                    || (cursor.until.is_some() && (cursor.position == 0 || cursor.position == upper)) {
                    return Err(Error::Gap);
                }
                high_water.position = upper;
                start = cursor.position;
            } else if let Some((run, position, value)) = tx
                .query_row("SELECT run,last,snapshot FROM batches JOIN runs ON runs.id=run WHERE stream=? AND snapshot IS NOT NULL ORDER BY last DESC LIMIT 1", [&high_water.stream.0], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get(2)?))
                })
                .optional()?
            {
                if position < 1 || position > head {
                    return Err(Error::Gap);
                }
                start = position;
                snapshot = Some(Fact {
                    run: run.try_into()?,
                    cursor: Cursor { position, until: (position < head).then_some(head), ..high_water.clone() },
                    value,
                });
            }
            validate_boundary(&tx,&high_water.stream,start,high_water.position)?;
            let end = high_water.position.min(start.saturating_add(i64::from(limit.get())));
            let mut query = tx.prepare("SELECT pos,run,value FROM facts f WHERE stream=? AND pos>? AND pos<=?
                AND EXISTS (SELECT 1 FROM runs WHERE id=f.run AND stream=f.stream) ORDER BY pos")?;
            let mut rows = query.query(params![high_water.stream.0, start, end])?;
            let mut facts = Vec::new();
            let mut next = Cursor { position: start, ..high_water.clone() };
            while let Some(row) = rows.next()? {
                let position = row.get::<_, i64>(0)?;
                if position != next.position + 1 {
                    return Err(Error::Gap);
                }
                next.position = position;
                next.until = (position < high_water.position).then_some(high_water.position);
                facts.push(Fact {
                    run: row.get::<_, i64>(1)?.try_into()?,
                    cursor: next.clone(),
                    value: row.get(2)?,
                });
            }
            if next.position != end {
                return Err(Error::Gap);
            }
            Ok(Page { snapshot, facts, next, high_water })
        })
        .await
    }
}

impl Journal {
    /// Recover private input and the latest private state, including after completion.
    /// Recorded decisions describe past work and never restore grants.
    ///
    /// # Errors
    /// Returns [`Error::Unknown`] for missing runs or storage errors on invalid data.
    pub async fn recover(&self, run: RunId) -> Result<Recovery> {
        self.call(move |db| {
            let (name, key, input, private, terminal) = db
                .db
                .query_row(
                    "SELECT stream,submission,input,(SELECT private FROM batches WHERE run=runs.id AND private IS NOT NULL ORDER BY last DESC LIMIT 1),terminal FROM runs WHERE id=?",
                    [run.0.get()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?
                .ok_or(Error::Unknown(run))?;
            Ok(Recovery {
                stream: name.try_into()?,
                submission: key.try_into()?,
                input,
                private,
                status: Status { run, terminal },
            })
        })
        .await
    }
}
