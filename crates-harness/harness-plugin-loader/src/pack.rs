//! The Packs a Plugin's entry point inserts: making one run's instance of
//! a Pack, the functions an RV_PACK_NEW's `RvPackNewArgs` and an
//! RV_PACK_RENDER's `RvPackRenderArgs` carry, and the senders of
//! RV_PACK_NEW, RV_PACK_RENDER, and RV_PACK_DELETE.

use std::borrow::Cow;
use std::ffi::c_void;
use std::mem;
use std::ptr;
use std::sync::Arc;

use runvil_plugin::detail::{native_prelude, pack_id};
use runvil_plugin::{
    BoxFuture, Error, ErrorCode, ModelInfo, NativePrelude, Pack, PackFactory, PackId,
    RenderContext, ThinkingMode, ToolContext, ToolId, ToolInfo, ToolOutput,
};
use runvil_plugin_sys::{
    RV_ERR_UNSUPPORTED, RV_MAX_HELP, RV_MAX_NAME, RV_MAX_TOOL_JSON, RV_MAX_TOOL_TEXT, RV_OK,
    RV_PACK_DELETE, RV_PACK_HELP, RV_PACK_NEW, RV_PACK_RENDER, RvCall, RvPackHelpArgs,
    RvPackNewArgs, RvPackRenderArgs, RvStatus, RvStr, RvToolInfo, RvVerb,
};
use serde_json::{Value, json};

use crate::call::Steps;
use crate::plugin::{HostResources, Plugin, is_segment, new_call};
use crate::scope::RunHandle;
use crate::session::{self, Field, RESERVED, Shape, answer, field, rv_str, shape, size_field};

#[cfg(test)]
#[path = "pack-tests.rs"]
mod tests;

const TOOL_INFO: Shape = shape!("add_tool", "info", "RvToolInfo");
const TOOL_JSON: Field = field!("the tool's JSON", 262_144, RV_MAX_TOOL_JSON);
const HELP_TEXT: Field = field!("the help text", 131_072, RV_MAX_HELP);

/// A standalone registry has no execution boundary across factories.
/// Each invocation starts a private run; help only needs the Plugin.
pub(crate) struct EntryPackFactory {
    plugin: Arc<Plugin>,
    fqn: Arc<str>,
    resources: HostResources,
}

impl EntryPackFactory {
    pub(crate) fn new(plugin: Arc<Plugin>, fqn: Arc<str>, resources: HostResources) -> Self {
        Self {
            plugin,
            fqn,
            resources,
        }
    }
}

impl PackFactory for EntryPackFactory {
    fn new_pack(&self, _id: &PackId) -> Result<Arc<dyn Pack>, Error> {
        self.plugin
            .attach()?
            .begin_run(self.resources.clone())?
            .new_pack(&self.fqn)
    }

    fn catalog(&self, _id: &PackId) -> Result<(Vec<ToolInfo>, Option<String>), Error> {
        self.plugin.catalog(&self.fqn)
    }

    fn tool_help(&self, _id: &PackId, tool: &str) -> Result<Option<Cow<'static, str>>, Error> {
        self.plugin
            .help(&self.fqn, tool)
            .map(|text| text.map(Cow::Owned))
    }
}

impl RunHandle {
    /// Makes an instance of the Pack offered as `fqn` in this execution.
    ///
    /// # Errors
    /// Returns an error for an unknown Pack, a refusal, callback misuse,
    /// failing status, or a tool that cannot be named under the offered Pack id.
    pub fn new_pack(self: &Arc<Self>, fqn: &str) -> Result<Arc<dyn Pack>, Error> {
        let id = self.plugin().offered_id(fqn)?;
        let (instance, added) = send_pack_new(self, fqn)?;
        // Take ownership before stamping tools so a naming failure
        // still sends RV_PACK_DELETE.
        let handle = Arc::new(PackHandle {
            run: Arc::clone(self),
            instance,
        });
        Ok(Arc::new(EntryPack {
            handle,
            tools: added
                .into_iter()
                .map(|tool| tool_info(&id, tool))
                .collect::<Result<_, _>>()?,
            id,
        }))
    }
}

/// Stamps the offered Pack id `id` onto `tool` and verifies the resulting
/// [`ToolId`].
fn tool_info(id: &PackId, tool: ToolInfo) -> Result<ToolInfo, Error> {
    let stamped = tool.with_pack(id.to_string());
    ToolId::from_tool_info(&stamped).map_err(|error| {
        Error::from_text(
            ErrorCode::ToolOther,
            format!(
                "the tool {} of the Pack {id} could not be named",
                stamped.name
            ),
        )
        .with_cause(&error)
    })?;
    Ok(stamped)
}

