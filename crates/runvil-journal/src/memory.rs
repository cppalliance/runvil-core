//! Process-local storage. Each operation validates and publishes under one
//! lock. Views pin immutable data, so they never block subsequent commits.

use crate::{
    AbandonGuard, Admission, ArchiveBatch, ArchiveInfo, ArchiveReader, ArchiveView, ArchiveWriter,
    Attachment, Batch, BatchId, Cursor, Entry, Error, Fact, ForkJournal, Head, Journal, Note,
    Origin, Page, Position, Prefix, Receipt, Result, Revision, RunId, RunView, RunWriter, Status,
    Stream, StreamBatch, StreamJournal, StreamReader, StreamWriter, Submission,
};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    hash::{BuildHasher, RandomState},
    num::NonZeroU32,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard, Weak},
};

/// Volatile Rust storage for runs, streams and archives. Clones share the same journal.
#[derive(Clone, Default)]
pub struct MemoryJournal(Arc<Mutex<Store>>);

impl MemoryJournal {
    /// Create an independent, empty journal.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Store> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl fmt::Debug for MemoryJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryJournal").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Store {
    runs: BTreeMap<RunId, Run>,
    streams: HashMap<Stream, Timeline>,
    turns: HashMap<RunId, Turn>,
    archives: BTreeMap<RunId, Archive>,
    archive_owner: Weak<()>,
}

impl Store {
    fn create(&mut self, input: &str) -> Result<RunId> {
        let id = i64::try_from(self.runs.len() + 1)
            .map_err(|_| Error::Invalid("run identity overflow".into()))?
            .try_into()?;
        self.runs.insert(
            id,
            Run {
                head: Head {
                    id,
                    end: Position(0),
                    input: input.into(),
                    state: None,
                    terminal: None,
                },
                entries: Arc::default(),
            },
        );
        Ok(id)
    }

    fn writable(&mut self, id: RunId) -> Result<&mut Run> {
        let run = self.runs.get_mut(&id).ok_or(Error::Unknown(id))?;
        if run.head.terminal.is_some() {
            return Err(Error::Ended(id));
        }
        Ok(run)
    }
}

// Generations and revisions must distinguish independent stores, even when
// the Host restores a serialized token from an earlier process.
fn nonce() -> Vec<u8> {
    let seed = RandomState::new();
    [0_u8, 1]
        .into_iter()
        .flat_map(|n| seed.hash_one(n).to_be_bytes())
        .collect()
}

// Snapshots share the index until a write. Forks copy only the selected
// pointers, leaving the entry and note payloads shared across descendants.
type Log<T> = Arc<Vec<Arc<T>>>;

#[derive(Clone)]
struct Run {
    head: Head,
    entries: Log<Entry>,
}

impl Run {
    fn append(&mut self, batch: &Batch) -> Position {
        if !batch.entries.is_empty() {
            Arc::make_mut(&mut self.entries).extend(batch.entries.iter().cloned().map(Arc::new));
            self.head.end = Position(self.entries.len() as u64);
        }
        if batch.state.is_some() {
            self.head.state.clone_from(&batch.state);
        }
        self.head.terminal.clone_from(&batch.terminal);
        self.head.end
    }
}

fn bounds(range: Range<Position>, limit: u64) -> Result<Range<usize>> {
    let invalid = || Error::Invalid(format!("invalid range {range:?} for limit {limit}"));
    if range.start > range.end || range.end.0 > limit {
        return Err(invalid());
    }
    Ok(usize::try_from(range.start.0).map_err(|_| invalid())?
        ..usize::try_from(range.end.0).map_err(|_| invalid())?)
}

impl RunView for Run {
    fn head(&self) -> &Head {
        &self.head
    }

    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>> {
        let range = bounds(range, self.head.end.0)?;
        Ok(self.entries[range]
            .iter()
            .map(|e| e.as_ref().clone())
            .collect())
    }
}

struct Writer<T = ()> {
    journal: MemoryJournal,
    id: RunId,
    recording: T,
}

impl Journal for MemoryJournal {
    fn start(&self, input: &str) -> Result<Box<dyn RunWriter>> {
        let id = self.lock().create(input)?;
        Ok(Box::new(Writer {
            journal: self.clone(),
            id,
            recording: (),
        }))
    }

    fn snapshot(&self, run: RunId) -> Result<Box<dyn RunView + '_>> {
        let store = self.lock();
        Ok(Box::new(
            store.runs.get(&run).ok_or(Error::Unknown(run))?.clone(),
        ))
    }
}

impl RunWriter for Writer {
    fn id(&self) -> RunId {
        self.id
    }

