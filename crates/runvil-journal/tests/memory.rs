//! The same Host actions and assertions run against both storage engines.

#[cfg(feature = "sqlite")]
use runvil_journal::SqliteJournal;
use runvil_journal::{
    AbandonGuard, Admission, ArchiveBatch, Attachment, Batch, Cursor, Entry, Error, ForkJournal,
    MemoryJournal, Origin, Position, Prefix, Result, Stream, StreamBatch, StreamJournal,
};
use std::num::NonZeroU32;

fn entries(bodies: &[&str]) -> Vec<Entry> {
    bodies
        .iter()
        .map(|s| Entry {
            kind: "event".into(),
            body: (*s).into(),
        })
        .collect()
}

#[test]
fn atomic_commits_and_pinned_views() -> Result<()> {
    core(&MemoryJournal::new())?;
    #[cfg(feature = "sqlite")]
    core(&SqliteJournal::memory()?)?;
    Ok(())
}

fn core(journal: &(impl StreamJournal + ForkJournal)) -> Result<()> {
    let mut writer = journal.start("input")?;
    let id = writer.id();
    assert!(matches!(journal.archive(id), Err(Error::Unknown(run)) if run == id));
    assert!(matches!(journal.resume(id), Err(Error::Unknown(run)) if run == id));
    assert!(matches!(
        writer.commit(&Batch::default()),
        Err(Error::Invalid(_))
    ));
    let state = Batch {
        state: Some("ready".into()),
        ..Batch::default()
    };
    assert_eq!(writer.commit(&state)?, Position(0));
    let old = journal.snapshot(id)?;
    let seal = Batch {
        entries: entries(&["a", "b", "c"]),
        state: Some("final".into()),
        terminal: Some("done".into()),
    };
    assert_eq!(writer.commit(&seal)?, Position(3));
    assert!(matches!(writer.commit(&state), Err(Error::Ended(run)) if run == id));
    assert_eq!(old.head().input, "input");
    assert_eq!(old.head().state, state.state);
    assert_eq!(old.head().terminal, None);
    assert!(matches!(
        old.entries(Position(0)..Position(1)),
        Err(Error::Invalid(_))
    ));
    let view = journal.snapshot(id)?;
    assert_eq!(view.head().state, seal.state);
    assert_eq!(view.head().terminal, seal.terminal);
    assert_eq!(view.entries(Position(1)..Position(3))?, seal.entries[1..]);
    assert!(view.entries(Position(3)..Position(3))?.is_empty());
    assert!(matches!(
        view.entries(Position(2)..Position(1)),
        Err(Error::Invalid(_))
    ));
    assert!(view.entries(Position(0)..Position(u64::MAX)).is_err());
    assert!(journal.runs()?.is_empty());
    Ok(())
}

#[test]
fn admission_recovery_and_frozen_public_pages() -> Result<()> {
    streams(&MemoryJournal::new(), &MemoryJournal::new())?;
    #[cfg(feature = "sqlite")]
    streams(&SqliteJournal::memory()?, &SqliteJournal::memory()?)?;
    Ok(())
}

