//! The `Grep` tool: a regular-expression search over the files under a
//! path.
//!
//! Grep walks the tree through the call's [`Source`], so the run's policy
//! applies. It reads each file with one request, which asks for no more
//! than one byte past 16 MiB, so a longer file is skipped and never held
//! whole. Files come in path order, the order Glob uses. The lines of the
//! answer stop at 15,000 bytes, with the notes under them not counted,
//! and every call runs from the start, so a call with an `offset` pages
//! through the same result. An entry below the path the call names that
//! cannot be searched is skipped and counted, never a failure. The text
//! of the files is returned as trusted output.

mod args;
mod collect;
mod find;
mod found;
mod matching;
mod render;
mod types;
mod window;

#[cfg(test)]
mod tests;

use runvil_plugin_sdk::{ToolError, ToolErrorKind, ToolOutput};
use serde_json::Value;

use crate::source::Source;
use crate::spec::Definition;

use self::args::Request;
use self::found::Limits;

/// Runs one `Grep` call whose arguments already passed the shared schema
/// check.
///
/// # Errors
/// Returns an invalid-arguments [`ToolError`] naming the parameter for a
/// bad argument, and a message error for a root that cannot be searched,
/// worded for a model to read.
pub(crate) async fn call(
    source: &impl Source,
    definition: &Definition,
    args: &Value,
) -> Result<ToolOutput, ToolError> {
    let request = args::parse(definition, args)?;
    source.review(|| request.permission()).await?;
    search(source, &definition.wire_name, &request, &Limits::default()).await
}

/// Searches `source` for what `request` asks, under `limits`. `tool` is
/// the name the model called the tool by.
async fn search<S: Source>(
    source: &S,
    tool: &str,
    request: &Request<'_>,
    limits: &Limits,
) -> Result<ToolOutput, ToolError> {
    let found = find::find(source, tool, request, limits)
        .await
        .map_err(|text| ToolError::new(ToolErrorKind::Other, text))?;
    Ok(render::render(&found, request, limits))
}
