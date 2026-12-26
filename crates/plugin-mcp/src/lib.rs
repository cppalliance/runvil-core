//! An MCP client Pack: one Pack over every MCP server its configuration
//! names, each reached over Streamable HTTP, whose tools a prompt lists
//! and calls through two static tools.
//!
//! The crate's Plugin, [`install`], inserts the Pack `runvil/mcp`, whose
//! Pack id is `mcp`. A Host calls it with two plain arguments beside its
//! registry. The first is the server list: the `mcpServers` object of an
//! `mcp.json` file, which holds each server's entry under the server's
//! name. A `null` server list means no servers, and any other value that
//! is not an object leaves the Pack unavailable. The second is the handle
//! of the Host's tokio runtime. The Pack has no prelude, so declaring it,
//! as in `uses: [mcp]`, only makes it required.
//!
//! This Pack uses a Rust installer so the Host can supply configuration
//! and a runtime handle at installation. Both the Rust API and the C
//! contract support `describes_tools` in tool metadata.
//!
//! The Pack offers exactly two tools under the Pack id its factory
//! receives, such as `mcp/get_dynamic_tools` under `mcp`, modeled on
//! Cursor's `GetDynamicTools` and `CallDynamicTool`:
//!
//! - `get_dynamic_tools` takes the optional strings `namespace` and
//!   `toolName` and answers JSON text. It describes tools, so a script's
//!   call receives the text as the servers wrote it and reads it with
//!   `json.decode`, while a model's call receives it in the untrusted
//!   envelope. With no arguments it lists namespaces in name order with
//!   their status and tool names; with `namespace`, that server's tools
//!   with their input schemas; with both, one tool. Both lists keep the
//!   server's tool order across pages.
//! - `call_dynamic_tool` takes the strings `namespace` and `toolName` and
//!   an optional object `arguments`, which defaults to `{}`, and calls that
//!   server's tool.
//!
//! `get_dynamic_tools` always marks its output untrusted so `describes_tools`
//! gives scripts raw JSON while wrapping adhoc-tool returns in the untrusted
//! envelope and recording `trusted: false`. `call_dynamic_tool` answers a
//! model round with untrusted text and the section's own script with trusted
//! text so the script receives the server's text without the envelope.
//!
//! A namespace is the server's name exactly as the configuration writes
//! it, and a tool's name is the one its server lists. Both must match
//! exactly. A server's status is `ready`, `loading` while it is still
//! starting, or `error` with the reason. A tool's description is its
//! `description`, else its `title`, else its name. An unknown namespace
//! or tool, a `toolName` without a `namespace`, and a call to a server
//! that is not ready each give an error a model can read.
//!
//! Each entry is parsed on its own. A remote entry has `url` and optional
//! `headers`, and a `type` of `"sse"`, the legacy transport, is refused. A
//! local entry has `command`, with optional `args`, `env`, and `cwd`. This
//! Pack recognizes that shape and refuses it with `local MCP servers
//! (command) are not supported yet`. Other `type` values and unknown
//! fields are ignored, because the format is defined outside this
//! repository. A refused entry is a namespace with status `error` and the
//! reason, and the other servers still connect, so one bad entry never
//! leaves the Pack unavailable.
//!
//! String values in an entry may use `${env:NAME}`, which an unset
//! variable refuses naming `NAME`, and `${userHome}`. Any other `${...}`
//! form passes through unchanged. `headers` may not set `accept`,
//! `Mcp-Session-Id`, or `Last-Event-Id`, which the client owns.
//!
//! After the registry accepts the Pack's name and id, `install` starts
//! one background task per valid entry on the Host's runtime. Each task
//! builds its HTTP client once. A refused entry or a failure to build
//! that client leaves the namespace in `error` until reinstallation.
//! Each attempt has two minutes for the handshake and all `tools/list`
//! pages. Duplicate tool names within or across pages fail the attempt
//! before any tools from that namespace become available. A
//! call to a server's tool is spawned on that runtime too. Every instance
//! the Pack's factory makes shares those servers, so every run sees the
//! same server states. The Pack's `ready` resolves at once, so a run can
//! see the two tools while servers are still connecting, and the listing
//! shows each such server as `loading`. A failed handshake, failed tool
//! listing or timeout shows as `error` with the reason. The task retries in the
//! background, waiting 1 second after the first failure and doubling up
//! to a minute, so the server lists its tools once it answers. A server
//! that is ready stays ready, and a later failure shows as a transport
//! error on the call.
//!
//! A call sends `tools/call` with the tool's name and waits up to five
//! minutes. Text blocks and embedded text resources come back joined
//! with blank lines. An image, audio, or binary resource becomes a
//! placeholder such as `[image omitted: image/png]`, a resource link
//! becomes `[resource: <uri>]`, and a result with no blocks but with
//! `structuredContent` gives that JSON. A result marked `isError` is a
//! backend error with the server's text, and a transport failure or the
//! deadline is a transport error. Dropping a call sends the server
//! `notifications/cancelled` for its request.
//!
//! The client declares no `capabilities`, because an optional extension
//! would make GitHub's remote server answer with interactive forms this
//! Pack cannot show. Its HTTP client refuses redirects, which keeps the
//! configured headers off any other server.
//!
//! ## Invariants
//!
//! - May depend on: `runvil-plugin` and outside libraries.
//!   `cargo test -p build-xtask` enforces the Plugin family's
//!   allow-list. Only [`install`] is public.
//! - Output to a model round is untrusted, because descriptions, schemas,
//!   and results all come from the servers. `get_dynamic_tools` marks its
//!   output untrusted for scripts too (relying on `describes_tools` so
//!   scripts decode raw JSON while adhoc wrappers stay wrapped), and
//!   `call_dynamic_tool` marks script output trusted.
//! - No reason, log line, `Debug` output, or error names an `env` or
//!   `headers` value. They may name keys.
//! - It runs on the Host's runtime, whose handle `install` takes as an
//!   argument, and `install` does no I/O.
//! - It starts no process: each local entry is refused at `install`, on
//!   its own.
//! - Dropping a call tells the server to drop the request.

