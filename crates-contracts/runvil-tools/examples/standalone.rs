//! Standalone host example using `runvil-tools` without the prompt Engine
//! or Lua runtime.

use runvil_tools::{OfferMode, Resolution, ToolSet};
use runvil_types::{Error, ToolCall, ToolDescriptor, ToolId, ToolOutputTrust, ToolReply};
use serde_json::json;

fn main() -> Result<(), Error> {
    let local_read = ToolDescriptor::new(
        "read",
        "Read a file from the local workspace.",
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
    )
    .with_pack("local");

    let web_search = ToolId::parse("web/search")?.into_tool_info(
        "Search the web for recent documents.",
        json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"]
        }),
    );

    // Session 1: offer `local/read` statically and `web/search` dynamically.
    let mut builder = ToolSet::builder();
    builder.offer(local_read.clone(), OfferMode::Static);
    builder.offer(web_search.clone(), OfferMode::Dynamic);
    let session_one = builder.build()?;

    let advertised: Vec<&str> = session_one
        .offers()
        .iter()
        .map(|offer| offer.name.as_str())
        .collect();
    assert_eq!(
        advertised,
        ["local_read", "GetDynamicTools", "CallDynamicTool"]
    );

    let batch = [
        ToolCall::from_parts("call_1", "GetDynamicTools", json!({ "pattern": "search" }))?,
        ToolCall::from_parts(
            "call_2",
            "CallDynamicTool",
            json!({ "toolName": "web_search", "arguments": { "query": "runvil" } }),
        )?,
        ToolCall::from_parts("call_3", "web_search", json!({ "query": "direct" }))?,
        ToolCall::from_parts("call_4", "unknown_tool", json!({}))?,
    ];

    for call in batch {
        match session_one.resolve(call)? {
            Resolution::Reply(reply) => {
                let trust = reply.output.trust();
                let wire = reply.into_reply();
                println!(
                    "[{}] discovery reply (is_error={}, trust={trust:?})",
                    wire.call_id, wire.is_error
                );
            }
            Resolution::Invoke(target) => {
                // Host approves and dispatches using canonical ID + inner args,
                // and replies using the preserved outer `target.call.id`.
                assert_eq!(target.binding.id().to_string(), "web/search");
                assert_eq!(target.call.id, "call_2");
                assert_eq!(target.call.name, "web_search");
                let reply = ToolReply::text(&target.call, "fake search result");
                println!(
                    "[{}] invoked {} -> {:?}",
                    reply.call_id,
                    target.binding.id(),
                    reply.content
                );
            }
            Resolution::Unbound(call) => {
                let reply = ToolReply::error(&call, "Tool is not offered in this session.");
                println!(
                    "[{}] unbound {} -> refused (trust={:?})",
                    reply.call_id,
                    call.name,
                    ToolOutputTrust::Trusted
                );
            }
        }
    }

    // Session 2: promote the exact same `web_search` descriptor to Static.
    let mut next_builder = ToolSet::builder();
    next_builder.offer(local_read, OfferMode::Static);
    next_builder.offer(web_search, OfferMode::Static);
    let session_two = next_builder.build()?;

    let promoted: Vec<&str> = session_two
        .offers()
        .iter()
        .map(|offer| offer.name.as_str())
        .collect();
    assert_eq!(promoted, ["local_read", "web_search"]);

    let direct = ToolCall::from_parts("call_5", "web_search", json!({ "query": "promoted" }))?;
    match session_two.resolve(direct)? {
        Resolution::Invoke(target) => {
            assert_eq!(target.binding.id().to_string(), "web/search");
            assert_eq!(target.call.id, "call_5");
        }
        other => panic!("expected static invocation after promotion, got {other:?}"),
    }

    Ok(())
}