    fn commit(&mut self, batch: &Batch) -> Result<Position> {
        let mut store = self.journal.lock();
        let run = store.writable(self.id)?;
        if batch == &Batch::default() {
            return Err(Error::Invalid("empty commit".into()));
        }
        Ok(run.append(batch))
    }
}

struct Turn {
    stream: Stream,
    owner: Weak<()>,
    batches: HashMap<BatchId, Published>,
}

struct Published {
    range: Range<usize>,
    private: Option<String>,
    snapshot: Option<String>,
    terminal: Option<String>,
}

struct Public {
    run: RunId,
    entry: Arc<Entry>,
    batch_end: bool,
}

struct Timeline {
    generation: Vec<u8>,
    submissions: HashMap<Submission, RunId>,
    active: Option<RunId>,
    facts: Vec<Public>,
    snapshot: Option<(usize, String)>,
}

impl Timeline {
    fn new() -> Self {
        Self {
            generation: nonce(),
            submissions: HashMap::new(),
            active: None,
            facts: Vec::new(),
            snapshot: None,
        }
    }

    // Each timeline has its own generation. Only a cursor inside a page
    // sequence fixes the upper bound. Receipts and completed pages poll.
    fn cursor(&self, position: usize, upper: usize) -> Result<Cursor> {
        let mut bytes = Vec::with_capacity(self.generation.len() + 16);
        bytes.extend_from_slice(&self.generation);
        bytes.extend((position as u64).to_be_bytes());
        bytes.extend((if position < upper { upper as u64 } else { 0 }).to_be_bytes());
        bytes.try_into()
    }

    fn receipt(&self, run: RunId, range: &Range<usize>) -> Result<Receipt> {
        Ok(Receipt {
            run,
            first: self.cursor(range.start + 1, 0)?,
            last: self.cursor(range.end, 0)?,
        })
    }

    fn resume(&self, cursor: &Cursor) -> Result<(usize, usize)> {
        let bytes = cursor
            .as_ref()
            .strip_prefix(self.generation.as_slice())
            .ok_or(Error::Gap)?;
        let (position, upper) = bytes.split_at_checked(8).ok_or(Error::Gap)?;
        let decode = |bytes: &[u8]| {
            let n = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::Gap)?);
            usize::try_from(n).map_err(|_| Error::Gap)
        };
        let position = decode(position)?;
        let upper = decode(upper)?;
        if position > self.facts.len()
            || (upper != 0
                && (position == 0
                    || position >= upper
                    || upper > self.facts.len()
                    || !self.facts[upper - 1].batch_end))
        {
            return Err(Error::Gap);
        }
        Ok((position, if upper == 0 { self.facts.len() } else { upper }))
    }
}

impl StreamJournal for MemoryJournal {
    fn admit(&self, stream: &Stream, key: &Submission, input: &str) -> Result<Admission> {
        let mut store = self.lock();
        if let Some(timeline) = store.streams.get(stream) {
            if let Some(&id) = timeline.submissions.get(key) {
                return if store.runs[&id].head.input == input {
                    Ok(Admission::Existing(id))
                } else {
                    Err(Error::Conflict(id))
                };
            }
            if let Some(active) = timeline.active {
                return Err(Error::Unfinished(active));
            }
        }
        let id = store.create(input)?;
        let timeline = store
            .streams
            .entry(stream.clone())
            .or_insert_with(Timeline::new);
        timeline.submissions.insert(key.clone(), id);
        timeline.active = Some(id);
        let owner = Arc::new(());
        store.turns.insert(
            id,
            Turn {
                stream: stream.clone(),
                owner: Arc::downgrade(&owner),
                batches: HashMap::new(),
            },
        );
        Ok(Admission::New(Box::new(Writer {
            journal: self.clone(),
            id,
            recording: owner,
        })))
    }

    fn status(&self, stream: &Stream, key: &Submission) -> Result<Option<Status>> {
        let store = self.lock();
        let id = store
            .streams
            .get(stream)
            .and_then(|s| s.submissions.get(key));
        Ok(id.map(|&run| Status {
            run,
            terminal: store.runs[&run].head.terminal.clone(),
        }))
    }

    fn receipt(&self, run: RunId, key: &BatchId) -> Result<Option<Receipt>> {
        let store = self.lock();
        let Some(turn) = store.turns.get(&run) else {
            return Ok(None);
        };
        turn.batches
            .get(key)
            .map(|batch| store.streams[&turn.stream].receipt(run, &batch.range))
            .transpose()
    }

