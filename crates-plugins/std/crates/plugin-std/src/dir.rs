//! The `ListDir` tool: a bullet tree of a directory, listed breadth first.
//!
//! ListDir stats the directory the call names and walks it through the
//! call's [`Source`], so the run's policy applies. The tree holds
//! at most 15,000 bytes of lines: when the next line would pass that, the
//! walk stops and the answer says so. Directories end in `/`, files and
//! directories share one byte-ordered list, entries named `.git` are
//! skipped, and a link is listed and never entered. An entry whose name
//! holds a control character is left out and counted in a note. The
//! names are trusted output.

mod args;
mod render;
mod walk;

#[cfg(test)]
mod tests;

use runvil_plugin_sdk::{FileError, FileErrorKind, FileType, ToolError, ToolErrorKind, ToolOutput};
use serde_json::Value;

use crate::refusal::{missing_root, not_a_directory, refusal};
use crate::source::Source;
use crate::spec::Definition;
use crate::text::BODY_CAP;

use self::args::Request;

/// Runs one `ListDir` call whose arguments already passed the shared
/// schema check.
///
/// # Errors
/// Returns an invalid-arguments [`ToolError`] naming the parameter for a
/// bad argument, and a message error for any other failure, worded for a
/// model to read.
pub(crate) async fn call(
    source: &impl Source,
    definition: &Definition,
    args: &Value,
) -> Result<ToolOutput, ToolError> {
    let request = args::parse(definition, args)?;
    source
        .review(|| {
            let listing = runvil_plugin_sdk::PermissionRequest::new("files.list", request.target)
                .detail("Scope", "List paths recursively except .git");
            args::patterns(args).fold(listing, |question, pattern| {
                question.detail("Ignore glob", pattern)
            })
        })
        .await?;
    list_directory(source, &definition.wire_name, &request, BODY_CAP).await
}

/// Lists the directory `request` names, with at most `cap` bytes of tree
/// lines. `tool` is the name the model called the tool by.
async fn list_directory(
    source: &impl Source,
    tool: &str,
    request: &Request<'_>,
    cap: usize,
) -> Result<ToolOutput, ToolError> {
    let target = request.target;
    let message = |text: String| ToolError::new(ToolErrorKind::Other, text);
    let failed = |error: FileError| message(refusal(tool, target, &error));
    let stat = match source.stat(target).await {
        Ok(stat) => stat,
        Err(error) if error.kind() == FileErrorKind::NotFound => {
            return Err(message(missing_root(target)));
        }
        Err(error) => return Err(failed(error)),
    };
    check_directory(target, stat.file_type).map_err(message)?;
    let tree = walk::walk(source, target, &request.ignore, cap)
        .await
        .map_err(|failure| message(refusal(tool, &failure.path, &failure.error)))?;
    Ok(ToolOutput::trusted(render::render(&tree)))
}

/// Decides from the kind of node at `path` whether ListDir goes on: a
/// directory does, and so does a link, which is walked through, and
/// anything else gets the sentence that says it is not a directory.
fn check_directory(path: &str, file_type: FileType) -> Result<(), String> {
    match file_type {
        FileType::Directory | FileType::Symlink => Ok(()),
        _ => Err(not_a_directory(path)),
    }
}
