//! Review a search before the first read and show its progress.

use runvil_plugin_sdk::testing::{self, Decision, Files};
use runvil_plugin_sdk::{
    BoxFuture, Pack, PackInfo, PermissionRequest, Plugin, Refusal, ToolCall, ToolError,
    ToolErrorKind, ToolInfo, ToolOutput,
};

struct Search;

impl Plugin for Search {
    const NAME: &'static str = "search";
    const VERSION: &'static str = "1";
    const PACKS: &'static [PackInfo] = &[PackInfo::new("example/search")];

    fn load(_: &str) -> Result<Self, Refusal> {
        Ok(Self)
    }

    fn new_pack(&self, _: &str, _: &str) -> Result<Box<dyn Pack>, Refusal> {
        Ok(Box::new(Self))
    }
}

impl Pack for Search {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![ToolInfo::new(
            "search",
            "Find TODO in main.rs.",
            serde_json::json!({"type":"object","properties":{}}),
        )]
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            let path = "/src/main.rs";
            let pattern = "TODO";
            call.request_permission(|| {
                PermissionRequest::new("files.search", path).detail("Text to find", pattern)
            })
            .await?;
            let bytes = call
                .read(path)
                .await
                .map_err(|e| ToolError::new(ToolErrorKind::Other, e.text()))?;
            let text = String::from_utf8_lossy(&bytes);
            let matches = text
                .lines()
                .filter(|line| line.contains(pattern))
                .collect::<Vec<_>>();
            call.emit("1 file searched\n");
            Ok(ToolOutput::untrusted(matches.join("\n")))
        })
    }
}

fn main() -> Result<(), testing::Failure> {
    let loaded = testing::load::<Search>()?;
    let pack = loaded
        .new_pack("example/search")?
        .with_files(Files::new().file("/src/main.rs", "// TODO: add tests\nfn main() {}"));
    for decision in [Decision::Deny, Decision::AllowOnce] {
        let result = pack
            .start("search", "{}")
            .with_approval(move |request| {
                println!(
                    "Allow {:?} on {:?} with {:?}? {decision:?}",
                    request.action(),
                    request.target(),
                    request.details()
                );
                decision
            })
            .with_output(|text| print!("{text}"))
            .run()?;
        match result {
            Ok(output) => println!("{}", output.text()),
            Err(error) => println!("{error}"),
        }
    }
    Ok(())
}
