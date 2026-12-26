//! Ask an OpenAI model one question. Set `OPENAI_API_KEY` and pass the
//! upstream model name as the first argument. Redirect stdout to capture
//! just the validated answer.

use std::io::{IsTerminal as _, stderr};
use std::sync::Arc;

use runvil_client::Model;
use runvil_types::{SecretString, StreamDelta, StreamEventSink};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::args()
        .nth(1)
        .ok_or("expected an OpenAI model name")?;
    let key =
        SecretString::new(std::env::var("OPENAI_API_KEY").map_err(|_| "set OPENAI_API_KEY")?)?;
    let model = Model::from_slug(&format!("openai/{name}"), key)?;
    let interactive = stderr().is_terminal();
    let call = model.infer("Why is the sky blue?");
    let response = if interactive {
        let sink: StreamEventSink = Arc::new(|event| {
            if let Some(StreamDelta::Text(_)) = event.into_delta() {
                eprint!(".");
            }
        });
        call.on_event(sink).await?
    } else {
        call.await?
    };
    if interactive {
        eprintln!();
    }
    println!("{}", response.visible_text());
    if let Some(usage) = response.usage() {
        eprintln!(
            "{} prompt tokens, {} reply tokens",
            usage.prompt_tokens, usage.completion_tokens
        );
    }
    Ok(())
}
