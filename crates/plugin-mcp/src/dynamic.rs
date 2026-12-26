//! The one Pack over every configured server: its two static tools, the
//! listing `get_dynamic_tools` answers, and the call `call_dynamic_tool`
//! routes to one server's tool.

use std::collections::BTreeMap;
use std::sync::Arc;

use rmcp::model::JsonObject;
use rmcp::service::{Peer, RoleClient};
use runvil_plugin::{Pack, ToolContext};
use runvil_types::{
    BoxFuture, Error, ErrorCode, PackId, ToolCaller, ToolDescriptor, ToolId, ToolOutput,
};
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;

use crate::server::{self, Server, State};

/// The listing tool's name under the Pack id.
const GET: &str = "get_dynamic_tools";

/// The calling tool's name under the Pack id.
const CALL: &str = "call_dynamic_tool";

const GET_DESCRIPTION: &str = "List the tools of the configured MCP servers. With no arguments, \
     list each server's namespace, status, and tool names; with namespace, that server's tools \
     and their input schemas; with namespace and toolName, one tool.";

const CALL_DESCRIPTION: &str = "Call a tool of a configured MCP server by namespace and \
     toolName, with arguments as a JSON object that matches the tool's input schema. List the \
     servers' tools first to see it.";

/// One run's instance: its two tools, every configured server under its
/// name, which every instance shares, and the Host's runtime its calls
/// are spawned on.
#[derive(Debug)]
pub(crate) struct Mcp {
    get_id: ToolId,
    call_id: ToolId,
    get: ToolDescriptor,
    call: ToolDescriptor,
    namespaces: Arc<BTreeMap<String, Server>>,
    runtime: Handle,
}

fn make_invalid_error(text: impl Into<String>) -> Error {
    Error::from_text(ErrorCode::ToolInvalidArguments, text)
}

/// The members of a tool's arguments, which must be a JSON object or
/// `null`.
fn members(args: Value, refusal: &str) -> Result<Map<String, Value>, Error> {
    match args {
        Value::Null => Ok(Map::new()),
        Value::Object(members) => Ok(members),
        _ => Err(make_invalid_error(refusal)),
    }
}

/// The string at `key`, or `None` when it is absent or `null`.
fn string<'a>(members: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, Error> {
    match members.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(make_invalid_error(format!("`{key}` must be a string"))),
    }
}

/// A namespace as the listing shows it: its summary when ready, or its status
/// and the reason when it is `error`.
fn status_entry(name: &str, state: &State) -> Value {
    match state {
        State::Ready(ready) => ready.summary.clone(),
        State::Starting => json!({ "namespace": name, "status": "loading" }),
        State::Failed(reason) => {
            json!({ "namespace": name, "status": "error", "reason": reason })
        }
    }
}