/// Shared owner of one run's Pack instance pointer (`pack_run`). Dropping
/// the last `Arc<PackHandle>` sends `RV_PACK_DELETE` once, keeping the
/// instance alive for both tool calls and any native prelude opener.
pub(crate) struct PackHandle {
    pub(crate) run: Arc<RunHandle>,
    /// The pointer `RV_PACK_NEW` set, which each of the instance's calls
    /// passes back and the loader never reads through.
    instance: *mut c_void,
}

impl PackHandle {
    /// An `RvCall` that sends `verb` to this instance.
    pub(crate) fn new_call(&self, verb: u32) -> RvCall {
        RvCall {
            pack_run: self.instance,
            ..self.run.new_call(verb)
        }
    }

    /// Sends `call` through the Plugin's entry point.
    ///
    /// # Safety
    /// `call` must follow the C contract for its verb, with this
    /// instance's pointers, and its `args` must stay valid for the call.
    pub(crate) unsafe fn send(&self, call: &mut RvCall) -> RvStatus {
        // SAFETY: inserting the Plugin required its entry point to follow
        // the contract and not unwind, and the caller vouches for `call`.
        unsafe { (self.run.plugin().instance.entry)(call) }
    }
}

impl Drop for PackHandle {
    fn drop(&mut self) {
        let mut call = self.new_call(RV_PACK_DELETE);
        // SAFETY: `instance` is the pointer a successful `RV_PACK_NEW` set,
        // and this drop is its only delete.
        let _status = session::closed(|| unsafe { self.send(&mut call) });
    }
}

// SAFETY: the `# Threads and lifetime` section of `runvil-plugin-sys` lets
// `RV_PACK_DELETE`, `RV_PACK_RENDER`, `RV_PACK_OPEN`, and `RV_TOOL_CALL`
// come on any thread, and the loader never reads through `instance`.
unsafe impl Send for PackHandle {}
// SAFETY: the same section lets calls of one Pack instance run at the same
// time, and `&self` only hands out the pointer those calls pass back.
unsafe impl Sync for PackHandle {}

/// One run's instance of a Pack that a Plugin's entry point made. It
/// holds an `Arc<PackHandle>`, so the Pack instance and its Plugin stay
/// alive until every call and native prelude opener has dropped.
struct EntryPack {
    handle: Arc<PackHandle>,
    /// The Pack's id, which the ids of its tools start with.
    id: PackId,
    tools: Vec<ToolInfo>,
}

impl Pack for EntryPack {
    fn tools(&self) -> Vec<ToolInfo> {
        self.tools.clone()
    }

    fn call<'a>(
        &'a self,
        cx: ToolContext<'a>,
        args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(Steps::new(&self.handle, &cx, &args))
    }

    /// Sends RV_PACK_RENDER with the offered tools and the model as JSON
    /// text, and returns the tools the Plugin lists. The verb comes and
    /// goes in one call, so the future is ready at once.
    fn render<'a>(
        &'a self,
        cx: RenderContext<'a>,
        offered: Vec<ToolInfo>,
    ) -> BoxFuture<'a, Result<Vec<ToolInfo>, Error>> {
        Box::pin(std::future::ready(self.send_render(&cx, offered)))
    }

    fn native_prelude(&self) -> Option<NativePrelude> {
        let handle = Arc::clone(&self.handle);
        Some(native_prelude(move |host, env, pack_id| {
            crate::lua::open_prelude(&handle, host, env, pack_id)
        }))
    }
}

/// The JSON text of an object that describes `model`, as the contract
/// lends it to a render and a tool call: `context` when the model
/// reports one, `description`, `name`, `provider` when the catalog names
/// one, `server`, and `thinking`, with the keys sorted. A model of a
/// mode this loader does not know reads `never`, the claim that asks
/// least of the model.
pub(crate) fn model_text(model: &ModelInfo) -> String {
    let thinking = match model.thinking() {
        Some(ThinkingMode::Always) => "always",
        Some(ThinkingMode::Switchable) => "switchable",
        _ => "never",
    };
    let mut object = serde_json::Map::new();
    if let Some(context) = model.context() {
        object.insert("context".to_owned(), json!(context.get()));
    }
    object.insert("description".to_owned(), json!(model.description()));
    object.insert("name".to_owned(), json!(model.id().name()));
    if let Some(provider) = model.provider() {
        object.insert("provider".to_owned(), json!(provider));
    }
    object.insert("server".to_owned(), json!(model.id().server()));
    object.insert("thinking".to_owned(), json!(thinking));
    Value::Object(object).to_string()
}

