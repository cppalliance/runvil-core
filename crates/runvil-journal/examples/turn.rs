//! Admit one turn. Only a new, durably recorded attempt may reach the Plugin.

use runvil_journal::{Batch, Begin, Error, Journal};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let journal = Journal::memory().await?;
    let stream = "chat".parse()?;
    let submission = "turn-42".parse()?;
    let mut writer = match journal.begin(stream, submission, "user input").await? {
        Begin::New(writer) => writer,
        Begin::Existing(id) => {
            let previous = journal.recover(id).await?;
            println!("Prior outcome: {:?}", previous.status.terminal);
            return Ok(());
        }
    };

    writer
        .commit(Batch::new("intent".parse()?, "attempt A, revision 7"))
        .await?;
    // The Plugin asks for review before changing the resource.
    writer
        .commit(Batch::new("review".parse()?, "asked about A"))
        .await?;
    writer
        .commit(Batch::new("decision".parse()?, "allowed A once"))
        .await?;
    // Only now release the decision. A crash before the result needs reconciliation.
    let mut result = Batch::new("result".parse()?, "A confirmed");
    result.push("reply");
    result.private = Some("user input + reply".into());
    result.snapshot = Some("reply".into());
    result.terminal = Some("completed".into());
    let receipt = writer.commit(result).await?;
    assert_eq!(
        journal.receipt(writer.run(), "result".parse()?).await?,
        Some(receipt)
    );
    Ok(())
}
