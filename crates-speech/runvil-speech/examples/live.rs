//! Replay one raw 24 kHz mono PCM16LE recording at microphone speed.

mod common;

use runvil_speech::{CancellationToken, Event, Speech};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (cache, bytes) = common::input()?;
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("incomplete PCM16 sample".into());
    }
    let samples: Vec<_> = pairs.iter().copied().map(i16::from_le_bytes).collect();
    let speech = Speech::prepare(&cache, |_| {}, CancellationToken::new()).await?;
    let result = dictate(&speech, &samples).await;
    speech.shutdown().await?;
    result
}

async fn dictate(speech: &Speech, samples: &[i16]) -> Result<(), Box<dyn std::error::Error>> {
    let mut session = speech.listen("")?;
    let mut chunks = samples.chunks(2400);
    let mut clock = tokio::time::interval(Duration::from_millis(100));
    let mut recording = true;
    loop {
        tokio::select! {
            _ = clock.tick(), if recording => {
                if let Some(chunk) = chunks.next() {
                    session.append(chunk).await?;
                } else {
                    session.commit().await?;
                    recording = false;
                }
            }
            event = session.recv() => match event? {
                Event::Hypothesis(h) => println!("{}{}[{}]", h.finalized, h.agreed, h.tentative),
                Event::Completed { transcript, .. } => {
                    println!("{transcript}");
                    return Ok(());
                }
                Event::Failed { message, .. } => return Err(message.into()),
            }
        }
    }
}
