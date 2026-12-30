//! Validate recording arguments against the catalog before opening a journal.
//!
//! ## Invariants
//!
//! - Inspection never interprets an argument as a write destination.
//! - Export delegates path validation and conflict handling to Core.

use std::path::{Path, PathBuf};

use runvil_harness::harness::RunId;
use runvil_harness_journal::MaterializedFiles;
use serde_json::{Map, Value, json};

use super::{InspectKind, InspectQuery};
use crate::{Diagnostic, ExitKind, Redactor};

fn required(args: &Map<String, Value>, name: &str) -> Diagnostic {
    let reason = if args.contains_key(name) {
        "invalid"
    } else {
        "missing"
    };
    Diagnostic::new(
        ExitKind::UsageOrCheck,
        "inspect.invalid_argument",
        format!("{reason} recording argument: {name}"),
        "This operation needs a recording and its journal.",
        "Use runs to select a positive run_id in the named journal.",
    )
}

fn recording_query(operation: &str, args: &Map<String, Value>) -> Result<InspectQuery, Diagnostic> {
    crate::operation(operation)
        .ok_or_else(|| {
            Diagnostic::new(
                ExitKind::Runtime,
                "inspect.catalog_error",
                format!("Missing recording operation: {operation}"),
                "The operation catalog is incomplete.",
                "Check the installed version of Runvil.",
            )
        })?
        .validate(args)
        .map_err(|message| {
            Diagnostic::new(
                ExitKind::UsageOrCheck,
                "inspect.invalid_argument",
                message,
                "The recording arguments are invalid.",
                format!("Check the arguments in runvil doc {operation}."),
            )
        })?;
    let id = args
        .get("run_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| required(args, "run_id"))?;
    let journal = args
        .get("journal")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| required(args, "journal"))?;
    let mut query = InspectQuery::summary(RunId::from_raw(id), Some(PathBuf::from(journal)));
    query.at = number(args, "at")?;
    Ok(query)
}

fn number(args: &Map<String, Value>, name: &str) -> Result<Option<usize>, Diagnostic> {
    args.get(name)
        .map(|v| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| required(args, name))
        })
        .transpose()
}

/// Validates the inspection options and reads the recording.
/// Each selected record stream has its own window and continuation cursor.
///
/// # Errors
/// Returns a diagnostic for invalid arguments or unreadable recordings, sources or files.
pub async fn inspect_recording(
    args: &Map<String, Value>,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    let mut query = recording_query("inspect", args)?;
    let text = |name: &str| args.get(name).and_then(Value::as_str).map(str::to_owned);
    query.task = text("task");
    query.read_store = text("read_store");
    query.read_vfs = text("read_vfs");
    query.from_seq = number(args, "from_seq")?;
    query.limit = number(args, "limit")?;
    query.tail = number(args, "tail")?;
    query.max_bytes = number(args, "max_bytes")?;
    if let Some(value) = args.get("diff") {
        let id = value
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or_else(|| required(args, "diff"))?;
        query.diff = Some(RunId::from_raw(id));
    }
    let mut views = Vec::new();
    for (name, view) in [
        ("usage", InspectKind::Usage),
        ("events", InspectKind::Events),
        ("effects", InspectKind::Effects),
        ("manifest", InspectKind::Manifest),
        ("sources", InspectKind::Sources),
        ("rounds", InspectKind::Rounds),
        ("details", InspectKind::Details),
        ("store", InspectKind::Store),
        ("vfs", InspectKind::Vfs),
    ] {
        if args.get(name).and_then(Value::as_bool) == Some(true) {
            views.push(view);
        }
    }
    if let Some(source) = text("source") {
        views.push(InspectKind::Source(source));
    }
    if let Some(n) = number(args, "top")? {
        views.push(InspectKind::Top(n));
    }
    query.json_report(views, redactor).await
}

/// Exports unredacted store and VFS bytes and returns a redacted receipt.
/// A matching existing file counts as exported. A conflict stops the write.
///
/// # Errors
/// Returns a diagnostic for invalid arguments, an unreadable recording or a failed export.
/// Files written before a failure remain in the directory.
pub async fn export_recording(
    args: &Map<String, Value>,
    redactor: &Redactor,
) -> Result<Value, Diagnostic> {
    let query = recording_query("export", args)?;
    let dir = args
        .get("directory")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| required(args, "directory"))?
        .to_owned();
    let redactor = redactor.clone();
    export_on_worker(move || {
        let (path, journal) = query.open_recording()?;
        let files = query.snapshot(&journal)?;
        drop(journal);
        let paths = export_files(&files, Path::new(&dir))?;
        Ok(redactor.redact_json(&json!({
            "journal": path.to_string_lossy(),
            "run_id": query.run_id.get(),
            "at": query.at,
            "directory": dir,
            "file_count": paths.len(),
            "files": paths,
        })))
    })
    .await
}

pub(super) async fn export_on_worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Diagnostic> + Send + 'static,
) -> Result<T, Diagnostic> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| export_error(&"export worker stopped before returning a result"))?
}

pub(super) fn export_files(
    files: &MaterializedFiles,
    dir: &Path,
) -> Result<Vec<String>, Diagnostic> {
    let exported = files.export(dir).map_err(|err| export_error(&err))?;
    Ok(exported
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect())
}

fn export_error(error: &dyn std::fmt::Display) -> Diagnostic {
    Diagnostic::new(
        ExitKind::Runtime,
        "journal.export_failed",
        format!("cannot export recording: {error}"),
        "The export may be partial. Files already written contain unredacted data.",
        "Check the destination and retry in a trusted empty directory. Conflicting files are never overwritten.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_calls_reject_invalid_options_before_opening_the_journal() {
        let redactor = Redactor::default();
        for args in [
            json!({"journal":"j.db", "run_id":1, "events":"true"}),
            json!({"journal":"j.db", "run_id":1, "events":true, "tail":1, "limit":1}),
            json!({"journal":":memory:", "run_id":1}),
        ] {
            let err = inspect_recording(args.as_object().unwrap(), &redactor)
                .await
                .unwrap_err();
            assert_eq!(err.code(), "inspect.invalid_argument");
        }
        for args in [
            json!({"journal":"j.db", "run_id":1, "directory":"out", "events":true}),
            json!({"journal":":memory:", "run_id":1, "directory":"out"}),
        ] {
            let err = export_recording(args.as_object().unwrap(), &redactor)
                .await
                .unwrap_err();
            assert_eq!(err.code(), "inspect.invalid_argument");
        }
    }
}
