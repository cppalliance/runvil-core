//! MCP request handlers.

mod result;

use std::future::ready;
use std::sync::LazyLock;

use agent_host::{Operation, operations};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CancelTaskParams, DiscoverResult,
    GetTaskParams, GetTaskResult, Implementation, InitializeRequestParams, InitializeResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, ResourceContents, ServerCapabilities, ServerConfig, Tool, UpdateTaskParams,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use tokio::sync::mpsc;

use crate::jobs::{ProgressFrame, TaskScope};
use crate::resources;
use crate::tools::{ToolContext, ToolOutcome};

pub(crate) use result::format_result;

pub(crate) type Context = RequestContext<RoleServer>;
pub(crate) const CATALOG_TTL_MS: u64 = 60_000;
const INSTRUCTIONS: &str = "Write, check, run and debug Markdown prompts. \
Call runvil_doc for the index or pass topics such as quickstart, manual, guide/practices, jobs, replay or an exact tool name. \
Use runvil_describe to inspect a prompt's signature and runvil_check to validate without execution. Run a file with prompt or inline Markdown with source. \
For a collection, runvil_open returns workspace_id and prompt names. Release with runvil_close. \
Use runvil_run with offline to block new model, search and outbound MCP calls. File writes can still occur. \
Save a private retry_key before submission for recovery. If the reply is lost, use runvil_get_job with that key; never resubmit to check. \
Wait by job_id with runvil_get_job, or request cancellation with runvil_cancel. Disconnecting ends the wait. \
Set journal for recording. Use runvil_runs to list recordings, runvil_inspect to read one, and runvil_replay with journal and run_id to continue or step. \
Pass prompt to apply edits. Repeat workdir to grant disk access. Follow the child run_id.";

static TOOLS: LazyLock<Vec<Tool>> =
    LazyLock::new(|| operations().iter().map(result::definition).collect());

pub(crate) fn tool_definitions() -> &'static [Tool] {
    &TOOLS
}

#[derive(Clone)]
pub(crate) struct Handler {
    ctx: ToolContext,
}

pub(crate) fn modern(ctx: &Context) -> bool {
    ctx.protocol_version().is_some_and(|v| !v.has_initialize())
}

pub(crate) fn unknown_task() -> ErrorData {
    ErrorData::invalid_params("Unknown or expired task on this daemon.", None)
}

pub(crate) async fn run_with_progress<T, F>(ctx: &Context, work: F) -> T
where
    F: FnOnce(
        Option<mpsc::Sender<ProgressFrame>>,
    ) -> std::pin::Pin<Box<dyn Future<Output = T> + Send>>,
{
    let Some(token) = ctx.meta.get_progress_token() else {
        return work(None).await;
    };
    // Keep the progress sender scoped to the request, never to the
    // detached job. A client can reuse a token after receiving a reply.
    let (tx, mut rx) = mpsc::channel::<ProgressFrame>(4);
    let mut fut = work(Some(tx));
    loop {
        tokio::select! {
            result = &mut fut => return result,
            Some(frame) = rx.recv() => {
                let seq = u32::try_from(frame.progress).unwrap_or(u32::MAX);
                let progress = ProgressNotificationParam::new(token.clone(), f64::from(seq))
                    .with_message(frame.message);
                let _ = ctx.peer.notify_progress(progress).await;
            }
        }
    }
}

pub(crate) fn get_scoped_task(
    jobs: &crate::jobs::JobRegistry,
    params: &GetTaskParams,
    ctx: &Context,
    scope: &TaskScope,
    redactor: &agent_host::Redactor,
) -> Result<GetTaskResult, ErrorData> {
    if !modern(ctx) {
        return Err(ErrorData::method_not_found::<rmcp::model::GetTaskMethod>());
    }
    jobs.get_task(&params.task_id, scope, redactor)
        .ok_or_else(unknown_task)
}

pub(crate) fn cancel_scoped_task(
    jobs: &crate::jobs::JobRegistry,
    params: &CancelTaskParams,
    ctx: &Context,
    scope: &TaskScope,
) -> Result<(), ErrorData> {
    if !modern(ctx) {
        return Err(ErrorData::method_not_found::<rmcp::model::CancelTaskMethod>());
    }
    jobs.cancel_task(&params.task_id, scope)
        .then_some(())
        .ok_or_else(unknown_task)
}

pub(crate) fn update_scoped_task(
    jobs: &crate::jobs::JobRegistry,
    params: &UpdateTaskParams,
    ctx: &Context,
    scope: &TaskScope,
) -> Result<(), ErrorData> {
    if !modern(ctx) {
        return Err(ErrorData::method_not_found::<rmcp::model::UpdateTaskMethod>());
    }
    jobs.has_task(&params.task_id, scope)
        .then_some(())
        .ok_or_else(unknown_task)
}

impl Handler {
    pub(crate) fn new(ctx: ToolContext) -> Self {
        Self { ctx }
    }