fn streams<J: StreamJournal + Clone>(journal: &J, fresh: &J) -> Result<()> {
    let stream: Stream = "chat".parse()?;
    let key = "question".parse()?;
    let next = "follow-up".parse()?;
    let reader = journal.reader(&stream)?;
    assert!(matches!(
        reader.read(None, NonZeroU32::MIN),
        Err(Error::Gap)
    ));
    assert_eq!(journal.status(&stream, &key)?, None);
    let Admission::New(mut writer) = journal.admit(&stream, &key, "private input")? else {
        panic!("expected new turn")
    };
    let id = writer.id();
    assert!(matches!(journal.clone().resume(id), Err(Error::Busy(Some(run))) if run == id));
    assert!(
        matches!(journal.admit(&stream, &key, "changed"), Err(Error::Conflict(run)) if run == id)
    );
    assert!(
        matches!(journal.admit(&stream, &next, "next"), Err(Error::Unfinished(run)) if run == id)
    );
    let initial = reader.read(None, NonZeroU32::MAX)?;
    assert_eq!(initial.next, initial.high_water);
    assert!(initial.facts.is_empty());
    let mut batch = StreamBatch::new("intent".parse()?, "first");
    batch.push("second");
    batch.push("third");
    batch.private = Some("private state".into());
    let original = writer.commit(&batch)?;
    drop(writer);
    assert_eq!(journal.unfinished(&stream)?, [id]);
    let mut owner = journal.resume(id)?;
    assert_eq!(journal.receipt(id, &batch.id)?, Some(original.clone()));
    assert_eq!(journal.snapshot(id)?.head().state, batch.private);
    let mut changed = batch.clone();
    changed.private = Some("changed".into());
    changed.terminal = Some("rejected".into());
    assert!(matches!(owner.commit(&changed), Err(Error::Conflict(run)) if run == id));
    changed = batch.clone();
    changed.rest[1] = "rejected".into();
    assert!(matches!(owner.commit(&changed), Err(Error::Conflict(run)) if run == id));
    assert_eq!(journal.snapshot(id)?.head().state, batch.private);
    assert_eq!(journal.snapshot(id)?.head().end, Position(3));
    let page = reader.read(Some(&initial.next), NonZeroU32::MIN)?;
    assert_eq!(page.snapshot, None);
    assert_eq!(page.facts.len(), 1);
    assert_eq!(page.facts[0].value, "first");
    assert_eq!(page.next, page.facts[0].cursor);
    assert_eq!(page.high_water, original.last);
    let mut seal = StreamBatch::new("seal".parse()?, "fourth");
    seal.snapshot = Some("public recap".into());
    seal.terminal = Some("private outcome".into());
    let receipt = owner.commit(&seal)?;
    assert_eq!(owner.commit(&batch)?, original);
    assert_eq!(owner.commit(&seal)?, receipt);
    assert!(matches!(owner.commit(&changed), Err(Error::Conflict(_))));
    assert!(matches!(
        owner.commit(&StreamBatch::new("extra".parse()?, "late")),
        Err(Error::Ended(_))
    ));
    assert!(matches!(journal.resume(id), Err(Error::Ended(_))));
    assert!(journal.unfinished(&stream)?.is_empty());
    assert!(
        matches!(journal.admit(&stream, &key, "private input")?, Admission::Existing(run) if run == id)
    );
    assert_eq!(
        journal.status(&stream, &key)?.map(|s| s.terminal),
        Some(seal.terminal)
    );
    let rest = reader.read(Some(&page.next), NonZeroU32::MAX)?;
    assert_eq!(rest.next, page.high_water);
    assert_eq!(
        rest.facts
            .iter()
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["second", "third"]
    );
    let poll = reader.read(Some(&rest.next), NonZeroU32::MAX)?;
    assert_eq!(poll.facts.len(), 1);
    assert_eq!(poll.facts[0].value, "fourth");
    assert_eq!(poll.next, receipt.last);
    assert_eq!(
        journal.snapshot(id)?.entries(Position(3)..Position(4))?,
        [Entry {
            kind: "fact".into(),
            body: "fourth".into(),
        }]
    );
    let Admission::New(mut another) = journal.admit(&stream, &next, "next")? else {
        panic!("expected second turn")
    };
    another.commit(&StreamBatch::new(batch.id.clone(), "fifth"))?;
    let reload = reader.read(None, NonZeroU32::MAX)?;
    let recap = reload.snapshot.ok_or(Error::Gap)?;
    assert_eq!(recap.run, id);
    assert_eq!(recap.value, "public recap");
    assert_eq!(reload.facts.len(), 1);
    assert_eq!(reload.facts[0].run, another.id());
    assert_eq!(reload.facts[0].value, "fifth");
    assert_eq!(
        reader.read(Some(&recap.cursor), NonZeroU32::MAX)?.facts,
        reload.facts
    );
    let other = "independent".parse()?;
    journal.admit(&other, &key, "different")?;
    fresh.admit(&stream, &key, "different")?;
    for foreign in [journal.reader(&other)?, fresh.reader(&stream)?] {
        assert!(matches!(
            foreign.read(Some(&initial.next), NonZeroU32::MIN),
            Err(Error::Gap)
        ));
    }
    let bogus = Cursor::try_from(vec![1])?;
    assert!(matches!(
        reader.read(Some(&bogus), NonZeroU32::MIN),
        Err(Error::Gap)
    ));
    Ok(())
}

#[test]
fn public_cursors_omit_stream_names_and_enforce_exact_boundaries() -> Result<()> {
    cursor_privacy(&MemoryJournal::new(), &MemoryJournal::new())?;
    #[cfg(feature = "sqlite")]
    cursor_privacy(&SqliteJournal::memory()?, &SqliteJournal::memory()?)?;
    Ok(())
}

