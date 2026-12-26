//! Ask an OpenAI model one question. Set `OPENAI_API_KEY` and pass the
//! upstream model name as the first argument. Redirect stdout to capture
//! just the validated answer.

use std::io::{IsTerminal as _, stderr};
use std::sync::Arc;

use runvil_client::DirectClient;
use runvil_types::{InferenceBroker, InferenceRequest, SecretString, StreamDelta, StreamEventSink};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args()
        .nth(1)
        .ok_or("expected an OpenAI model name")?;
    let key =
        SecretString::new(std::env::var("OPENAI_API_KEY").map_err(|_| "set OPENAI_API_KEY")?)?;
    let client = DirectClient::from_slug(&format!("openai/{model}"), key)?;
    let request = InferenceRequest::prompt(client.model_id().clone(), "Why is the sky blue?");
    let interactive = stderr().is_terminal();
    let sink: Option<StreamEventSink> = if interactive {
        Some(Arc::new(|event| {
            if let Some(StreamDelta::Text(_)) = event.into_delta() {
                eprint!(".");
            }
        }))
    } else {
        None
    };
    let response = client.infer(request, sink).await?;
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
