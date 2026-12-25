//! Run the shipped `hello.md` through the Harness over real HTTP.
//! CI starts CheapSeek and sets `CHEAPSEEK_BASE_URL` to its loopback API
//! root, including `/v1`.

use std::env;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use harness_client::{BaseUrl, Dialect, DirectClient, Endpoint, ProviderSpec, TokioTimer};
use runvil::harness::{FindTextPrompt, MemoryRecorder};
use runvil::{Harness, Host, RunSetup};

/// The name the Host finds the shipped prompt by.
const HELLO: &str = "hello.md";

async fn run_hello(client: DirectClient) -> Result<String, Box<dyn Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../prompts")
        .join(HELLO);
    let hello =
        // lint-allow(flattened-error): adds file path context to test failure
        fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let host = Host::builder(FindTextPrompt::new(HELLO, hello)).build();
    let prompt = host.parse(HELLO)?;
    let setup = RunSetup::new(
        Arc::new(MemoryRecorder::new()),
        Arc::new(client),
        Arc::new(TokioTimer),
    );
    let report = Harness::new(host, prompt, setup).run().await?;
    Ok(report.result?)
}

#[tokio::test]
#[ignore = "start CheapSeek and set CHEAPSEEK_BASE_URL"]
async fn a_host_runs_hello_directly_against_cheapseek() -> Result<(), Box<dyn Error>> {
    let root =
        env::var("CHEAPSEEK_BASE_URL").expect("set CHEAPSEEK_BASE_URL to CheapSeek's API root");
    let base_url = BaseUrl::new(&root)?;
    assert!(base_url.is_loopback(), "CheapSeek must run on loopback");
    let provider = ProviderSpec {
        name: "cheapseek".into(),
        display_name: "CheapSeek".into(),
        base_url,
        key_env: String::new(),
        dialect: Dialect::OpenAi,
    };
    let endpoint = Endpoint::from_provider(Arc::new(provider), None)?;
    let client = DirectClient::from_endpoint(endpoint, "cheapseek")?;
    let text = run_hello(client).await?;
    assert!(!text.trim().is_empty(), "CheapSeek must return text");
    Ok(())
}
