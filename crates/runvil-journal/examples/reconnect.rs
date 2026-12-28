//! Inspect a turn by submission. Report uncertainty without acquiring a writer.

use runvil_journal::{Error, Journal};
use std::num::NonZeroU32;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let reader = Journal::open_read_only("chat.db").await?;
    let Some(status) = reader.status("chat".parse()?, "turn-42".parse()?).await? else {
        println!("Unknown submission");
        return Ok(());
    };
    let mut after = None;
    loop {
        let page = reader.read("chat".parse()?, after, NonZeroU32::MIN).await?;
        if let Some(snapshot) = page.snapshot {
            println!("Snapshot: {}", snapshot.value);
        }
        for fact in page.facts {
            if fact.run == status.run {
                println!("{}", fact.value);
            }
        }
        if page.next == page.high_water {
            break;
        }
        after = Some(page.next);
    }
    match status.terminal {
        Some(outcome) => println!("Recorded outcome: {outcome}"),
        None => println!("Unfinished at lookup. Reconcile outstanding attempts with the Plugin."),
    }
    Ok(())
}