fn cursor_privacy<J: StreamJournal>(journal: &J, fresh: &J) -> Result<()> {
    let stream: Stream = "secret-account-stream-42".parse()?;
    let key = "turn-1".parse()?;
    let assert_opaque = |cursor: &Cursor| {
        assert!(!String::from_utf8_lossy(cursor.as_ref()).contains("secret-account"));
        assert_eq!(cursor.as_ref().len(), 32);
    };
    let Admission::New(mut writer) = journal.admit(&stream, &key, "private")? else {
        panic!("expected new stream admission")
    };
    let run = writer.id();
    let reader = journal.reader(&stream)?;

    let empty = reader.read(None, NonZeroU32::MIN)?;
    assert!(empty.facts.is_empty());
    assert_opaque(&empty.next);
    assert_opaque(&empty.high_water);

    let mut first_batch = StreamBatch::new("b1".parse()?, "a");
    first_batch.push("b");
    first_batch.push("c");
    let first_receipt = writer.commit(&first_batch)?;
    assert_opaque(&first_receipt.first);
    assert_opaque(&first_receipt.last);
    assert_eq!(
        journal.receipt(run, &first_batch.id)?,
        Some(first_receipt.clone())
    );

    let page1 = reader.read(None, NonZeroU32::MIN)?;
    assert_eq!(page1.facts.len(), 1);
    assert_eq!(page1.facts[0].value, "a");
    assert_opaque(&page1.facts[0].cursor);
    assert_opaque(&page1.next);
    assert_opaque(&page1.high_water);
    assert_eq!(page1.high_water, first_receipt.last);

    let mut second_batch = StreamBatch::new("b2".parse()?, "d");
    second_batch.snapshot = Some("abcd".into());
    let second_receipt = writer.commit(&second_batch)?;
    assert_opaque(&second_receipt.first);
    assert_opaque(&second_receipt.last);

    // Resuming an in-progress page stays bounded by the original high-water mark.
    let page2 = reader.read(Some(&page1.next), NonZeroU32::MAX)?;
    assert_eq!(
        page2
            .facts
            .iter()
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["b", "c"]
    );
    for fact in &page2.facts {
        assert_opaque(&fact.cursor);
    }
    assert_opaque(&page2.next);
    assert_opaque(&page2.high_water);
    assert_eq!(page2.next, page1.high_water);

    let page3 = reader.read(Some(&page2.next), NonZeroU32::MAX)?;
    assert_eq!(page3.facts.len(), 1);
    assert_eq!(page3.facts[0].value, "d");
    assert_opaque(&page3.facts[0].cursor);
    assert_opaque(&page3.next);
    assert_eq!(page3.next, second_receipt.last);

    let from_receipt = reader.read(Some(&first_receipt.first), NonZeroU32::MAX)?;
    assert_eq!(
        from_receipt
            .facts
            .iter()
            .map(|f| f.value.as_str())
            .collect::<Vec<_>>(),
        ["b", "c", "d"]
    );
    assert!(
        reader
            .read(Some(&second_receipt.last), NonZeroU32::MAX)?
            .facts
            .is_empty()
    );

    let reloaded = reader.read(None, NonZeroU32::MAX)?;
    let snap = reloaded.snapshot.ok_or(Error::Gap)?;
    assert_opaque(&snap.cursor);

    let other: Stream = "other-stream".parse()?;
    journal.admit(&other, &key, "other")?;
    fresh.admit(&stream, &key, "other")?;
    for foreign in [journal.reader(&other)?, fresh.reader(&stream)?] {
        for cursor in [
            &empty.next,
            &page1.next,
            &first_receipt.first,
            &second_receipt.last,
        ] {
            assert!(matches!(
                foreign.read(Some(cursor), NonZeroU32::MIN),
                Err(Error::Gap)
            ));
        }
    }

    let raw = page1.next.as_ref();
    let mut trailing_byte = raw.to_vec();
    trailing_byte.push(0);
    let mut trailing_name = raw.to_vec();
    trailing_name.extend_from_slice(stream.as_ref().as_bytes());
    for invalid in [
        vec![0_u8],
        raw[..16].to_vec(),
        raw[..31].to_vec(),
        trailing_byte,
        trailing_name,
    ] {
        let bad = Cursor::try_from(invalid)?;
        assert!(matches!(
            reader.read(Some(&bad), NonZeroU32::MIN),
            Err(Error::Gap)
        ));
    }
    Ok(())
}

fn file(name: &str, value: u8) -> Attachment {
    Attachment {
        group: "files".into(),
        name: name.into(),
        bytes: vec![value],
    }
}

fn selection(
    journal: &impl ForkJournal,
    parent: runvil_journal::RunId,
    end: u64,
) -> Result<Prefix> {
    Ok(Prefix {
        parent,
        revision: journal.archive(parent)?.info().revision.clone(),
        end: Position(end),
    })
}