mod dynamic;
mod entry;
mod server;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use runvil_plugin::{Pack, PackFactory, PackInfo, PackRegistry};
use runvil_types::{Error, ErrorCode, PackId};
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::dynamic::Mcp;
use crate::entry::Vars;
use crate::server::{Server, State};

/// The Pack's `PackInfo`.
///
/// Its FQN is `runvil/mcp`, so its Pack id is `mcp`. It has no prelude.
const MCP: PackInfo =
    PackInfo::new("runvil/mcp").description("Tools from every configured MCP server");

/// The Plugin: inserts the `mcp` Pack into `packs`. `servers` is the
/// `mcpServers` object of an `mcp.json` file, which holds each server's
/// entry under the server's name, and `null` means no servers. `runtime`
/// is the handle of the Host's tokio runtime. After the registry accepts
/// the Pack's name and id, `install` starts one
/// connection task per good server entry on `runtime`, into servers
/// every instance shares. A `servers` that is not `null` or an object
/// inserts the Pack unavailable, naming the problem. A bad entry is
/// refused alone, as a namespace with status `error`.
///
/// # Errors
/// Returns the registry's refusal, such as an
/// [`InvalidValue`](runvil_types::ErrorCode::InvalidValue) error with the
/// reason `duplicate_pack` when `packs` holds `runvil/mcp` already.
pub fn install(packs: &mut PackRegistry, servers: Value, runtime: Handle) -> Result<(), Error> {
    packs.insert_with(MCP, || setup(servers, runtime))
}

fn setup(servers: Value, runtime: Handle) -> Result<Arc<dyn PackFactory>, Error> {
    let entries = match servers {
        Value::Null => Map::new(),
        Value::Object(entries) => entries,
        _ => {
            return Err(Error::from_text(
                ErrorCode::ToolOther,
                "the MCP configuration must be a JSON object of servers by name, as the \
                     `mcpServers` object of an mcp.json file is",
            ));
        }
    };
    let env = |key: &str| std::env::var(key).ok();
    let home = std::env::home_dir().map(|dir| dir.to_string_lossy().into_owned());
    let vars = Vars { env: &env, home };
    let mut namespaces = BTreeMap::new();
    for (server, config) in entries {
        let srv = match entry::parse(&config, &vars) {
            Ok(entry) => {
                let (state, watching) = watch::channel(State::Starting);
                let connection = runtime.spawn(server::run(
                    server.clone(),
                    entry,
                    server::STARTUP_DEADLINE,
                    state,
                ));
                Server {
                    state: watching,
                    connection: Some(connection),
                }
            }
            Err(refused) => {
                tracing::warn!(%server, reason = %refused, "the MCP server's entry was refused");
                Server {
                    state: watch::channel(State::Failed(refused.to_string())).1,
                    connection: None,
                }
            }
        };
        namespaces.insert(server, srv);
    }
    Ok(Arc::new(McpFactory {
        namespaces: Arc::new(namespaces),
        runtime,
    }))
}

/// [`PackFactory`] for `runvil/mcp`, serving both per-run instances and
/// cold-path per-tool authoring notes.
struct McpFactory {
    namespaces: Arc<BTreeMap<String, Server>>,
    runtime: Handle,
}

impl PackFactory for McpFactory {
    fn new_pack(&self, id: &PackId) -> Result<Arc<dyn Pack>, Error> {
        Ok(Arc::new(Mcp::new(
            id,
            Arc::clone(&self.namespaces),
            Handle::clone(&self.runtime),
        )?) as Arc<dyn Pack>)
    }

    fn tool_help(&self, _id: &PackId, tool: &str) -> Result<Option<Cow<'static, str>>, Error> {
        let notes = match tool {
            "get_dynamic_tools" => {
                include_str!("../../../docs/tools/mcp-get_dynamic_tools.md").trim_end()
            }
            "call_dynamic_tool" => {
                include_str!("../../../docs/tools/mcp-call_dynamic_tool.md").trim_end()
            }
            _ => return Ok(None),
        };
        Ok(Some(Cow::Borrowed(notes)))
    }
}