impl Mcp {
    /// Makes one MCP Pack instance named `name` over the servers in
    /// `namespaces`, which every instance shares, with its two tools under
    /// `name`. Fails when `name` yields no valid tool ids.
    pub(crate) fn new(
        name: &PackId,
        namespaces: Arc<BTreeMap<String, Server>>,
        runtime: Handle,
    ) -> Result<Mcp, Error> {
        let id = |tool: &str| {
            ToolId::parse(&format!("{name}/{tool}")).map_err(|e| {
                Error::from_text(ErrorCode::ToolBackend, "MCP could not name its tools")
                    .with_cause(&e)
            })
        };
        let get_id = id(GET)?;
        let call_id = id(CALL)?;
        let get = get_id
            .clone()
            .into_tool_info(
                GET_DESCRIPTION,
                json!({
                    "type": "object",
                    "properties": {
                        "namespace": {
                            "type": "string",
                            "description": "One server's namespace, as the listing with no arguments names it."
                        },
                        "toolName": {
                            "type": "string",
                            "description": "One tool's name within the namespace. Requires namespace."
                        }
                    }
                }),
            )
            .with_describes_tools(true);
        let call = call_id.clone().into_tool_info(
            CALL_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "namespace": {
                        "type": "string",
                        "description": "The namespace of the server the tool belongs to."
                    },
                    "toolName": {
                        "type": "string",
                        "description": "The tool's name, exactly as the listing shows it."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "The tool's arguments, matching its input schema. Defaults to {}."
                    }
                },
                "required": ["namespace", "toolName"]
            }),
        );
        Ok(Mcp {
            get_id,
            call_id,
            get,
            call,
            namespaces,
            runtime,
        })
    }

    /// The server under `name`, or an error that says how to list them.
    fn namespace(&self, name: &str) -> Result<&Server, Error> {
        self.namespaces.get(name).ok_or_else(|| {
            make_invalid_error(format!(
                "no configured MCP server has the namespace `{name}`; call {} with no arguments \
                 to list the namespaces",
                self.get_id
            ))
        })
    }

    fn make_unknown_tool_error(&self, namespace: &str, tool: &str) -> Error {
        make_invalid_error(format!(
            "the MCP server `{namespace}` has no tool `{tool}`; call {} with namespace \
             `{namespace}` to list its tools",
            self.get_id
        ))
    }

    /// Answers `get_dynamic_tools` as JSON text without cloning or
    /// re-serializing tool schemas on the Harness poll thread.
    fn list(&self, args: Value) -> Result<String, Error> {
        let members = members(
            args,
            "get_dynamic_tools takes a JSON object with the optional strings `namespace` and `toolName`",
        )?;
        match (
            string(&members, "namespace")?,
            string(&members, "toolName")?,
        ) {
            (None, None) => {
                let namespaces: Vec<Value> = self
                    .namespaces
                    .iter()
                    .map(|(name, server)| status_entry(name, &server.state.borrow()))
                    .collect();
                Ok(json!({ "namespaces": namespaces }).to_string())
            }
            (None, Some(_)) => Err(make_invalid_error(
                "`toolName` names a tool of one server, so it needs `namespace` too",
            )),
            (Some(name), None) => {
                let state = self.namespace(name)?.state.borrow();
                Ok(match &*state {
                    State::Ready(ready) => ready.full_json.clone(),
                    other => status_entry(name, other).to_string(),
                })
            }
            (Some(name), Some(tool)) => {
                let state = self.namespace(name)?.state.borrow();
                let State::Ready(ready) = &*state else {
                    return Ok(status_entry(name, &state).to_string());
                };
                ready
                    .tools
                    .get(tool)
                    .cloned()
                    .ok_or_else(|| self.make_unknown_tool_error(name, tool))
            }
        }
    }

    /// The peer and tool name a `call_dynamic_tool` goes to, or why it
    /// cannot go out.
    fn target(&self, namespace: &str, tool: &str) -> Result<(Peer<RoleClient>, String), Error> {
        match &*self.namespace(namespace)?.state.borrow() {
            State::Ready(ready) => ready
                .catalog
                .get(tool)
                .map(|info| (ready.peer.clone(), info.name.clone()))
                .ok_or_else(|| self.make_unknown_tool_error(namespace, tool)),
            State::Starting => Err(Error::from_text(
                ErrorCode::ToolOther,
                format!(
                    "the MCP server `{namespace}` is still loading; call {} later to see when it is ready",
                    self.get_id
                ),
            )),
            State::Failed(reason) => Err(Error::from_text(
                ErrorCode::ToolOther,
                format!("the MCP server `{namespace}` is unavailable: {reason}"),
            )),
        }
    }

    /// Performs `call_dynamic_tool` and returns the result's text. Every
    /// argument is checked before anything is sent.
    async fn call_tool(&self, args: Value) -> Result<String, Error> {
        let mut members = members(
            args,
            "call_dynamic_tool takes a JSON object with the strings `namespace` and `toolName` \
             and an optional object `arguments`",
        )?;
        let arguments = match members.remove("arguments") {
            None | Some(Value::Null) => JsonObject::new(),
            Some(Value::Object(arguments)) => arguments,
            Some(_) => {
                return Err(make_invalid_error(
                    "MCP tool arguments must be a JSON object",
                ));
            }
        };
        let (Some(namespace), Some(tool)) = (
            string(&members, "namespace")?,
            string(&members, "toolName")?,
        ) else {
            return Err(make_invalid_error(
                "call_dynamic_tool needs the strings `namespace` and `toolName`",
            ));
        };
        let (peer, name) = self.target(namespace, tool)?;
        server::call(&self.runtime, peer, name, arguments).await
    }
}

impl Pack for Mcp {
    fn tools(&self) -> Vec<ToolDescriptor> {
        vec![self.get.clone(), self.call.clone()]
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(async move {
            let tool = cx.tool();
            let caller = cx.origin().caller();
            if *tool == self.get_id {
                self.list(args).map(ToolOutput::untrusted)
            } else if *tool == self.call_id {
                let text = self.call_tool(args).await?;
                Ok(match caller {
                    ToolCaller::Script => ToolOutput::trusted(text),
                    _ => ToolOutput::untrusted(text),
                })
            } else {
                Err(Error::from_text(
                    ErrorCode::ToolOther,
                    format!("MCP has no tool {tool}"),
                ))
            }
        })
    }
}

#[cfg(test)]
#[path = "dynamic-tests.rs"]
mod tests;