impl EntryPack {
    /// Sends RV_PACK_RENDER and reads what the Plugin lists. A Plugin that
    /// answers RV_ERR_UNSUPPORTED does not render, so the model is shown
    /// the offered tools as they are. A refusal, a misuse, and any other
    /// status fail the render with a message that says which.
    fn send_render(
        &self,
        cx: &RenderContext<'_>,
        offered: Vec<ToolInfo>,
    ) -> Result<Vec<ToolInfo>, Error> {
        let failed = |message: String| Error::from_text(ErrorCode::ToolOther, message);
        let model = model_text(cx.model);
        let mut jsons = Vec::with_capacity(offered.len());
        for tool in &offered {
            let json = tool_json(tool).map_err(|error| {
                failed(format!(
                    "the tool {} of the Pack {} could not be serialized for RV_PACK_RENDER",
                    tool.name, self.id
                ))
                .with_cause(&error)
            })?.ok_or_else(|| {
                failed(format!(
                    "the tool {} of the Pack {} exceeds the {RV_MAX_TOOL_JSON}-byte JSON limit for RV_PACK_RENDER",
                    tool.name, self.id
                ))
            })?;
            jsons.push(json);
        }
        let infos: Vec<RvToolInfo> = jsons
            .iter()
            .map(|json| RvToolInfo {
                size: size_field::<RvToolInfo>(),
                reserved: 0,
                json: rv_str(json),
            })
            .collect();
        let mut call = self.handle.new_call(RV_PACK_RENDER);
        let (status, mut session) = session::open(RV_PACK_RENDER, |ctx| {
            let args = RvPackRenderArgs {
                size: size_field::<RvPackRenderArgs>(),
                reserved: 0,
                ctx,
                entry: rv_str(cx.entry),
                model: rv_str(&model),
                offered: if infos.is_empty() {
                    ptr::null()
                } else {
                    infos.as_ptr()
                },
                offered_len: infos.len(),
                refuse: session::refuse::<RV_PACK_RENDER>,
                add_tool: add_tool::<RV_PACK_RENDER>,
            };
            call.args = (&raw const args).cast();
            // SAFETY: inserting the Plugin required its entry point to
            // follow the contract and not unwind, `call` is a live
            // `RvCall` of this instance that nothing else uses, and its
            // `args`, `infos`, and `jsons` stay live for the call.
            unsafe { self.handle.send(&mut call) }
        });
        if let Some(reason) = session.refusal.take() {
            return Err(failed(format!(
                "the Plugin {} declined to render the Pack {}: {reason}",
                self.handle.run.plugin().name(),
                self.id
            )));
        }
        if let Some(misuse) = session.misuse.take() {
            return Err(failed(format!(
                "the Plugin {} misused the render functions for the Pack {}: {misuse}",
                self.handle.run.plugin().name(),
                self.id
            )));
        }
        match status {
            RV_OK => {}
            RV_ERR_UNSUPPORTED => return Ok(offered),
            other => {
                return Err(failed(format!(
                    "the Plugin {} answered RV_PACK_RENDER for the Pack {} with status {other}",
                    self.handle.run.plugin().name(),
                    self.id
                )));
            }
        }
        mem::take(&mut session.tools)
            .into_iter()
            .map(|tool| tool_info(&self.id, tool))
            .collect()
    }
}

/// Records a validated catalog, help or render tool for the open verb.
///
/// # Safety
/// `info` must be NULL, or point at a readable `RvToolInfo` whose `json`
/// string is valid for its length, for the duration of the call.
pub(crate) unsafe extern "C" fn add_tool<const VERB: RvVerb>(
    ctx: *mut c_void,
    info: *const RvToolInfo,
) -> RvStatus {
    let twice = if VERB == RV_PACK_RENDER {
        "two tools of one render share a name"
    } else {
        "two tools of one Pack instance share a name"
    };
    answer(ctx, VERB, |session| {
        // SAFETY: the caller makes `info` readable if it is not NULL.
        let info = unsafe { TOOL_INFO.read(info) }?;
        if info.reserved != 0 {
            return Err(RESERVED);
        }
        // SAFETY: the contract makes `info.json` valid for its length.
        let raw_json = unsafe { TOOL_JSON.read(info.json) }?;
        let tool = serde_json::from_str::<ToolInfo>(&raw_json)
            .map_err(|_| "the tool's info is not valid ToolInfo JSON")?;
        validate_tool(&tool, &session.tools, twice)?;
        session.tools.push(tool);
        Ok(RV_OK)
    })
}