    async fn dispatch(
        &self,
        op: &Operation,
        params: CallToolRequestParams,
        ctx: &Context,
    ) -> ToolOutcome {
        let args = params.arguments.unwrap_or_default();
        let Some(token) = ctx.meta.get_progress_token() else {
            return self.ctx.dispatch(op, args, None).await;
        };
        // Keep the progress sender scoped to the request, never to the
        // detached job. A client can reuse a token after receiving a reply.
        let (tx, mut rx) = mpsc::channel::<ProgressFrame>(4);
        let work = self.ctx.dispatch(op, args, Some(&tx));
        tokio::pin!(work);
        loop {
            tokio::select! {
                result = &mut work => return result,
                Some(frame) = rx.recv() => {
                    let seq = u32::try_from(frame.progress).unwrap_or(u32::MAX);
                    let progress = ProgressNotificationParam::new(token.clone(), f64::from(seq))
                        .with_message(frame.message);
                    let _ = ctx.peer.notify_progress(progress).await;
                }
            }
        }
    }
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(
                Implementation::new("runvil", env!("CARGO_PKG_VERSION"))
                    .with_title("Runvil Prompt Daemon"),
            )
            .with_instructions(format!(
                "Runvil {}. {INSTRUCTIONS}",
                env!("CARGO_PKG_VERSION")
            ))
    }

    fn initialize(
        &self,
        request: InitializeRequestParams,
        ctx: Context,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + Send {
        let result = self.negotiate_initialize(&request);
        ctx.peer.set_peer_info(request);
        // Initialization selects a pre-extension revision. Ordinary tools
        // remain available; only modern discovery advertises Tasks.
        ready(result.map(|mut info| {
            info.capabilities.extensions = None;
            info
        }))
    }

    fn discover(
        &self,
        _: Context,
    ) -> impl Future<Output = Result<DiscoverResult, ErrorData>> + Send {
        ready(Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        )
        .with_ttl_ms(CATALOG_TTL_MS)
        .with_cache_scope(CacheScope::Private)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        TOOLS.iter().find(|t| t.name == name).cloned()
    }

    fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send {
        ready(Ok(ListToolsResult::with_all_items(TOOLS.clone())
            .with_ttl_ms(CATALOG_TTL_MS)
            .with_cache_scope(CacheScope::Private)))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        ctx: Context,
    ) -> Result<CallToolResponse, ErrorData> {
        let op = operations()
            .iter()
            .find(|op| op.tool_name() == params.name)
            .ok_or_else(|| {
                ErrorData::invalid_params("Unknown Runvil tool. Refresh tools/list.", None)
            })?;
        if params.input_responses.is_some() || params.request_state.is_some() {
            return Err(ErrorData::invalid_params(
                "Runvil has no pending interactive input.",
                None,
            ));
        }
        let accepts_tasks = matches!(op.name, "run" | "replay")
            && modern(&ctx)
            && ctx
                .client_capabilities()
                .is_some_and(|caps| caps.supports_tasks());
        let outcome = Box::pin(self.dispatch(op, params, &ctx)).await;
        if accepts_tasks
            && let Some(id) = outcome.payload["job_id"].as_str()
            && let Some(task) = self.ctx.jobs.create_task(id)
        {
            return Ok(CallToolResponse::Task(task));
        }
        let help_topic = match outcome.payload["diagnostic"]["code"].as_str() {
            Some("cli.unknown_help_scope") => Some("index"),
            Some("cli.usage") => Some(op.name),
            Some("job.not_found" | "job.conflict") => Some("jobs"),
            Some("workspace.unknown") => Some("workspaces"),
            _ => None,
        };
        let mut result = format_result(outcome.payload, outcome.is_error);
        if ctx
            .protocol_version()
            .is_some_and(|v| v < ProtocolVersion::V_2025_06_18)
        {
            result.structured_content = None;
        } else if let Some(topic) = help_topic {
            let resource = rmcp::model::Resource::new(
                format!("runvil://docs/{topic}"),
                format!("Runvil help: {topic}"),
            )
            .with_mime_type("text/markdown");
            result
                .content
                .push(rmcp::model::ContentBlock::resource_link(resource));
        }
        Ok(result.into())
    }

    fn get_task(
        &self,
        params: GetTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<GetTaskResult, ErrorData>> + Send {
        ready(get_scoped_task(
            &self.ctx.jobs,
            &params,
            &ctx,
            &TaskScope::Authoring,
            &self.ctx.runtime.redactor(),
        ))
    }

    fn cancel_task(
        &self,
        params: CancelTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<(), ErrorData>> + Send {
        ready(cancel_scoped_task(
            &self.ctx.jobs,
            &params,
            &ctx,
            &TaskScope::Authoring,
        ))
    }

    fn update_task(
        &self,
        params: UpdateTaskParams,
        ctx: Context,
    ) -> impl Future<Output = Result<(), ErrorData>> + Send {
        // A journal breakpoint completes a tool call. Runvil never has
        // outstanding input requests, so every supplied key is unmatched.
        ready(update_scoped_task(
            &self.ctx.jobs,
            &params,
            &ctx,
            &TaskScope::Authoring,
        ))
    }

    fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> impl Future<Output = Result<ListResourcesResult, ErrorData>> + Send {
        ready(Ok(ListResourcesResult::with_all_items(
            resources::list_resources(),
        )
        .with_ttl_ms(CATALOG_TTL_MS)
        .with_cache_scope(CacheScope::Private)))
    }

    fn list_resource_templates(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> impl Future<Output = Result<ListResourceTemplatesResult, ErrorData>> + Send {
        ready(Ok(ListResourceTemplatesResult::with_all_items(
            resources::list_resource_templates(),
        )
        .with_ttl_ms(CATALOG_TTL_MS)
        .with_cache_scope(CacheScope::Private)))
    }

    async fn read_resource(
        &self,
        params: ReadResourceRequestParams,
        _: Context,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (mime, text) =
            resources::read_resource(&params.uri, self.ctx.no_keyring, &self.ctx.runtime)
                .await
                .map_err(|msg| ErrorData::resource_not_found(msg, None))?;
        let ttl = if params.uri.starts_with("runvil://docs/") {
            CATALOG_TTL_MS
        } else {
            0
        };
        let content = ResourceContents::text(text, params.uri).with_mime_type(mime);
        Ok(ReadResourceResult::new(vec![content])
            .with_ttl_ms(ttl)
            .with_cache_scope(CacheScope::Private)
            .into())
    }
}
