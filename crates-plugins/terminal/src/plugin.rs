//! Adapts the terminal to the Runvil Plugin ABI and scopes calls to a Pack.

use std::sync::{Arc, OnceLock};

use runvil_plugin_sdk::{
    BoxFuture, Caller, Pack, PackInfo, PermissionRequest, Plugin, Preparation, Refusal,
    RenderContext, ToolCall, ToolError, ToolErrorKind, ToolInfo, ToolOutput,
};
use serde_json::{Value, json};
use tokio::runtime::{Handle, Runtime};

use crate::api::{self, Exec};
use crate::session::Session;
use crate::sessions::Sessions;
use crate::shell::{Identity, Shell};
use crate::workspace;

const PACK: &str = "runvil/terminal";

/// Provides the native terminal Pack. The Plugin joins its workers before unloading.
#[derive(Debug)]
pub struct Terminal {
    runtime: Handle,
    owner: Option<Runtime>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // A linked Host may unload us inside its own asynchronous runtime.
        // Tokio must join our workers outside that context before DLL unload.
        if Handle::try_current().is_ok() {
            let owner = self.owner.take();
            std::thread::scope(|scope| {
                scope.spawn(move || drop(owner));
            });
        }
    }
}

impl Plugin for Terminal {
    const NAME: &'static str = "terminal";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] = &[PackInfo::new(PACK)
        .description(include_str!(concat!(env!("OUT_DIR"), "/index.summary")))
        .lua_prelude(include_str!("terminal.lua"))
        .help(include_str!(concat!(env!("OUT_DIR"), "/index.md")))];

    fn load(_: &str) -> Result<Self, Refusal> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .map_err(|_| Refusal::new("Cannot start terminal workers."))?;
        Ok(Self {
            runtime: runtime.handle().clone(),
            owner: Some(runtime),
        })
    }

    fn tools(&self, name: &str) -> Vec<ToolInfo> {
        if name == PACK {
            api::catalog(None)
        } else {
            Vec::new()
        }
    }

    fn tool_help(&self, name: &str, tool: &str) -> &str {
        match (name, tool) {
            (PACK, "exec") => include_str!(concat!(env!("OUT_DIR"), "/tools/exec.md")),
            (PACK, "shell") => include_str!(concat!(env!("OUT_DIR"), "/tools/shell.md")),
            (PACK, "write_stdin") => {
                include_str!(concat!(env!("OUT_DIR"), "/tools/write_stdin.md"))
            }
            _ => "",
        }
    }

    fn new_pack(&self, name: &str, _: &str) -> Result<Box<dyn Pack>, Refusal> {
        if name != PACK {
            return Err(Refusal::new("Unknown terminal Pack."));
        }
        Ok(Box::new(Terminals {
            runtime: self.runtime.clone(),
            identity: Arc::default(),
            shell: Arc::default(),
            sessions: Sessions::default(),
        }))
    }
}

struct Terminals {
    runtime: Handle,
    identity: Arc<OnceLock<Identity>>,
    shell: Arc<OnceLock<Shell>>,
    sessions: Sessions,
}

pub(crate) fn backend(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorKind::Backend, message)
}

async fn detect(runtime: &Handle) -> Result<Shell, &'static str> {
    runtime
        .spawn_blocking(Shell::detect)
        .await
        .map_err(|_| "Shell discovery interrupted.")?
}

impl Pack for Terminals {
    fn prepare(
        &self,
        mode: Preparation,
        _: &str,
    ) -> Option<BoxFuture<'static, Result<Value, Refusal>>> {
        let identity = Arc::clone(&self.identity);
        let shell = Arc::clone(&self.shell);
        let runtime = self.runtime.clone();
        Some(Box::pin(async move {
            let id = if let Preparation::Restore { tools, metadata } = mode {
                let id: Identity = serde_json::from_value(metadata)
                    .map_err(|_| Refusal::new("Invalid recorded terminal identity."))?;
                if tools != api::catalog(Some(&id)) {
                    return Err(Refusal::new("Recorded terminal catalog differs."));
                }
                id
            } else {
                let found = detect(&runtime).await.map_err(Refusal::new)?;
                let id = found.identity.clone();
                let _ = shell.set(found);
                id
            };
            let metadata = json!(id);
            let _ = identity.set(id);
            Ok(metadata)
        }))
    }

    fn tools(&self) -> Vec<ToolInfo> {
        api::catalog(self.identity.get())
    }

    fn render(
        &self,
        _: &RenderContext<'_>,
        mut tools: Vec<ToolInfo>,
    ) -> Result<Vec<ToolInfo>, Refusal> {
        tools.retain(|t| t.name() != "shell");
        Ok(tools)
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        let mut task = Box::pin(self.invoke(call));
        // Tool futures are polled by the Host, including Hosts without Tokio.
        Box::pin(std::future::poll_fn(move |cx| {
            let _runtime = self.runtime.enter();
            task.as_mut().poll(cx)
        }))
    }
}

impl Terminals {
    async fn invoke(&self, call: ToolCall<'_>) -> Result<ToolOutput, ToolError> {
        if self.shell.get().is_none() {
            // A live continuation after replay must resolve its own executable.
            let current = detect(&self.runtime).await.map_err(backend)?;
            if Some(&current.identity) != self.identity.get() {
                return Err(backend("The recorded shell changed. Start a fresh run."));
            }
            let _ = self.shell.set(current);
        }
        let shell = self
            .shell
            .get()
            .ok_or_else(|| backend("Missing terminal shell."))?;
        match call.tool() {
            "shell"
                if call.caller() == Caller::Script
                    && serde_json::from_str::<Value>(call.arguments()).ok() == Some(json!({})) =>
            {
                Ok(ToolOutput::trusted(json!(shell.identity).to_string()))
            }
            "write_stdin" => self.sessions.follow(call).await,
            "exec" => {
                let args = Exec::parse(call.arguments(), shell)?;
                let grant = workspace::scope(call.resources()).map_err(backend)?;
                let permit = self.sessions.reserve()?;
                call.request_permission(|| {
                    PermissionRequest::new("terminal.run", grant.root.display().to_string())
                        .detail(
                            "Shell",
                            format!("{} {}", shell.identity.name, shell.identity.version),
                        )
                        .detail("Directory", args.workdir.as_deref().unwrap_or("/"))
                        .detail("Write workspace", grant.writable.to_string())
                        .detail("Load profiles", args.login.to_string())
                        .detail("Interactive terminal", args.tty.to_string())
                        .detail("Command", &args.cmd)
                })
                .await?;
                let workspace = workspace::prepare(&self.runtime, &grant, args.workdir.as_deref())
                    .await
                    .map_err(backend)?;
                let session = Session::start(&self.runtime, workspace, shell, &args);
                self.sessions
                    .launch(call, &args, grant, permit, session)
                    .await
            }
            _ => Err(api::invalid(
                "Unknown terminal operation or invalid caller.",
            )),
        }
    }
}