/// Validates a parsed [`ToolInfo`] against the contract's field rules and
/// checks that `existing` holds no tool with the same `name`.
fn validate_tool(
    tool: &ToolInfo,
    existing: &[ToolInfo],
    twice: &'static str,
) -> Result<(), &'static str> {
    if tool.name.len() > RV_MAX_NAME {
        return Err("the tool's name is longer than 64 bytes");
    }
    if !is_segment(&tool.name) {
        return Err("the tool's name is not one name segment, such as `fetch`");
    }
    if existing.iter().any(|held| held.name == tool.name) {
        return Err(twice);
    }
    if let Some(wire) = &tool.wire_name {
        if wire.len() > RV_MAX_NAME {
            return Err("the tool's wire name is longer than 64 bytes");
        }
        if !is_wire_name(wire) {
            return Err(
                "the tool's wire name must start with an ASCII letter and hold only ASCII letters, digits, `_`, and `-`",
            );
        }
    }
    if tool.description.len() > RV_MAX_TOOL_TEXT {
        return Err("the tool's description is longer than 65536 bytes");
    }
    if tool.description.is_empty() {
        return Err("the tool's description is empty");
    }
    if !tool.input_schema.is_object() {
        return Err("the tool's input schema is not a JSON object");
    }
    if tool.output_schema.as_ref().is_some_and(|s| !s.is_object()) {
        return Err("the tool's output schema is not a JSON object");
    }
    tool_json(tool)
        .map_err(|_| "the tool's info is not valid ToolInfo JSON")?
        .map(|_| ())
        .ok_or("the tool's JSON is longer than 262144 bytes")
}

/// The loader stamps the Pack id locally. Bound the same compact JSON
/// at registration and render, since a parsed number can expand on output.
/// `None` means the encoding exceeds the contract's byte limit.
fn tool_json(tool: &ToolInfo) -> Result<Option<String>, serde_json::Error> {
    let mut lent = tool.clone();
    lent.pack = None;
    let json = serde_json::to_string(&lent)?;
    Ok((json.len() <= RV_MAX_TOOL_JSON).then_some(json))
}

/// Whether `name` starts with an ASCII letter followed by ASCII letters,
/// digits, `_`, and `-`.
fn is_wire_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
}

/// Sends RV_PACK_NEW for the Pack `plugin` inserted under the name `pack`,
/// and returns the instance pointer the Plugin set and the tools it
/// added. A call this rejects gets no RV_PACK_DELETE.
///
/// The message of each failure is the reason the run goes without the
/// Pack: the Plugin's own reason for a refusal, how the Plugin broke the
/// contract, or the status it returned.
fn send_pack_new(run: &RunHandle, pack: &str) -> Result<(*mut c_void, Vec<ToolInfo>), Error> {
    let plugin = run.plugin();
    let mut call = run.new_call(RV_PACK_NEW);
    let (status, mut session) = session::open(RV_PACK_NEW, |ctx| {
        let args = RvPackNewArgs {
            size: size_field::<RvPackNewArgs>(),
            reserved: 0,
            ctx,
            pack: rv_str(pack),
            refuse: session::refuse::<RV_PACK_NEW>,
            add_tool: add_tool::<RV_PACK_NEW>,
        };
        call.args = (&raw const args).cast();
        // SAFETY: inserting the Plugin required its entry point to follow
        // the contract and not unwind, `call` is a live `RvCall` that
        // nothing else uses, and its `args` is live for the call.
        unsafe { (plugin.instance.entry)(&raw mut call) }
    });
    let unavailable = |message: String| Error::from_text(ErrorCode::ToolOther, message);
    if let Some(reason) = session.refusal.take() {
        return Err(unavailable(reason));
    }
    if let Some(misuse) = session.misuse.take() {
        return Err(unavailable(format!(
            "the Plugin {} misused the Pack functions: {misuse}",
            plugin.name()
        )));
    }
    if status != RV_OK {
        return Err(unavailable(format!(
            "the Plugin {} answered RV_PACK_NEW with status {status}",
            plugin.name()
        )));
    }
    Ok((call.pack_run, mem::take(&mut session.tools)))
}