    fn unfinished(&self, stream: &Stream) -> Result<Vec<RunId>> {
        Ok(self
            .lock()
            .streams
            .get(stream)
            .and_then(|s| s.active)
            .into_iter()
            .collect())
    }

    fn resume(&self, id: RunId) -> Result<Box<StreamWriter>> {
        let mut store = self.lock();
        let Store { turns, runs, .. } = &mut *store;
        let turn = turns.get_mut(&id).ok_or(Error::Unknown(id))?;
        if runs[&id].head.terminal.is_some() {
            return Err(Error::Ended(id));
        }
        if turn.owner.strong_count() != 0 {
            return Err(Error::Busy(Some(id)));
        }
        let owner = Arc::new(());
        turn.owner = Arc::downgrade(&owner);
        Ok(Box::new(Writer {
            journal: self.clone(),
            id,
            recording: owner,
        }))
    }

    fn reader(&self, stream: &Stream) -> Result<Box<dyn StreamReader>> {
        Ok(Box::new(Reader {
            journal: self.clone(),
            stream: stream.clone(),
        }))
    }
}

impl RunWriter<StreamBatch, Receipt> for Writer<Arc<()>> {
    fn id(&self) -> RunId {
        self.id
    }

    fn commit(&mut self, batch: &StreamBatch) -> Result<Receipt> {
        let mut store = self.journal.lock();
        let Store {
            runs,
            turns,
            streams,
            ..
        } = &mut *store;
        let id = self.id;
        let turn = turns.get_mut(&id).ok_or(Error::Unknown(id))?;
        let timeline = streams.get_mut(&turn.stream).ok_or(Error::Gap)?;
        let values = std::iter::once(&batch.first).chain(&batch.rest);
        // Even a sealed writer can recover an earlier acknowledgment.
        if let Some(prior) = turn.batches.get(&batch.id) {
            if prior.private != batch.private
                || prior.snapshot != batch.snapshot
                || prior.terminal != batch.terminal
                || !timeline.facts[prior.range.clone()]
                    .iter()
                    .map(|f| &f.entry.body)
                    .eq(values)
            {
                return Err(Error::Conflict(id));
            }
            return timeline.receipt(id, &prior.range);
        }
        let run = runs.get_mut(&id).ok_or(Error::Unknown(id))?;
        if run.head.terminal.is_some() {
            return Err(Error::Ended(id));
        }
        let start = timeline.facts.len();
        let end = start + 1 + batch.rest.len();
        let receipt = timeline.receipt(id, &(start..end))?;
        let entries = Arc::make_mut(&mut run.entries);
        for value in values {
            let entry = Arc::new(Entry {
                kind: "fact".into(),
                body: value.clone(),
            });
            entries.push(entry.clone());
            timeline.facts.push(Public {
                run: id,
                entry,
                batch_end: timeline.facts.len() + 1 == end,
            });
        }
        run.head.end = Position(entries.len() as u64);
        if batch.private.is_some() {
            run.head.state.clone_from(&batch.private);
        }
        if let Some(snapshot) = &batch.snapshot {
            timeline.snapshot = Some((end, snapshot.clone()));
        }
        if batch.terminal.is_some() {
            run.head.terminal.clone_from(&batch.terminal);
            timeline.active = None;
        }
        turn.batches.insert(
            batch.id.clone(),
            Published {
                range: start..end,
                private: batch.private.clone(),
                snapshot: batch.snapshot.clone(),
                terminal: batch.terminal.clone(),
            },
        );
        Ok(receipt)
    }
}

struct Reader {
    journal: MemoryJournal,
    stream: Stream,
}

impl StreamReader for Reader {
    fn read(&self, after: Option<&Cursor>, limit: NonZeroU32) -> Result<Page> {
        let store = self.journal.lock();
        let timeline = store.streams.get(&self.stream).ok_or(Error::Gap)?;
        let mut snapshot = None;
        let (start, upper) = if let Some(cursor) = after {
            timeline.resume(cursor)?
        } else {
            let upper = timeline.facts.len();
            let mut start = 0;
            if let Some((position, value)) = &timeline.snapshot {
                start = *position;
                snapshot = Some(Fact {
                    run: timeline.facts[start - 1].run,
                    cursor: timeline.cursor(start, upper)?,
                    value: value.clone(),
                });
            }
            (start, upper)
        };
        let end = upper.min(start.saturating_add(limit.get() as usize));
        let mut facts = Vec::with_capacity(end - start);
        for index in start..end {
            let fact = &timeline.facts[index];
            facts.push(Fact {
                run: fact.run,
                cursor: timeline.cursor(index + 1, upper)?,
                value: fact.entry.body.clone(),
            });
        }
        Ok(Page {
            snapshot,
            facts,
            next: timeline.cursor(end, upper)?,
            high_water: timeline.cursor(upper, upper)?,
        })
    }
}

