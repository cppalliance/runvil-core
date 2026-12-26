//! A Host runs one prompt through a Harness: it builds a Host over a
//! finder that serves its one prompt, with no Plugin, so its only Packs
//! are the built-ins, parses the prompt by its name, hands the
//! run a recorder, the stock offline broker, the stock tokio timer, and
//! the operator's name, and prints the greeting the prompt returns.

use std::sync::Arc;

use harness_client::TokioTimer;
use runvil::harness::{FindTextPrompt, MemoryRecorder};
use runvil::{Harness, Host, RunSetup};
use runvil_types::OfflineInferenceBroker;

/// The name the Host finds the greeting prompt by.
const GREET_NAME: &str = "greet.md";

/// Returns a greeting for the name its `text` argument holds.
const GREET: &str = concat!(
    "---\nname: greet\ndescription: Greets the operator by name\nrunvil: 0\n",
    "---\n\n## Answer\n\n```lua\n",
    "return 'Hello, ' .. args.text .. '.'\n",
    "```\n",
);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Build the Host once. The builder takes how the Host finds
    //    prompts: a stock finder that serves the one prompt under its
    //    name and finds no other. This Host names no Plugin, so its Packs
    //    are the two built-ins. `build` returns the Host inside an `Arc`,
    //    which every run shares.
    let host = Host::builder(FindTextPrompt::new(GREET_NAME, GREET)).build();

    // 2. Find the prompt by its name and parse it.
    let prompt = host.parse(GREET_NAME)?;

    // 3. Give this run an `Arc` for each service and the operator's name.
    //    The prompt runs offline. To reuse a broker across runs, create
    //    its `Arc` once and pass `broker.clone()` to each setup.
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(OfflineInferenceBroker),
        Arc::new(TokioTimer),
    )
    .args(r#"{"text":"desk"}"#);

    // 4. Run it to its end; the Harness is spent. The first `?` is a
    //    recorder's refusal, and the second is how the run ended. A Host
    //    that wants the run's id or its unread messages keeps the report.
    let greeting = Harness::new(host, prompt, setup).run().await?.result?;
    assert_eq!(greeting, "Hello, desk.");
    println!("{greeting}");
    Ok(())
}
