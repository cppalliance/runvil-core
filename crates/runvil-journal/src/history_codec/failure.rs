//! Structural VFS failures. Display text omits fields such as the path
//! on a policy refusal, so it is never an input to this codec.

use std::io::ErrorKind;

use runvil::Error;
use runvil::harness::make_recorder_error;
use runvil::vfs::{PathReason, VfsError};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn encode(error: &VfsError) -> Result<Value, Error> {
    let mut fields = match error {
        VfsError::NotFound { path }
        | VfsError::AlreadyExists { path }
        | VfsError::NotADirectory { path }
        | VfsError::IsADirectory { path }
        | VfsError::DirectoryNotEmpty { path }
        | VfsError::ScopeEnded { path }
        | VfsError::ReadOnly { path }
        | VfsError::RootProtected { path } => json!({ "path": path }),
        VfsError::NotUtf8 { path, valid_up_to } => {
            json!({ "path": path, "valid_up_to": valid_up_to })
        }
        VfsError::InvalidPath { path, reason } => {
            json!({ "path": path, "reason": path_reason(reason.tag())?.tag() })
        }
        VfsError::InvalidRange { path, reason } => {
            json!({ "path": path, "reason": range_reason(reason)? })
        }
        VfsError::Anchor {
            path,
            anchor,
            count,
        } => {
            json!({ "path": path, "anchor": anchor, "count": count })
        }
        VfsError::PermissionDenied { path, reason }
        | VfsError::ApprovalRequired { path, reason } => json!({ "path": path, "reason": reason }),
        VfsError::OutsideRoot { path, detail }
        | VfsError::CrossMount { path, detail }
        | VfsError::Unsupported { path, detail }
        | VfsError::Conflict { path, detail } => json!({ "path": path, "detail": detail }),
        VfsError::Io {
            path,
            kind,
            raw_os_error,
            message,
        } => {
            let name = IO_KINDS
                .iter()
                .find(|(_, value)| value == kind)
                .ok_or_else(|| make_recorder_error("unsupported file I/O error kind"))?
                .0;
            json!({ "path": path, "kind": name, "raw_os_error": raw_os_error, "message": message })
        }
        VfsError::Backend { message } => json!({ "message": message }),
        _ => return Err(make_recorder_error("unsupported VFS failure")),
    };
    fields["tag"] = Value::from(error.tag());
    Ok(fields)
}

fn field<'a, T: Deserialize<'a>>(raw: &'a Value, key: &str) -> Result<T, Error> {
    let value = raw
        .get(key)
        .ok_or_else(|| make_recorder_error(format!("missing VFS failure field: {key}")))?;
    T::deserialize(value).map_err(make_recorder_error)
}

pub(super) fn decode(raw: &Value) -> Result<VfsError, Error> {
    let message = || field(raw, "message");
    let tag = field::<&str>(raw, "tag")?;
    if tag == "backend" {
        return Ok(VfsError::Backend {
            message: message()?,
        });
    }
    let path = field(raw, "path")?;
    let detail = || field(raw, "detail");
    Ok(match tag {
        "not_found" => VfsError::NotFound { path },
        "already_exists" => VfsError::AlreadyExists { path },
        "not_a_directory" => VfsError::NotADirectory { path },
        "is_a_directory" => VfsError::IsADirectory { path },
        "directory_not_empty" => VfsError::DirectoryNotEmpty { path },
        "not_utf8" => VfsError::NotUtf8 {
            path,
            valid_up_to: field(raw, "valid_up_to")?,
        },
        "invalid_path" => VfsError::InvalidPath {
            path,
            reason: path_reason(field(raw, "reason")?)?,
        },
        "invalid_range" => VfsError::InvalidRange {
            path,
            reason: range_reason(field(raw, "reason")?)?,
        },
        "anchor" => VfsError::Anchor {
            path,
            anchor: field(raw, "anchor")?,
            count: field(raw, "count")?,
        },
        "permission_denied" => VfsError::PermissionDenied {
            path,
            reason: field(raw, "reason")?,
        },
        "approval_required" => VfsError::ApprovalRequired {
            path,
            reason: field(raw, "reason")?,
        },
        "scope_ended" => VfsError::ScopeEnded { path },
        "read_only" => VfsError::ReadOnly { path },
        "outside_root" => VfsError::OutsideRoot {
            path,
            detail: detail()?,
        },
        "root_protected" => VfsError::RootProtected { path },
        "cross_mount" => VfsError::CrossMount {
            path,
            detail: detail()?,
        },
        "io" => {
            let code = field::<&str>(raw, "kind")?;
            let kind = IO_KINDS
                .iter()
                .find(|(name, _)| *name == code)
                .ok_or_else(|| make_recorder_error("unknown file I/O error kind"))?
                .1;
            VfsError::Io {
                path,
                kind,
                raw_os_error: field(raw, "raw_os_error")?,
                message: message()?,
            }
        }
        "unsupported" => VfsError::Unsupported {
            path,
            detail: detail()?,
        },
        "conflict" => VfsError::Conflict {
            path,
            detail: detail()?,
        },
        _ => return Err(make_recorder_error("unknown VFS failure tag")),
    })
}