#[derive(Clone)]
struct Archive {
    info: ArchiveInfo,
    notes: Log<Note>,
    groups: HashMap<String, Arc<BTreeMap<String, Attachment>>>,
}

struct View {
    run: Run,
    archive: Archive,
}

impl ArchiveReader for MemoryJournal {
    fn runs(&self) -> Result<Vec<ArchiveInfo>> {
        Ok(self
            .lock()
            .archives
            .values()
            .map(|a| a.info.clone())
            .collect())
    }

    fn unfinished_runs(&self) -> Result<Vec<ArchiveInfo>> {
        Ok(self
            .lock()
            .archives
            .values()
            .filter(|a| !a.info.finished)
            .map(|a| a.info.clone())
            .collect())
    }

    fn archive(&self, id: RunId) -> Result<Box<dyn ArchiveView + '_>> {
        let store = self.lock();
        let archive = store.archives.get(&id).ok_or(Error::Unknown(id))?;
        Ok(Box::new(View {
            run: store.runs[&id].clone(),
            archive: archive.clone(),
        }))
    }
}

impl RunView for View {
    fn head(&self) -> &Head {
        self.run.head()
    }

    fn entries(&self, range: Range<Position>) -> Result<Vec<Entry>> {
        self.run.entries(range)
    }
}

impl ArchiveView for View {
    fn info(&self) -> &ArchiveInfo {
        &self.archive.info
    }

    fn notes(&self, range: Range<Position>) -> Result<Vec<Note>> {
        bounds(range.clone(), self.head().end.0 + 1)?;
        let notes = &self.archive.notes;
        let start = notes.partition_point(|n| n.at < range.start);
        let end = notes.partition_point(|n| n.at < range.end);
        Ok(notes[start..end]
            .iter()
            .map(|n| n.as_ref().clone())
            .collect())
    }

    fn attachments(&self, group: &str) -> Result<Vec<Attachment>> {
        Ok(self
            .archive
            .groups
            .get(group)
            .into_iter()
            .flat_map(|g| g.values().cloned())
            .collect())
    }
}

struct Recording {
    lease: Option<Arc<()>>,
    pending: Option<Prefix>,
}

impl Store {
    fn reject_unfinished(&self, except: Option<RunId>) -> Result<()> {
        if let Some(other) = self
            .archives
            .values()
            .find(|a| !a.info.finished && Some(a.info.id) != except)
        {
            return Err(Error::Unfinished(other.info.id));
        }
        Ok(())
    }
}

impl ForkJournal for MemoryJournal {
    fn begin_archive(&self, origin: Origin, input: &str) -> Result<Box<dyn ArchiveWriter>> {
        let mut store = self.lock();
        let pending = match origin {
            Origin::Root => None,
            Origin::Fork(prefix) => Some(prefix),
        };
        if store.archive_owner.strong_count() != 0 {
            return Err(Error::Busy(pending.as_ref().map(|p| p.parent)));
        }
        if let Some(prefix) = &pending {
            let id = prefix.parent;
            let parent = store.archives.get(&id).ok_or(Error::Unknown(id))?;
            if parent.info.revision != prefix.revision {
                return Err(Error::Changed(id));
            }
            if prefix.end > parent.info.end {
                return Err(Error::Invalid(format!(
                    "prefix exceeds run {id:?} length {}",
                    parent.info.end.0
                )));
            }
        } else {
            store.reject_unfinished(None)?;
        }
        let revision = nonce().try_into()?;
        let id = store.create(input)?;
        let lease = Arc::new(());
        store.archive_owner = Arc::downgrade(&lease);
        store.archives.insert(
            id,
            Archive {
                info: ArchiveInfo {
                    id,
                    revision,
                    parent: None,
                    end: Position(0),
                    summary: input.into(),
                    finished: false,
                },
                notes: Arc::default(),
                groups: HashMap::new(),
            },
        );
        Ok(Box::new(Writer {
            journal: self.clone(),
            id,
            recording: Recording {
                lease: Some(lease),
                pending,
            },
        }))
    }

