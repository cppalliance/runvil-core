//! The `Glob` tool: finds files matching a glob pattern under a directory.
//!
//! Glob walks the target directory depth first in the shared path order
//! (`crate::order`), skipping `.git` and not following symlinks below the
//! root. Results stop at 15,000 bytes (`BODY_CAP`) and are returned as
//! trusted output.

use std::fmt::Write as _;

use runvil_plugin_sdk::{
    FileError, FileErrorKind, FileType, ToolError, ToolErrorKind, ToolOutput, next_step,
};
use serde_json::Value;

use crate::check::{make_invalid_pattern_error, refuse_blank, refuse_unknown};
use crate::matcher::Matcher;
use crate::order::{GIT, has_control, sorted};
use crate::refusal::{missing_root, not_a_directory, refusal};
use crate::source::Source;
use crate::spec::Definition;
use crate::text::BODY_CAP;

/// What a call asks Glob for.
#[derive(Debug)]
struct Request<'a> {
    /// The directory to search in, defaulting to `"/"`.
    target: &'a str,
    /// The validated spelling for review.
    pattern: &'a str,
    /// The compiled glob pattern.
    matcher: Matcher,
}

/// Runs one `Glob` call whose arguments already passed the shared schema
/// check.
///
/// # Errors
/// Returns an invalid-arguments [`ToolError`] naming the parameter for a
/// bad argument, and a message error for a missing or unreadable target
/// directory.
pub(crate) async fn call(
    source: &impl Source,
    definition: &Definition,
    args: &Value,
) -> Result<ToolOutput, ToolError> {
    let request = parse(definition, args)?;
    source
        .review(|| {
            runvil_plugin_sdk::PermissionRequest::new("files.glob", request.target)
                .detail("Scope", "List paths recursively except .git")
                .detail("Include glob", request.pattern)
        })
        .await?;
    glob_files(source, &definition.wire_name, &request, BODY_CAP).await
}

/// Parses and validates `Glob`'s arguments after the shared schema check.
fn parse<'a>(definition: &Definition, args: &'a Value) -> Result<Request<'a>, ToolError> {
    let tool = definition.wire_name.as_str();
    refuse_unknown(tool, &definition.parameters, args)?;
    let pattern = args
        .get("glob_pattern")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let matcher = Matcher::new(pattern)
        .map_err(|error| make_invalid_pattern_error(tool, "glob_pattern", pattern, error))?;
    let target = match args.get("target_directory").and_then(Value::as_str) {
        None | Some("") => "/",
        Some(path) => {
            refuse_blank(tool, "target_directory", path)?;
            path
        }
    };
    Ok(Request {
        target,
        pattern,
        matcher,
    })
}

/// One item on the depth-first traversal stack.
enum Frame {
    /// A directory to list and expand in sorted order.
    Dir {
        /// The path passed to `Source::list`.
        list_path: String,
        /// The normalized absolute virtual path.
        vpath: String,
    },
    /// A non-directory entry ready to match against the glob pattern.
    File {
        /// The normalized absolute virtual path.
        vpath: String,
    },
}

/// How many entries to process between cooperative cancellation pauses.
const PAUSE_EVERY: usize = 32;

/// Walks `request.target` and collects matching file paths up to `cap`
/// bytes of output.
async fn glob_files(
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
    match stat.file_type {
        FileType::Directory | FileType::Symlink => {}
        _ => return Err(message(not_a_directory(target))),
    }

    let root_vpath = normalize_root(target);
    let mut stack = vec![Frame::Dir {
        list_path: target.to_owned(),
        vpath: root_vpath,
    }];
    let mut matches = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    let mut seen = 0usize;

    while let Some(frame) = stack.pop() {
        seen += 1;
        if seen.is_multiple_of(PAUSE_EVERY) {
            next_step().await;
        }
        match frame {
            Frame::File { vpath } => {
                if request.matcher.is_match(&vpath) {
                    let cost = vpath.len() + 1;
                    if used + cost > cap {
                        truncated = true;
                        break;
                    }
                    matches.push(vpath);
                    used += cost;
                }
            }
            Frame::Dir { list_path, vpath } => {
                let entries = match source.list(&list_path).await {
                    Ok(entries) => sorted(entries),
                    Err(error) if list_path == target => return Err(failed(error)),
                    Err(error)
                        if matches!(
                            error.kind(),
                            FileErrorKind::NotFound | FileErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(message(refusal(tool, &list_path, &error))),
                };

                for entry in entries.into_iter().rev() {
                    if entry.name == GIT || has_control(&entry.name) {
                        continue;
                    }
                    let child_list = join_path(&list_path, &entry.name);
                    let child_vpath = join_path(&vpath, &entry.name);
                    if matches!(entry.stat.file_type, FileType::Directory) {
                        stack.push(Frame::Dir {
                            list_path: child_list,
                            vpath: child_vpath,
                        });
                    } else {
                        stack.push(Frame::File { vpath: child_vpath });
                    }
                }
            }
        }
    }

    if matches.is_empty() {
        return Ok(ToolOutput::trusted("No files matched."));
    }
    let mut out = matches.join("\n");
    if truncated {
        let _ = write!(
            out,
            "\n\n[Results truncated at {cap} bytes. Narrow target_directory or glob_pattern \
             to see the rest.]"
        );
    }
    Ok(ToolOutput::trusted(out))
}

/// Normalizes `target` into an absolute virtual path without a trailing
/// slash (except `"/"`).
fn normalize_root(target: &str) -> String {
    let trimmed = target.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        format!("/{trimmed}")
    }
}

/// Joins `name` beneath `parent` without doubling a leading slash.
fn join_path(parent: &str, name: &str) -> String {
    let base = parent.trim_end_matches('/');
    if base.is_empty() {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

#[cfg(test)]
#[path = "glob-tests.rs"]
mod tests;
