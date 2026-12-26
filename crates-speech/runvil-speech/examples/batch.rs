//! Run with a cache directory and a 16 kHz mono WAV file.

mod common;

use runvil_speech::{CancellationToken, Speech};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (cache, wav) = common::input()?;
    let speech = Speech::prepare(
        &cache,
        |progress| {
            if progress.downloaded == 0 || Some(progress.downloaded) == progress.total {
                eprintln!("{}", progress.label);
            }
        },
        CancellationToken::new(),
    )
    .await?;
    let transcript = speech.transcribe(&wav, "").await;
    speech.shutdown().await?;
    println!("{}", transcript?);
    Ok(())
}