/// Records the Markdown help text a Plugin passes to `set_help` during
/// `RV_PACK_HELP`, once and validated against `RV_MAX_HELP`.
unsafe extern "C" fn set_help(ctx: *mut c_void, help: RvStr) -> RvStatus {
    answer(ctx, RV_PACK_HELP, |session| {
        if session.help.is_some() {
            return Err("set_help was called twice");
        }
        // SAFETY: the contract makes `help` valid for its length during this call.
        session.help = Some(unsafe { HELP_TEXT.read(help) }?);
        Ok(RV_OK)
    })
}

impl Plugin {
    fn offered_id(&self, fqn: &str) -> Result<PackId, Error> {
        self.packs()
            .iter()
            .find(|info| info.fqn.as_ref() == fqn)
            .and_then(|info| pack_id(&info.fqn))
            .ok_or_else(|| {
                Error::from_text(
                    ErrorCode::ToolOther,
                    format!("the Plugin {} did not offer the Pack {fqn}", self.name()),
                )
            })
    }

    /// Queries model-independent schemas and optional Pack notes together.
    ///
    /// # Errors
    /// Returns an error for an unknown Pack, refusal, callback misuse,
    /// failing status or invalid tool name.
    pub fn catalog(&self, fqn: &str) -> Result<(Vec<ToolInfo>, Option<String>), Error> {
        let id = self.offered_id(fqn)?;
        let (notes, tools) = send_pack_help(self, fqn, "")?;
        let tools = tools
            .into_iter()
            .map(|tool| tool_info(&id, tool))
            .collect::<Result<_, _>>()?;
        Ok((tools, notes))
    }

    /// Queries Pack help when `tool` is empty or notes for a named tool.
    /// Unsupported or empty help yields `None`.
    ///
    /// # Errors
    /// Returns an error for an unknown Pack, invalid tool name, refusal,
    /// callback misuse or failing status.
    pub fn help(&self, fqn: &str, tool: &str) -> Result<Option<String>, Error> {
        if !tool.is_empty() && !is_segment(tool) {
            return Err(Error::from_text(
                ErrorCode::ToolOther,
                format!("invalid tool name {tool} for the Pack {fqn}"),
            ));
        }
        self.offered_id(fqn)?;
        send_pack_help(self, fqn, tool).map(|(help, _)| help)
    }
}

/// Named queries accept notes only, never a second catalog.
unsafe extern "C" fn reject_tool(ctx: *mut c_void, _info: *const RvToolInfo) -> RvStatus {
    answer(ctx, RV_PACK_HELP, |_| {
        Err("add_tool was called for a named tool")
    })
}

fn send_pack_help(
    plugin: &Plugin,
    pack: &str,
    tool: &str,
) -> Result<(Option<String>, Vec<ToolInfo>), Error> {
    let mut call = new_call(RV_PACK_HELP, plugin.instance.plugin);
    let (status, mut session) = session::open(RV_PACK_HELP, |ctx| {
        let args = RvPackHelpArgs {
            size: size_field::<RvPackHelpArgs>(),
            reserved: 0,
            ctx,
            pack: rv_str(pack),
            tool: if tool.is_empty() {
                RvStr {
                    ptr: ptr::null(),
                    len: 0,
                }
            } else {
                rv_str(tool)
            },
            refuse: session::refuse::<RV_PACK_HELP>,
            set_help,
            add_tool: if tool.is_empty() {
                add_tool::<RV_PACK_HELP>
            } else {
                reject_tool
            },
        };
        call.args = (&raw const args).cast();
        // SAFETY: inserting the Plugin required its entry point to follow
        // the contract and not unwind, `call` is a live `RvCall` that
        // nothing else uses, and its `args` is live for the call.
        unsafe { (plugin.instance.entry)(&raw mut call) }
    });
    if status == RV_ERR_UNSUPPORTED && session.refusal.is_none() && session.misuse.is_none() {
        return Ok((None, Vec::new()));
    }
    let failed = |message: String| Error::from_text(ErrorCode::ToolOther, message);
    if let Some(reason) = session.refusal.take() {
        return Err(failed(reason));
    }
    if let Some(misuse) = session.misuse.take() {
        return Err(failed(format!(
            "the Plugin {} misused the help functions: {misuse}",
            plugin.name()
        )));
    }
    if status != RV_OK {
        return Err(failed(format!(
            "the Plugin {} answered RV_PACK_HELP with status {status}",
            plugin.name()
        )));
    }
    Ok((session.help.filter(|text| !text.is_empty()), session.tools))
}
