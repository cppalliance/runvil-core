//! The `std` Pack: its [`INFO`] and [`StdPack`], one run's instance, which
//! lists the Pack's tools and hands each call to its tool's module.

use std::sync::Arc;

use runvil_plugin_sdk::{
    BoxFuture, Caller, Pack, PackInfo, ToolCall, ToolError, ToolErrorKind, ToolInfo, ToolOutput,
};
use serde_json::Value;

use crate::check::make_invalid_arguments_error;
use crate::source::Source;
use crate::spec::Definition;

/// The Pack's name and description. Its name is `runvil/std`, so its
/// Pack id is `std`, and a prompt reaches its tools as `std/<name>`.
pub(crate) const INFO: PackInfo = PackInfo::new("runvil/std")
    .description(include_str!(concat!(env!("OUT_DIR"), "/index.summary")))
    .help(include_str!(concat!(env!("OUT_DIR"), "/index.md")));

/// One run's instance of the Pack: the definitions the Plugin parsed when
/// it loaded, which every run shares.
/// It keeps nothing of a call, so each call works only on what the call
/// lends it.
#[derive(Debug)]
pub(crate) struct StdPack {
    definitions: Arc<[Definition]>,
}

impl StdPack {
    pub(crate) fn new(definitions: Arc<[Definition]>) -> StdPack {
        StdPack { definitions }
    }
}

/// The catalog for both Plugin help and execution.
pub(crate) fn tools(definitions: &[Definition]) -> Vec<ToolInfo> {
    definitions
        .iter()
        .map(|definition| {
            ToolInfo::new(
                definition.segment,
                definition.description.clone(),
                definition.parameters.clone(),
            )
            .with_wire_name(definition.wire_name.clone())
            .with_changes_files(changes_files(definition.segment))
        })
        .collect()
}

/// Whether a call of the tool with the id segment `segment` changes files
/// of its run. The Host runs a call of such a tool by itself among the
/// calls of one model reply, after the calls the reply lists before it,
/// so two changes of one reply happen in the order the reply lists them.
fn changes_files(segment: &str) -> bool {
    matches!(segment, "write" | "replace" | "rm")
}

/// The call's arguments, parsed from the JSON text the Host sent for the
/// tool the model calls `wire_name`.
fn parse(wire_name: &str, text: &str) -> Result<Value, ToolError> {
    serde_json::from_str(text).map_err(|error| {
        make_invalid_arguments_error(wire_name, format!("the arguments are not JSON: {error}"))
    })
}

/// Runs one call of the tool of `definitions` named `name` with
/// `arguments`, the JSON text of its arguments, over the files `source`
/// reaches: the schema check first, then the tool.
async fn run(
    definitions: &[Definition],
    name: &str,
    arguments: &str,
    source: &impl Source,
) -> Result<ToolOutput, ToolError> {
    let found = definitions
        .iter()
        .find(|definition| definition.segment == name);
    let Some(definition) = found else {
        return Err(ToolError::new(
            ToolErrorKind::Other,
            format!("std has no tool named {name}"),
        ));
    };
    let args = parse(&definition.wire_name, arguments)?;
    crate::check::check(&definition.wire_name, &definition.parameters, &args)?;
    match definition.segment {
        "read" => crate::read::call(source, definition, &args).await,
        "dir" => crate::dir::call(source, definition, &args).await,
        "glob" => crate::glob::call(source, definition, &args).await,
        "grep" => crate::grep::call(source, definition, &args).await,
        "write" => crate::write::call(source, definition, &args).await,
        "replace" => crate::replace::call(source, definition, &args).await,
        "rm" => crate::rm::call(source, definition, &args).await,
        other => Err(ToolError::new(
            ToolErrorKind::Other,
            format!("std has no tool named {other}"),
        )),
    }
}

/// Dispatches one call with caller-aware error handling: `Caller::Model`
/// receives domain and argument errors as plain trusted text so the model
/// can recover without tripping a tool-call failure, while `Caller::Script`
/// receives the structured [`ToolError`].
async fn dispatch(
    definitions: &[Definition],
    caller: Caller,
    name: &str,
    arguments: &str,
    source: &impl Source,
) -> Result<ToolOutput, ToolError> {
    match (caller, run(definitions, name, arguments, source).await) {
        (Caller::Model, Err(error))
            if matches!(
                error.kind(),
                ToolErrorKind::Other | ToolErrorKind::InvalidArguments
            ) =>
        {
            Ok(ToolOutput::trusted(error.message().to_owned()))
        }
        (_, result) => result,
    }
}

impl Pack for StdPack {
    fn tools(&self) -> Vec<ToolInfo> {
        tools(&self.definitions)
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            dispatch(
                &self.definitions,
                call.caller(),
                call.tool(),
                call.arguments(),
                &call,
            )
            .await
        })
    }
}

#[cfg(test)]
#[path = "pack-tests.rs"]
mod tests;
