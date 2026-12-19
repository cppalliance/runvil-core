//! Sends one question to the server that `RUNVIL_GATEWAY_URL` names, prints
//! the answer as it streams in, and prints the token counts.
//!
//! Set `RUNVIL_GATEWAY_URL` to the server's API root, for example
//! `http://127.0.0.1:8081/v1`, and `RUNVIL_GATEWAY_API_KEY` to its key when it
//! needs one. Pass the model name as the first argument.

use runvil_client::{CompletionOptions, CompletionResult, Delta, Gateway, Message, Role};

#[tokio::main]
async fn main() -> Result<(), runvil_client::Error> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "default".to_owned());
    let client = Gateway::find_env()?.client();
    let completion = client
        .complete(
            &[Message::text(Role::User, "Why is the sky blue?")],
            None,
            &CompletionOptions::new(model),
            |delta| {
                if let Delta::Text(text) = delta {
                    print!("{text}");
                }
            },
        )
        .await?;
    println!();
    match completion.result() {
        CompletionResult::Text(_) => {}
        CompletionResult::ToolCalls(calls) => {
            println!("the model asked for {} tool calls", calls.len());
        }
    }
    if let Some(usage) = completion
        .metrics()
        .and_then(|metrics| metrics.usage.as_ref())
    {
        println!(
            "{} prompt tokens, {} reply tokens",
            usage.prompt_tokens, usage.completion_tokens
        );
    }
    Ok(())
}