#[test]
fn verified_prefix_boundaries_and_local_attachments() -> Result<()> {
    forks(&MemoryJournal::new())?;
    #[cfg(feature = "sqlite")]
    forks(&SqliteJournal::memory()?)?;
    Ok(())
}

fn forks(journal: &impl ForkJournal) -> Result<()> {
    let mut root = journal.begin_archive(Origin::Root, "root")?;
    let id = root.id();
    assert!(matches!(root.publish_prefix(), Err(Error::Invalid(_))));
    assert!(matches!(
        root.commit(&ArchiveBatch::default()),
        Err(Error::Invalid(_))
    ));
    root.commit(&ArchiveBatch {
        notes: vec!["one".into()],
        attachments: vec![file("z", 0)],
        ..ArchiveBatch::default()
    })?;
    let pinned = journal.archive(id)?;
    root.commit(&ArchiveBatch {
        changes: Batch {
            entries: entries(&["a", "b"]),
            ..Batch::default()
        },
        notes: vec!["two".into(), "three".into()],
        attachments: vec![file("a", 1), file("z", 2)],
        ..ArchiveBatch::default()
    })?;
    root.commit(&ArchiveBatch {
        changes: Batch {
            terminal: Some("done".into()),
            ..Batch::default()
        },
        notes: vec!["at cut".into()],
        ..ArchiveBatch::default()
    })?;
    assert_eq!(pinned.attachments("files")?, [file("z", 0)]);
    assert_eq!(pinned.notes(Position(0)..Position(1))?.len(), 1);
    let view = journal.archive(id)?;
    assert_ne!(pinned.info().revision, view.info().revision);
    assert_eq!(view.attachments("files")?, [file("a", 1), file("z", 2)]);
    assert_eq!(view.notes(Position(0)..Position(3))?[3].body, "at cut");
    assert!(matches!(
        view.notes(Position(0)..Position(4)),
        Err(Error::Invalid(_))
    ));
    let prefix = selection(journal, id, 2)?;
    let mut child = journal.begin_archive(Origin::Fork(prefix.clone()), "child")?;
    child.commit(&ArchiveBatch {
        changes: Batch {
            state: Some("setup".into()),
            ..Batch::default()
        },
        ..ArchiveBatch::default()
    })?;
    let before = journal.archive(child.id())?;
    assert_eq!(before.info().parent, None);
    let rejected = ArchiveBatch {
        changes: Batch {
            entries: entries(&["early"]),
            state: Some("rejected".into()),
            terminal: Some("rejected".into()),
        },
        summary: Some("rejected".into()),
        attachments: vec![file("early", 3)],
        notes: vec!["early".into()],
    };
    assert!(matches!(child.commit(&rejected), Err(Error::Invalid(_))));
    let unchanged = journal.archive(child.id())?;
    assert_eq!(unchanged.info(), before.info());
    assert_eq!(unchanged.head(), before.head());
    assert!(unchanged.attachments("files")?.is_empty());
    assert!(unchanged.notes(Position(0)..Position(1))?.is_empty());
    assert_eq!(child.publish_prefix()?, Position(2));
    assert!(matches!(child.publish_prefix(), Err(Error::Invalid(_))));
    let mut local = ArchiveBatch {
        changes: Batch {
            entries: entries(&["c"]),
            ..Batch::default()
        },
        notes: vec!["local".into()],
        ..ArchiveBatch::default()
    };
    assert_eq!(child.commit(&local)?, Position(3));
    assert_eq!(before.head().end, Position(0));
    let after = journal.archive(child.id())?;
    assert_eq!(after.info().parent, Some(prefix));
    assert_eq!(after.head().state.as_deref(), Some("setup"));
    assert_eq!(
        after.entries(Position(1)..Position(3))?,
        entries(&["b", "c"])
    );
    assert!(after.attachments("files")?.is_empty());
    let notes = after.notes(Position(0)..Position(4))?;
    assert_eq!(
        notes
            .iter()
            .map(|n| (n.at.0, n.ordinal, n.body.as_str()))
            .collect::<Vec<_>>(),
        [
            (0, 0, "one"),
            (0, 1, "two"),
            (0, 2, "three"),
            (2, 0, "local")
        ]
    );
    let shorter = selection(journal, child.id(), 1)?;
    drop(child);
    let mut nested = journal.begin_archive(Origin::Fork(shorter), "nested")?;
    nested.publish_prefix()?;
    local.changes.entries = entries(&["new"]);
    nested.commit(&local)?;
    assert_eq!(
        journal
            .snapshot(nested.id())?
            .entries(Position(0)..Position(2))?,
        entries(&["a", "new"])
    );
    let cut_sel = selection(journal, nested.id(), 2)?;
    drop(nested);
    let mut boundary = journal.begin_archive(Origin::Fork(cut_sel.clone()), "boundary")?;
    assert!(matches!(
        boundary.publish_prefix_with(&ArchiveBatch {
            changes: Batch {
                entries: entries(&["no"]),
                ..Batch::default()
            },
            ..ArchiveBatch::default()
        }),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        boundary.publish_prefix_with(&ArchiveBatch {
            changes: Batch {
                state: Some("published-state".into()),
                ..Batch::default()
            },
            summary: Some("published-summary".into()),
            notes: vec!["cut-note".into()],
            attachments: vec![file("cut-att", 9)],
        })?,
        Position(2)
    );
    let bview = journal.archive(boundary.id())?;
    assert_eq!(bview.info().parent, Some(cut_sel));
    assert_eq!(bview.info().summary, "published-summary");
    assert_eq!(bview.head().state.as_deref(), Some("published-state"));
    assert_eq!(bview.attachments("files")?, [file("cut-att", 9)]);
    assert_eq!(bview.notes(Position(2)..Position(3))?[0].body, "cut-note");
    Ok(())
}

#[test]
fn archive_ownership_selection_and_settlement() -> Result<()> {
    settlement(&MemoryJournal::new())?;
    #[cfg(feature = "sqlite")]
    settlement(&SqliteJournal::memory()?)?;
    Ok(())
}

fn settlement(journal: &(impl ForkJournal + Clone)) -> Result<()> {
    let _independent = journal.start("ordinary run")?;
    let mut root = journal.begin_archive(Origin::Root, "input")?;
    let id = root.id();
    let peer = journal.clone();
    assert!(matches!(
        peer.begin_archive(Origin::Root, "busy"),
        Err(Error::Busy(None))
    ));
    assert!(
        matches!(peer.abandon(id, AbandonGuard::Selected, "busy"), Err(Error::Busy(Some(run))) if run == id)
    );
    let old = selection(journal, id, 0)?;
    root.commit(&ArchiveBatch {
        notes: vec!["stop".into()],
        ..ArchiveBatch::default()
    })?;
    drop(root);
    assert!(matches!(
        peer.begin_archive(Origin::Root, "interrupted"),
        Err(Error::Unfinished(run)) if run == id
    ));
    assert_eq!(journal.runs()?.len(), 1);
    assert!(
        matches!(peer.begin_archive(Origin::Fork(old), "stale"), Err(Error::Changed(run)) if run == id)
    );
    let past = selection(journal, id, 1)?;
    assert!(matches!(
        peer.begin_archive(Origin::Fork(past), "beyond"),
        Err(Error::Invalid(_))
    ));
    let selected = selection(journal, id, 0)?;
    let mut child = peer.begin_archive(Origin::Fork(selected.clone()), "failed")?;
    child.commit(&ArchiveBatch {
        changes: Batch {
            terminal: Some("failure".into()),
            ..Batch::default()
        },
        ..ArchiveBatch::default()
    })?;
    assert!(matches!(child.publish_prefix(), Err(Error::Ended(_))));
    assert_eq!(journal.archive(child.id())?.info().parent, None);
    let mut empty = journal.begin_archive(Origin::Fork(selected.clone()), "empty")?;
    assert_eq!(empty.publish_prefix()?, Position(0));
    let other = empty.id();
    drop(empty);
    let listing = journal.runs()?;
    assert_eq!(
        listing.iter().map(|a| a.id).collect::<Vec<_>>(),
        [id, child.id(), other]
    );
    assert_eq!(listing[2].parent, Some(selected.clone()));
    assert!(
        matches!(peer.abandon(id, AbandonGuard::OnlyUnfinished, "ambiguous"), Err(Error::Unfinished(run)) if run == other)
    );
    assert_eq!(journal.runs()?, listing);
    peer.abandon(other, AbandonGuard::Selected, "cancelled")?;
    journal.abandon(id, AbandonGuard::OnlyUnfinished, "abandoned")?;
    assert!(
        matches!(peer.begin_archive(Origin::Fork(selected), "stale"), Err(Error::Changed(run)) if run == id)
    );
    let final_view = peer.archive(id)?;
    assert!(final_view.info().finished);
    assert_eq!(final_view.info().summary, "abandoned");
    assert_eq!(final_view.head().terminal.as_deref(), Some("abandoned"));
    assert!(matches!(
        peer.abandon(id, AbandonGuard::Selected, "again"),
        Err(Error::Ended(_))
    ));
    drop(final_view);
    let next = peer.begin_archive(Origin::Root, "new root")?;
    assert_ne!(next.id(), id);
    Ok(())
}
