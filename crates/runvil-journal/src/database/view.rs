//! One pinned snapshot and an ordered index of its visible ancestor ranges.

use super::{
    Error, Result, RunId, Sql, SqliteJournal, SqliteReader, files, number, operation, sql_number,
};
use crate::{
    ArchiveInfo, ArchiveReader, ArchiveView, Attachment, Entry, Head, Note, Position, Prefix,
    RunView,
};
use rusqlite::{Connection, OptionalExtension as _, Row, params};
use std::{ops::Range, time::Duration};

const INFO: &str = "SELECT run,revision,parent,selected,inherited,size,summary,terminal IS NOT NULL
    FROM archives JOIN runs ON runs.id=archives.run";

fn info(row: &Row<'_>) -> Sql<ArchiveInfo> {
    let id = RunId::try_from(row.get::<_, i64>(0)?)?;
    let parent = if let Some(parent) = row.get::<_, Option<i64>>(2)? {
        Some(Prefix {
            parent: parent.try_into()?,
            revision: row.get::<_, Vec<u8>>(3)?.try_into()?,
            end: Position(number(row, 4)?),
        })
    } else {
        None
    };
    Ok(ArchiveInfo {
        id,
        revision: row.get::<_, Vec<u8>>(1)?.try_into()?,
        parent,
        end: Position(number(row, 5)?),
        summary: row.get(6)?,
        finished: row.get(7)?,
    })
}

trait Source {
    fn connect(&self) -> Sql<Connection>;
}

impl Source for SqliteReader {
    fn connect(&self) -> Sql<Connection> {
        self.0.connect()
    }
}

impl Source for SqliteJournal {
    fn connect(&self) -> Sql<Connection> {
        if let Some(name) = &self.0.name {
            return files::reader(name, false);
        }
        // A private in-memory SQLite database has only one connection. Copy it
        // under the writer mutex, then release the writer before returning.
        let mut copy = Connection::open_in_memory()?;
        rusqlite::backup::Backup::new(&self.connection(), &mut copy)?.run_to_completion(
            128,
            Duration::ZERO,
            None,
        )?;
        Ok(copy)
    }
}

fn list(source: &impl Source, filter: &str) -> Result<Vec<ArchiveInfo>> {
    operation(None, || {
        let db = source.connect()?;
        let mut stmt = db.prepare(&format!("{INFO}{filter} ORDER BY run"))?;
        let mut rows = stmt.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            result.push(info(row)?);
        }
        Ok(result)
    })
}

impl<T: Source + Send + Sync> ArchiveReader for T {
    fn runs(&self) -> Result<Vec<ArchiveInfo>> {
        list(self, "")
    }

    fn unfinished_runs(&self) -> Result<Vec<ArchiveInfo>> {
        list(self, " WHERE terminal IS NULL")
    }

    fn archive(&self, run: RunId) -> Result<Box<dyn ArchiveView + '_>> {
        operation(Some(run), || {
            let view = select(self.connect()?, run, |db| {
                let mut stmt = db.prepare(&format!("{INFO} WHERE run=?"))?;
                let mut rows = stmt.query([run.get()])?;
                info(rows.next()?.ok_or(Error::Unknown(run))?)
            })?;
            Ok(Box::new(view) as Box<dyn ArchiveView>)
        })
    }
}

pub(super) fn snapshot(journal: &SqliteJournal, run: RunId) -> Result<Box<dyn RunView>> {
    operation(Some(run), || {
        Ok(Box::new(select(journal.connect()?, run, |_| Ok(()))?) as Box<dyn RunView>)
    })
}

struct View<T> {
    db: Connection,
    head: Head,
    details: T,
    segments: Vec<Segment>,
}

