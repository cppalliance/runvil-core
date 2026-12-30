//! Admit one turn. Only a new, durably recorded attempt may reach the Plugin.

use runvil_journal::{Admission, Error, Journal, SqliteJournal, StreamBatch, StreamJournal};

fn main() -> Result<(), Error> {
    let journal = SqliteJournal::memory()?;
    let stream = "chat".parse()?;
    let submission = "turn-42".parse()?;
    let mut writer = match journal.admit(&stream, &submission, "user input")? {
        Admission::New(writer) => writer,
        Admission::Existing(id) => {
            println!("Prior outcome: {:?}", journal.snapshot(id)?.head().terminal);
            return Ok(());
        }
    };

    writer.commit(&StreamBatch::new(
        "intent".parse()?,
        "attempt A, revision 7",
    ))?;
    // The Plugin asks for review before changing the resource.
    writer.commit(&StreamBatch::new("review".parse()?, "asked about A"))?;
    writer.commit(&StreamBatch::new("decision".parse()?, "allowed A once"))?;
    // Only now release the decision. A crash before the result needs reconciliation.
    let mut result = StreamBatch::new("result".parse()?, "A confirmed");
    result.push("reply");
    result.private = Some("user input + reply".into());
    result.snapshot = Some("reply".into());
    result.terminal = Some("completed".into());
    writer.commit(&result)?;
    // Simulate a lost acknowledgment. The Host resolves storage without
    // invoking the Plugin again, even after the terminal commit.
    drop(writer);
    let status = journal.status(&stream, &submission)?.ok_or(Error::Gap)?;
    assert!(journal.receipt(status.run, &result.id)?.is_some());
    assert_eq!(status.terminal.as_deref(), Some("completed"));
    Ok(())
}