    fn abandon(&self, id: RunId, guard: AbandonGuard, outcome: &str) -> Result<()> {
        let mut store = self.lock();
        if store.archive_owner.strong_count() != 0 {
            return Err(Error::Busy(Some(id)));
        }
        if store
            .archives
            .get(&id)
            .ok_or(Error::Unknown(id))?
            .info
            .finished
        {
            return Err(Error::Ended(id));
        }
        if guard == AbandonGuard::OnlyUnfinished {
            store.reject_unfinished(Some(id))?;
        }
        let Store { archives, runs, .. } = &mut *store;
        let info = &mut archives.get_mut(&id).ok_or(Error::Unknown(id))?.info;
        let run = runs.get_mut(&id).ok_or(Error::Unknown(id))?;
        info.revision = nonce().try_into()?;
        info.finished = true;
        outcome.clone_into(&mut info.summary);
        run.head.terminal = Some(outcome.into());
        Ok(())
    }
}

impl RunWriter<ArchiveBatch> for Writer<Recording> {
    fn id(&self) -> RunId {
        self.id
    }

    fn commit(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if self.recording.lease.is_none() {
            return Err(Error::Ended(self.id));
        }
        if batch == &ArchiveBatch::default() {
            return Err(Error::Invalid("empty commit".into()));
        }
        if self.recording.pending.is_some()
            && (!batch.changes.entries.is_empty() || !batch.notes.is_empty())
        {
            return Err(Error::Invalid(
                "publish the verified prefix before recording history".into(),
            ));
        }
        let mut store = self.journal.lock();
        let Store { archives, runs, .. } = &mut *store;
        let archive = archives.get_mut(&self.id).ok_or(Error::Unknown(self.id))?;
        let run = runs.get_mut(&self.id).ok_or(Error::Unknown(self.id))?;
        archive.info.revision = Revision::try_from(nonce())?;
        if let Some(summary) = &batch.summary {
            archive.info.summary.clone_from(summary);
        }
        if !batch.notes.is_empty() {
            let at = run.head.end;
            let notes = Arc::make_mut(&mut archive.notes);
            let first = notes
                .last()
                .filter(|n| n.at == at)
                .map_or(0, |n| n.ordinal + 1);
            for (ordinal, body) in (first..).zip(&batch.notes) {
                notes.push(Arc::new(Note {
                    at,
                    ordinal,
                    body: body.clone(),
                }));
            }
        }
        for file in &batch.attachments {
            let group = archive.groups.entry(file.group.clone()).or_default();
            Arc::make_mut(group).insert(file.name.clone(), file.clone());
        }
        archive.info.end = run.append(&batch.changes);
        if run.head.terminal.is_some() {
            archive.info.finished = true;
            self.recording.lease = None;
        }
        Ok(run.head.end)
    }
}

impl ArchiveWriter for Writer<Recording> {
    fn publish_prefix_with(&mut self, batch: &ArchiveBatch) -> Result<Position> {
        if !batch.changes.entries.is_empty() || batch.changes.terminal.is_some() {
            return Err(Error::Invalid(
                "prefix publication cannot append entries or close the run".into(),
            ));
        }
        if self.recording.lease.is_none() {
            return Err(Error::Ended(self.id));
        }
        let prefix = self
            .recording
            .pending
            .as_ref()
            .ok_or_else(|| Error::Invalid("expected an unpublished fork".into()))?;
        let mut store = self.journal.lock();
        let Store { archives, runs, .. } = &mut *store;
        // The archive lease has protected the selected revision since admission.
        let end = prefix.end;
        let parent = &runs[&prefix.parent];
        let entries = &parent.entries[bounds(Position(0)..end, parent.head.end.0)?];
        let notes = &archives[&prefix.parent].notes;
        let inherited_notes = notes.partition_point(|n| n.at < end);
        let entries = Arc::new(entries.to_vec());
        let mut notes = notes[..inherited_notes].to_vec();
        for (ordinal, body) in (0..).zip(&batch.notes) {
            notes.push(Arc::new(Note {
                at: end,
                ordinal,
                body: body.clone(),
            }));
        }
        let archive = archives.get_mut(&self.id).ok_or(Error::Unknown(self.id))?;
        let run = runs.get_mut(&self.id).ok_or(Error::Unknown(self.id))?;
        archive.info.revision = nonce().try_into()?;
        archive.info.parent = self.recording.pending.take();
        archive.info.end = end;
        if let Some(summary) = &batch.summary {
            archive.info.summary.clone_from(summary);
        }
        archive.notes = Arc::new(notes);
        for file in &batch.attachments {
            let group = archive.groups.entry(file.group.clone()).or_default();
            Arc::make_mut(group).insert(file.name.clone(), file.clone());
        }
        if let Some(state) = &batch.changes.state {
            run.head.state = Some(state.clone());
        }
        run.head.end = end;
        run.entries = entries;
        Ok(end)
    }
}
