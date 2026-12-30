//! Reconnect a subscriber. Only the Host can read private recovery state.

use runvil_journal::{Error, SqliteJournal, StreamJournal, StreamReader};
use std::{num::NonZeroU32, path::Path};

fn main() -> Result<(), Error> {
    let journal = SqliteJournal::open_existing(Path::new("chat.db"))?;
    let reader = journal.reader(&"chat".parse()?)?;
    display(&*reader)
}

fn display(reader: &dyn StreamReader) -> Result<(), Error> {
    let mut after = None;
    loop {
        let page = reader.read(after.as_ref(), NonZeroU32::MIN)?;
        if let Some(snapshot) = page.snapshot {
            println!("Snapshot: {}", snapshot.value);
        }
        for fact in page.facts {
            println!("{}", fact.value);
        }
        if page.next == page.high_water {
            break;
        }
        after = Some(page.next);
    }
    Ok(())
}