fn select<T>(
    db: Connection,
    run: RunId,
    details: impl FnOnce(&Connection) -> Sql<T>,
) -> Sql<View<T>> {
    // This dedicated connection owns the read transaction. Dropping the view
    // closes it, including on error while loading metadata or ancestry.
    db.execute_batch("BEGIN")?;
    let head = db
        .query_row(
            "SELECT size,input,state,terminal FROM runs WHERE id=?",
            [run.get()],
            |r| {
                Ok(Head {
                    id: run,
                    end: Position(number(r, 0)?),
                    input: r.get(1)?,
                    state: r.get(2)?,
                    terminal: r.get(3)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::Unknown(run))?;
    let details = details(&db)?;
    let segments = ancestry(&db, &head)?;
    Ok(View {
        db,
        head,
        details,
        segments,
    })
}

struct Segment {
    owner: i64,
    start: u64,
    end: u64,
}

fn ancestry(db: &Connection, head: &Head) -> Sql<Vec<Segment>> {
    let mut owner = head.id.get();
    // The local segment includes the final note boundary; inherited segments
    // stop just before each cut, even for a fork of a fork.
    let mut end = head.end.0 + 1;
    let mut result = Vec::new();
    let mut stmt = db.prepare(
        "SELECT parent,coalesce(inherited,0),size FROM runs LEFT JOIN archives ON id=run WHERE id=?"
    )?;
    loop {
        let (parent, start, size): (Option<i64>, u64, u64) = stmt
            .query_row([owner], |row| {
                Ok((row.get(0)?, number(row, 1)?, number(row, 2)?))
            })
            .optional()?
            .ok_or_else(|| Error::Corrupt(format!("missing ancestor {owner}")))?;
        if start > size || (owner != head.id.get() && end > size) {
            return Err(Error::Corrupt(format!("invalid prefix for run {owner}")).into());
        }
        if start < end {
            result.push(Segment { owner, start, end });
        }
        if start == 0 {
            break;
        }
        end = end.min(start);
        owner = parent
            .filter(|&id| id > 0 && id < owner)
            .ok_or_else(|| Error::Corrupt(format!("invalid parent for run {owner}")))?;
    }
    result.reverse();
    Ok(result)
}

impl<T> View<T> {
    fn ranges(
        &self,
        range: Range<Position>,
        limit: u64,
    ) -> Sql<impl Iterator<Item = (i64, u64, u64)>> {
        if range.start > range.end || range.end.0 > limit {
            return Err(
                Error::Invalid(format!("invalid range {range:?} for limit {limit}")).into(),
            );
        }
        let first = self
            .segments
            .partition_point(|part| part.end <= range.start.0);
        Ok(self.segments[first..]
            .iter()
            .take_while(move |part| part.start < range.end.0)
            .map(move |part| {
                (
                    part.owner,
                    part.start.max(range.start.0),
                    part.end.min(range.end.0),
                )
            }))
    }
}

impl<T> RunView for View<T> {
    fn head(&self) -> &Head {
        &self.head
    }

    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>> {
        operation(Some(self.head.id), || {
            let mut stmt = self.db.prepare_cached(
                "SELECT seq,kind,value FROM facts WHERE run=? AND seq>=? AND seq<? ORDER BY seq",
            )?;
            let mut result = Vec::new();
            for (owner, start, end) in self.ranges(range, self.head.end.0)? {
                let mut rows = stmt.query(params![owner, sql_number(start)?, sql_number(end)?])?;
                for seq in start..end {
                    let missing = || Error::Corrupt(format!("missing entry {seq} for run {owner}"));
                    let row = rows.next()?.ok_or_else(missing)?;
                    if number(row, 0)? != seq {
                        return Err(missing().into());
                    }
                    result.push(Entry {
                        kind: row.get(1)?,
                        body: row.get(2)?,
                    });
                }
            }
            Ok(result)
        })
    }
}

impl ArchiveView for View<ArchiveInfo> {
    fn info(&self) -> &ArchiveInfo {
        &self.details
    }

    fn notes(&self, range: Range<Position>) -> Result<Vec<Note>> {
        operation(Some(self.head.id), || {
            let mut stmt = self.db.prepare_cached(
                "SELECT at,ordinal,body FROM notes WHERE run=? AND at>=? AND at<? ORDER BY at,ordinal"
            )?;
            let mut result = Vec::new();
            for (owner, start, end) in self.ranges(range, self.head.end.0 + 1)? {
                let mut rows = stmt.query(params![owner, sql_number(start)?, sql_number(end)?])?;
                while let Some(row) = rows.next()? {
                    let note = Note {
                        at: Position(number(row, 0)?),
                        ordinal: number(row, 1)?,
                        body: row.get(2)?,
                    };
                    let expected = result
                        .last()
                        .filter(|last: &&Note| last.at == note.at)
                        .map_or(0, |last| last.ordinal + 1);
                    if note.ordinal != expected {
                        return Err(Error::Corrupt(format!(
                            "missing note for run {owner} at {}",
                            note.at.0
                        ))
                        .into());
                    }
                    result.push(note);
                }
            }
            Ok(result)
        })
    }

    fn attachments(&self, group: &str) -> Result<Vec<Attachment>> {
        operation(Some(self.head.id), || {
            let mut stmt = self.db.prepare_cached(
                "SELECT name,bytes FROM attachments WHERE run=? AND collection=? ORDER BY name",
            )?;
            Ok(stmt
                .query_map(params![self.head.id.get(), group], |row| {
                    Ok(Attachment {
                        group: group.to_owned(),
                        name: row.get(0)?,
                        bytes: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
}
