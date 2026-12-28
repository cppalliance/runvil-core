//! The context a tool call lends its Pack: the Pack writes the files of
//! the setup's filesystem through the SDK, where the Host reads
//! them after the run, those files and the run's store share no file,
//! and `cx.caller()` names the section's script as the caller.

use std::sync::Arc;

use harness_runner::recorder::MemoryRecorder;
use runvil_engine::vfs::{Origin, VfsRef};
use runvil_plugin_sdk::{self as sdk, Pack, ToolInfo, ToolOutput};
use runvil_types::BoxFuture;
use serde_json::json;

use crate::prepare::{report_of, setup_over};

/// What the fixture tool writes to `/from-tool.md`.
const WRITTEN: &str = "written through the context";

/// A prompt that writes `from-store.md` to its store, calls the fixture
/// tool by id from the section's script, and returns the tool's answer
/// beside whether its store holds the file the tool wrote.
const CALLS_RECORD: &str = "---\nname: calls-record\ndescription: d\nrunvil: 0\n\
    uses:\n  - tests/context\n---\n\n\
    ## Only\n\n```lua\n\
    store.write('from-store.md', 'kept in the store')\n\
    local answer = tools.call('context/record')\n\
    return answer .. '|' .. tostring(store.exists('from-tool.md'))\n```\n";

/// The fixture Pack `context`: one tool, `context/record`, which writes
/// [`WRITTEN`] to `/from-tool.md` through the files its call lends it
/// and answers with the caller its origin names beside whether those
/// files hold `/from-store.md`.
#[derive(Clone)]
struct Record;
impl Pack for Record {
    fn tools(&self) -> Vec<ToolInfo> {
        vec![
            ToolInfo::new(
                "record",
                "Write a file through the call's files and name the caller.",
                json!({"type":"object","properties":{}}),
            )
            .with_changes_files(true),
        ]
    }
    fn call<'a>(
        &'a self,
        cx: sdk::ToolCall<'a>,
    ) -> BoxFuture<'a, Result<ToolOutput, sdk::ToolError>> {
        Box::pin(async move {
            let refused = |error: sdk::FileError| {
                sdk::ToolError::new(sdk::ToolErrorKind::Other, format!("record: {error}"))
            };
            cx.write("/from-tool.md", WRITTEN.as_bytes())
                .await
                .map_err(refused)?;
            let stored = match cx.stat("/from-store.md").await {
                Ok(_) => true,
                Err(e) if e.kind() == sdk::FileErrorKind::NotFound => false,
                Err(e) => return Err(refused(e)),
            };
            Ok(ToolOutput::trusted(format!("{:?}|{}", cx.caller(), stored)))
        })
    }
}

#[tokio::test]
async fn a_tool_writes_the_setups_filesystem_through_its_context_and_shares_no_file_with_the_store()
{
    let vfs = VfsRef::default();
    let setup = setup_over(&Arc::new(MemoryRecorder::new())).vfs(vfs.clone());
    let report = report_of(
        CALLS_RECORD,
        crate::support::linked!(Record, Record, "tests/context"),
        setup,
    )
    .await;
    assert_eq!(
        report.result,
        Ok("Script|false|false".to_owned()),
        "the tool's origin names the script, the tool finds no file the store wrote, and the \
         store holds no file the tool wrote"
    );

    let files = vfs.acquire(Origin::new("tool context test")).unwrap();
    assert_eq!(
        files.read_string("/from-tool.md"),
        Ok(WRITTEN.to_owned()),
        "the Host reads the tool's file from the setup's filesystem after the run"
    );
}
