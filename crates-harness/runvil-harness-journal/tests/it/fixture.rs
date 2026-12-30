use std::sync::Arc;

use runvil_harness_journal::Journal;
use runvil_journal::{ArchiveBatch, Entry, Origin, SqliteJournal};
use serde_json::{Value, json};

use crate::common::Recording;

impl Recording {
    pub(crate) fn entries_mut(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.batches.iter_mut().flat_map(|b| &mut b.changes.entries)
    }

    pub(crate) fn edit_entry(&mut self, seq: usize, edit: impl FnOnce(&mut Value)) {
        let entry = self.entries_mut().nth(seq).unwrap();
        edit_json(&mut entry.body, edit);
    }

    pub(crate) fn insert_stop(&mut self, position: usize, check: Value, at: &str) {
        let (index, offset) = self
            .batches
            .iter()
            .enumerate()
            .flat_map(|(i, batch)| (0..batch.changes.entries.len()).map(move |offset| (i, offset)))
            .nth(position)
            .unwrap();
        // A stop may target the middle of a batch of adjacent events.
        if offset > 0 {
            let suffix = self.batches[index].changes.entries.split_off(offset);
            let prefix = std::mem::replace(&mut self.batches[index].changes.entries, suffix);
            let mut before = ArchiveBatch {
                notes: std::mem::take(&mut self.batches[index].notes),
                ..ArchiveBatch::default()
            };
            before.changes.entries = prefix;
            self.batches.insert(index, before);
        }
        let mut note = json!({"kind":"stop","at": at, "reached": 0});
        note["check"] = check;
        self.batches.insert(
            index + usize::from(offset > 0),
            ArchiveBatch {
                notes: vec![note.to_string()],
                ..ArchiveBatch::default()
            },
        );
    }

    pub(crate) fn restore(&self) -> Journal {
        let db = Arc::new(SqliteJournal::memory().unwrap());
        self.restore_into(db.as_ref());
        Journal::from_backend(db)
    }

    pub(crate) fn interrupted(&self, cut: usize) -> Journal {
        let db = Arc::new(SqliteJournal::memory().unwrap());
        drop(self.interrupt(db.as_ref(), Origin::Root, cut));
        Journal::from_backend(db)
    }
}

pub(crate) fn edit_json(body: &mut String, edit: impl FnOnce(&mut Value)) {
    let mut value = serde_json::from_str(body).unwrap();
    edit(&mut value);
    *body = value.to_string();
}
