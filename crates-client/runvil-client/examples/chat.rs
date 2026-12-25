//! Sends one question to the server that `RUNVIL_GATEWAY_URL` names, prints
//! progress on an interactive terminal, and reports the token counts.
//! Redirect stdout to capture just the validated answer.
//!
//! Set `RUNVIL_GATEWAY_URL` to the server's API root, for example
//! `http://127.0.0.1:8081/v1`, and `RUNVIL_GATEWAY_API_KEY` to its key when it
//! needs one. Pass the model name as the first argument.

use std::io::{IsTerminal as _, stderr};
use std::sync::Arc;

use runvil_client::{Delta, EventSink, Gateway, InferenceBroker, InferenceRequest, ModelId};

#[tokio::main]
async fn main() -> Result<(), runvil_client::Error> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "default".to_owned());
    let client = Gateway::find_env()?.client();
    let request = InferenceRequest::prompt(ModelId::gateway(model)?, "Why is the sky blue?");
    let interactive = stderr().is_terminal();
    let sink: Option<EventSink> = if interactive {
        Some(Arc::new(|event| {
            if let Some(Delta::Text(_)) = event.into_delta() {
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
