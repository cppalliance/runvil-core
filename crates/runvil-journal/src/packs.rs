use std::any::Any;
use std::borrow::Cow;
use std::sync::Arc;

use runvil::packs::PackId;
use runvil::plugin::{Pack, PackFactory, PackRegistry, RenderContext, ToolContext};
use runvil::{BoxFuture, Error, ErrorCode, PackWrapper, ToolInfo, ToolOutput};
use serde_json::Value;

use crate::answer;
use crate::session::{Rendered, Shared, drop_here};
use crate::vfs;

pub(crate) fn wrapper(shared: Arc<Shared>) -> PackWrapper {
    Arc::new(move |id, inner| {
        Arc::new(JournalPack {
            shared: Arc::clone(&shared),
            id: serde_json::to_value(id).unwrap_or_default(),
            inner,
        })
    })
}

pub(crate) fn wrap_registry(
    wrapper: &PackWrapper,
    registry: PackRegistry,
) -> Result<PackRegistry, Error> {
    let mut output = PackRegistry::new();
    for (info, _, factory) in registry.into_entries() {
        match factory {
            Ok(inner) => output.insert(
                info,
                JournalFactory {
                    wrapper: Arc::clone(wrapper),
                    inner,
                },
            )?,
            Err(reason) => output.insert_unavailable(info, reason)?,
        }
    }
    Ok(output)
}

struct JournalFactory {
    wrapper: PackWrapper,
    inner: Arc<dyn PackFactory>,
}

impl PackFactory for JournalFactory {
    fn new_pack(&self, id: &PackId) -> Result<Arc<dyn Pack>, Error> {
        Ok((self.wrapper)(id, self.inner.new_pack(id)?))
    }

    fn tool_info(&self, id: &PackId) -> Result<Vec<ToolInfo>, Error> {
        self.inner.tool_info(id)
    }

    fn help(&self, id: &PackId) -> Result<Option<Cow<'static, str>>, Error> {
        self.inner.help(id)
    }

    fn tool_help(&self, id: &PackId, tool: &str) -> Result<Option<Cow<'static, str>>, Error> {
        self.inner.tool_help(id, tool)
    }
}

struct JournalPack {
    shared: Arc<Shared>,
    id: Value,
    inner: Arc<dyn Pack>,
}

impl Pack for JournalPack {
    fn tools(&self) -> Vec<ToolInfo> {
        self.inner.tools()
    }

    fn ready(&self) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.ready()
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(async move {
            let call = Value::Array(Vec::from([
                serde_json::to_value(cx.tool()).unwrap_or_default(),
                args.clone(),
                serde_json::to_value(cx.origin()).unwrap_or_default(),
            ]));
            let files = cx.files();
            let (claim, asked) = self.shared.claim_call(&call);
            let mut mutated = false;
            for (turn, op) in asked {
                if !vfs::is_read(&op) {
                    mutated = true;
                }
                self.shared.turn(turn).await;
                if self.shared.diverged() {
                    drop_here();
                }
                let Some(op) = vfs::op(&op) else {
                    let code = ErrorCode::Internal;
                    return Err(Error::new(
                        code,
                        format!("the journal holds a file operation it cannot ask again: {op}"),
                        code.prose(),
                    ));
                };
                let _ = files.request(op).await;
            }
            let live = || async move {
                if mutated {
                    let code = ErrorCode::Internal;
                    return Err(Error::new(
                        code,
                        "the tool call was interrupted after modifying files and cannot be re-run",
                        code.prose(),
                    ));
                }
                self.inner.call(cx, args).await
            };
            self.shared
                .answer(claim, answer::tool, live, answer::of_tool)
                .await
        })
    }

    fn render<'a>(
        &'a self,
        cx: RenderContext<'a>,
        offered: Vec<ToolInfo>,
    ) -> BoxFuture<'a, Result<Vec<ToolInfo>, Error>> {
        Box::pin(async move {
            match self.shared.claim_render(cx.entry, &self.id) {
                Rendered::Stored { turn, tools } => {
                    self.shared.turn(turn).await;
                    Ok(tools)
                }
                Rendered::Dropped { turn } => self.shared.dropped(turn).await,
                Rendered::Stopped => self.shared.held().await,
                Rendered::Unreadable { turn } => {
                    self.shared.turn(turn).await;
                    self.inner.render(cx, offered).await
                }
                Rendered::Live => {
                    if !self.shared.live().await {
                        drop_here();
                    }
                    self.inner.render(cx, offered).await
                }
            }
        })
    }

    fn native_prelude(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.inner.native_prelude()
    }
}