fn path_reason(tag: &str) -> Result<PathReason, Error> {
    [
        PathReason::Empty,
        PathReason::Absolute,
        PathReason::Traversal,
        PathReason::Control,
        PathReason::EmptySegment,
        PathReason::Backslash,
        PathReason::ReservedName,
        PathReason::UnsafeSuffix,
        PathReason::TooLong,
        PathReason::Wildcard,
        PathReason::IntoDescendant,
    ]
    .into_iter()
    .find(|reason| reason.tag() == tag)
    .ok_or_else(|| make_recorder_error("unknown VFS path rule"))
}

// InvalidRange holds &'static str. Resolve only the exact field values
// emitted by runvil-vfs's line reader, never arbitrary database strings.
fn range_reason(value: &str) -> Result<&'static str, Error> {
    [
        "start is required when end is given",
        "start must be at least 1",
        "end must not be before start",
    ]
    .into_iter()
    .find(|reason| *reason == value)
    .ok_or_else(|| make_recorder_error("unknown VFS range rule"))
}

// The OS code is optional and platform-dependent. Keep the actual kind
// independently, even if the backend supplied a different OS mapping.
const IO_KINDS: &[(&str, ErrorKind)] = &[
    ("not_found", ErrorKind::NotFound),
    ("permission_denied", ErrorKind::PermissionDenied),
    ("connection_refused", ErrorKind::ConnectionRefused),
    ("connection_reset", ErrorKind::ConnectionReset),
    ("host_unreachable", ErrorKind::HostUnreachable),
    ("network_unreachable", ErrorKind::NetworkUnreachable),
    ("connection_aborted", ErrorKind::ConnectionAborted),
    ("not_connected", ErrorKind::NotConnected),
    ("addr_in_use", ErrorKind::AddrInUse),
    ("addr_not_available", ErrorKind::AddrNotAvailable),
    ("network_down", ErrorKind::NetworkDown),
    ("broken_pipe", ErrorKind::BrokenPipe),
    ("already_exists", ErrorKind::AlreadyExists),
    ("would_block", ErrorKind::WouldBlock),
    ("not_a_directory", ErrorKind::NotADirectory),
    ("is_a_directory", ErrorKind::IsADirectory),
    ("directory_not_empty", ErrorKind::DirectoryNotEmpty),
    ("read_only_filesystem", ErrorKind::ReadOnlyFilesystem),
    (
        "stale_network_file_handle",
        ErrorKind::StaleNetworkFileHandle,
    ),
    ("invalid_input", ErrorKind::InvalidInput),
    ("invalid_data", ErrorKind::InvalidData),
    ("timed_out", ErrorKind::TimedOut),
    ("write_zero", ErrorKind::WriteZero),
    ("storage_full", ErrorKind::StorageFull),
    ("not_seekable", ErrorKind::NotSeekable),
    ("quota_exceeded", ErrorKind::QuotaExceeded),
    ("file_too_large", ErrorKind::FileTooLarge),
    ("resource_busy", ErrorKind::ResourceBusy),
    ("executable_file_busy", ErrorKind::ExecutableFileBusy),
    ("deadlock", ErrorKind::Deadlock),
    ("crosses_devices", ErrorKind::CrossesDevices),
    ("too_many_links", ErrorKind::TooManyLinks),
    ("invalid_filename", ErrorKind::InvalidFilename),
    ("argument_list_too_long", ErrorKind::ArgumentListTooLong),
    ("interrupted", ErrorKind::Interrupted),
    ("unsupported", ErrorKind::Unsupported),
    ("unexpected_eof", ErrorKind::UnexpectedEof),
    ("out_of_memory", ErrorKind::OutOfMemory),
    ("other", ErrorKind::Other),
];
