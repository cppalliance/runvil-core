//! The error types shared by every VFS layer: [`VfsError`], the one
//! error every operation returns, and [`PathReason`], why a path or
//! glob pattern was refused before any backend saw it.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

/// The single error type returned by every virtual filesystem operation.
///
/// Each variant is one kind of failure and carries its details in public
/// fields. A caller matches on the variant and reads the fields directly.
/// A custom backend builds the variants directly as struct literals.
///
/// The enum is `#[non_exhaustive]` so that downstream crates keep
/// compiling when new variants are added. A `match` on it outside this
/// crate needs a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "tag", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VfsError {
    /// The path is absent from the backend that serves it.
    NotFound {
        /// The canonical path that failed to resolve.
        path: String,
    },
    /// The path already exists where creation required absence.
    AlreadyExists {
        /// The canonical path that was already present.
        path: String,
    },
    /// A directory operation named a non-directory.
    NotADirectory {
        /// The canonical path that is not a directory.
        path: String,
    },
    /// A file operation named a directory.
    IsADirectory {
        /// The canonical path that is a directory.
        path: String,
    },
    /// A directory removal with `recursive` set to `false` named a directory
    /// that still has entries.
    DirectoryNotEmpty {
        /// The canonical path of the directory that still has entries.
        path: String,
    },
    /// Bytes that are invalid UTF-8 appeared where UTF-8 text was required:
    /// in a file's contents, or in the name of a real file or directory.
    NotUtf8 {
        /// The file whose contents are invalid UTF-8, or the directory
        /// holding a name that is.
        path: String,
        /// The length in bytes of the longest valid UTF-8 prefix of the
        /// contents or the name.
        valid_up_to: usize,
    },
    /// The path or glob pattern is malformed or escapes the namespace root.
    InvalidPath {
        /// The rejected path or pattern, exactly as supplied.
        path: String,
        /// The validation rule the path or pattern broke.
        reason: PathReason,
    },
    /// A line range was rejected.
    InvalidRange {
        /// The path the read targeted.
        path: String,
        /// A short human-readable reason the range was rejected.
        #[serde(serialize_with = "range_reason::serialize")]
        reason: &'static str,
    },
    /// A `str_replace` edit failed because its anchor text was empty, absent
    /// from the file, or found more than once.
    Anchor {
        /// The path the edit targeted.
        path: String,
        /// The anchor text. Empty means the anchor was itself invalid and
        /// was refused before any search.
        anchor: String,
        /// The number of times the anchor matched: `0` when it was absent,
        /// and `2` or more when the edit would be ambiguous.
        count: usize,
    },
    /// The handle's policy denied the operation.
    PermissionDenied {
        /// The canonical path the operation targeted.
        path: String,
        /// The policy's verdict text, naming the rule that fired.
        reason: String,
    },
    /// The handle's policy asked for the user's approval, which this layer
    /// never grants, so the operation was refused.
    ApprovalRequired {
        /// The canonical path the operation targeted.
        path: String,
        /// The policy's approval text: what is asked and which rule fired.
        reason: String,
    },
    /// The run or the tool call that owned the access has ended, so the
    /// access refuses every later operation.
    ScopeEnded {
        /// The canonical path the operation targeted.
        path: String,
    },
    /// The mount or backend that serves the path is read-only.
    ReadOnly {
        /// The canonical path the mutation targeted.
        path: String,
    },
    /// A rooted backend refused a path that resolves outside its root
    /// directory or passes through a dangling link.
    OutsideRoot {
        /// The canonical path the operation targeted.
        path: String,
        /// How the path left the root.
        detail: String,
    },
    /// The operation would remove or rename the mounted root, or rename
    /// a path onto it.
    RootProtected {
        /// The root the operation would have replaced or removed.
        path: String,
    },
    /// A two-path operation named paths that different mounts serve.
    CrossMount {
        /// The canonical source path.
        path: String,
        /// The operation and both paths.
        detail: String,
    },
    /// An operating-system I/O call failed for a reason outside the
    /// other variants.
    Io {
        /// The canonical path the operation targeted.
        path: String,
        /// The kind of the I/O failure.
        #[serde(serialize_with = "io_kind::serialize")]
        kind: std::io::ErrorKind,
        /// The operating system's error code, when it reported one.
        raw_os_error: Option<i32>,
        /// The operating system's description of the failure.
        message: String,
    },
    /// The backend that serves the path lacks an implementation of the
    /// operation.
    Unsupported {
        /// The canonical path the operation targeted.
        path: String,
        /// What the backend lacks and why.
        detail: String,
    },
    /// The operation conflicts with another access's claim on the same
    /// path or pattern.
    ///
    /// Two overlapping claims conflict when at least one of them is a write
    /// and the two are concurrent. Two claims are concurrent when the other
    /// claim was made by an identity in another live scope, or in the same
    /// scope at an epoch later than the last one the operation's clock has
    /// seen.
    ///
    /// The claims check makes this error, and only an access that checks
    /// claims runs it: a view of a store does, and an access of a handle
    /// that a caller builds does not. A backend of the caller's own can
    /// still return it.
    Conflict {
        /// The canonical path or pattern both accesses claimed.
        path: String,
        /// A description of the conflict that names both identities and
        /// both claim kinds.
        detail: String,
    },
    /// The backend failed for a reason outside the other variants and
    /// outside any I/O call.
    Backend {
        /// The backend's own diagnosis.
        message: String,
    },
}

impl VfsError {
    /// The path in the current namespace and any free-form explanation
    /// the store view needs to adapt. Other payloads stay untouched.
    pub(crate) fn path_fields(&mut self) -> Option<(&mut String, Option<&mut String>)> {
        Some(match self {
            Self::NotFound { path }
            | Self::AlreadyExists { path }
            | Self::NotADirectory { path }
            | Self::IsADirectory { path }
            | Self::DirectoryNotEmpty { path }
            | Self::NotUtf8 { path, .. }
            | Self::InvalidPath { path, .. }
            | Self::InvalidRange { path, .. }
            | Self::Anchor { path, .. }
            | Self::ScopeEnded { path }
            | Self::ReadOnly { path }
            | Self::RootProtected { path }
            | Self::Io { path, .. } => (path, None),
            Self::PermissionDenied { path, reason } | Self::ApprovalRequired { path, reason } => {
                (path, Some(reason))
            }
            Self::OutsideRoot { path, detail }
            | Self::CrossMount { path, detail }
            | Self::Unsupported { path, detail }
            | Self::Conflict { path, detail } => (path, Some(detail)),
            Self::Backend { .. } => return None,
        })
    }

    /// Returns the stable tag for this variant, such as `not_found` or
    /// `read_only`.
    ///
    /// A store error value holds this tag in its `reason` field, so prompt
    /// code branches on it.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::AlreadyExists { .. } => "already_exists",
            Self::NotADirectory { .. } => "not_a_directory",
            Self::IsADirectory { .. } => "is_a_directory",
            Self::DirectoryNotEmpty { .. } => "directory_not_empty",
            Self::NotUtf8 { .. } => "not_utf8",
            Self::InvalidPath { .. } => "invalid_path",
            Self::InvalidRange { .. } => "invalid_range",
            Self::Anchor { .. } => "anchor",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::ApprovalRequired { .. } => "approval_required",
            Self::ScopeEnded { .. } => "scope_ended",
            Self::ReadOnly { .. } => "read_only",
            Self::OutsideRoot { .. } => "outside_root",
            Self::RootProtected { .. } => "root_protected",
            Self::CrossMount { .. } => "cross_mount",
            Self::Io { .. } => "io",
            Self::Unsupported { .. } => "unsupported",
            Self::Conflict { .. } => "conflict",
            Self::Backend { .. } => "backend",
        }
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { path } => write!(f, "not found: {path}"),
            Self::AlreadyExists { path } => write!(f, "already exists: {path}"),
            Self::NotADirectory { path } => write!(f, "not a directory: {path}"),
            Self::IsADirectory { path } => write!(f, "is a directory: {path}"),
            Self::DirectoryNotEmpty { path } => write!(f, "directory not empty: {path}"),
            Self::NotUtf8 { path, valid_up_to } => {
                write!(f, "not UTF-8: {path}, valid up to byte {valid_up_to}")
            }
            Self::InvalidPath { path, reason } => write!(f, "invalid path {path:?}: {reason}"),
            Self::InvalidRange { path, reason } => {
                write!(f, "invalid line range for {path}: {reason}")
            }
            Self::Anchor {
                path,
                anchor,
                count,
            } => {
                if anchor.is_empty() {
                    write!(f, "str_replace requires a non-empty anchor: {path}")
                } else if *count == 0 {
                    write!(
                        f,
                        "anchor {anchor:?} was not found in {path}, expected exactly one"
                    )
                } else {
                    write!(
                        f,
                        "anchor {anchor:?} occurs {count} times in {path}, expected exactly one"
                    )
                }
            }
            Self::PermissionDenied { reason, .. } => write!(f, "permission denied: {reason}"),
            Self::ApprovalRequired { reason, .. } => write!(f, "approval required: {reason}"),
            Self::ScopeEnded { path } => write!(
                f,
                "access ended: the run or tool call that owned this access has ended, \
                 so {path} can no longer be touched through it"
            ),
            Self::ReadOnly { path } => {
                write!(f, "read-only: {path} is served read-only and cannot change")
            }
            Self::OutsideRoot { detail, .. } => write!(f, "outside the mounted root: {detail}"),
            Self::RootProtected { path } => write!(
                f,
                "root protected: the mounted root {path} cannot be removed, renamed, or replaced"
            ),
            Self::CrossMount { detail, .. } => write!(f, "across mounts: {detail}"),
            Self::Io { path, message, .. } => write!(f, "I/O failure on {path}: {message}"),
            Self::Unsupported { detail, .. } => write!(f, "unsupported operation: {detail}"),
            Self::Conflict { detail, .. } => write!(f, "conflicting claim: {detail}"),
            Self::Backend { message } => write!(f, "backend failure: {message}"),
        }
    }
}

impl std::error::Error for VfsError {}

/// Why a path or glob pattern was rejected before any backend saw it.
///
/// Every [`VfsError::InvalidPath`] carries
/// one. Store operations validate each path and report the first nine
/// reasons. Only glob and rename operations report the last two:
/// [`PathReason::Wildcard`] for a glob pattern whose wildcard grammar is
/// invalid, and [`PathReason::IntoDescendant`] for a rename into the
/// source's own descendant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PathReason {
    /// The path was empty or contained only separators.
    Empty,
    /// The path began with `/`, so it addressed outside the run's namespace.
    Absolute,
    /// The path contained a `.` (current directory) or `..` (parent
    /// directory) segment.
    Traversal,
    /// The path contained a control character (below `0x20`, or `0x7f`).
    Control,
    /// The path contained an empty segment (a `//` run, or a trailing `/`).
    EmptySegment,
    /// The path contained a backslash, which is ambiguous across backends (a
    /// literal byte to one, a separator to another).
    Backslash,
    /// A segment was a platform-reserved device name (for example `CON`,
    /// `NUL`, `COM1`) or held a `:`, which some backends treat as a device
    /// or a stream rather than a file.
    ReservedName,
    /// A segment ended in a byte some backends silently strip (a trailing `.`
    /// or space), so the stored name would differ from the name supplied.
    UnsafeSuffix,
    /// The path exceeded the maximum supported length in bytes.
    TooLong,
    /// The wildcard grammar of a glob pattern is invalid: a run of three or
    /// more `*`, or a `**` that shares its path segment with other characters.
    Wildcard,
    /// A rename named a destination inside the source's own subtree.
    IntoDescendant,
}

impl PathReason {
    /// Returns the short tag for this reason, such as `empty` or `too_long`.
    ///
    /// A store error value holds this tag in its `rule` field.
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            PathReason::Empty => "empty",
            PathReason::Absolute => "absolute",
            PathReason::Traversal => "traversal",
            PathReason::Control => "control",
            PathReason::EmptySegment => "empty_segment",
            PathReason::Backslash => "backslash",
            PathReason::ReservedName => "reserved_name",
            PathReason::UnsafeSuffix => "unsafe_suffix",
            PathReason::TooLong => "too_long",
            PathReason::Wildcard => "wildcard",
            PathReason::IntoDescendant => "into_descendant",
        }
    }
}

impl fmt::Display for PathReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            PathReason::Empty => "path is empty",
            PathReason::Absolute => "path is absolute",
            PathReason::Traversal => "path contains a traversal segment",
            PathReason::Control => "path contains a control character",
            PathReason::EmptySegment => "path contains an empty segment",
            PathReason::Backslash => "path contains a backslash",
            PathReason::ReservedName => "path contains a reserved device name or a colon",
            PathReason::UnsafeSuffix => "path segment ends in an unsafe character",
            PathReason::TooLong => "path is too long",
            PathReason::Wildcard => {
                "use ** as a whole segment and close classes and braces within one segment; use separate patterns for different paths"
            }
            PathReason::IntoDescendant => {
                "a rename cannot move a directory into its own descendant"
            }
        };
        formatter.write_str(text)
    }
}

impl<'de> Deserialize<'de> for VfsError {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "tag", rename_all = "snake_case", deny_unknown_fields)]
        enum VfsErrorWire {
            NotFound {
                path: String,
            },
            AlreadyExists {
                path: String,
            },
            NotADirectory {
                path: String,
            },
            IsADirectory {
                path: String,
            },
            DirectoryNotEmpty {
                path: String,
            },
            NotUtf8 {
                path: String,
                valid_up_to: usize,
            },
            InvalidPath {
                path: String,
                reason: PathReason,
            },
            InvalidRange {
                path: String,
                reason: String,
            },
            Anchor {
                path: String,
                anchor: String,
                count: usize,
            },
            PermissionDenied {
                path: String,
                reason: String,
            },
            ApprovalRequired {
                path: String,
                reason: String,
            },
            ScopeEnded {
                path: String,
            },
            ReadOnly {
                path: String,
            },
            OutsideRoot {
                path: String,
                detail: String,
            },
            RootProtected {
                path: String,
            },
            CrossMount {
                path: String,
                detail: String,
            },
            Io {
                path: String,
                #[serde(deserialize_with = "io_kind::deserialize")]
                kind: std::io::ErrorKind,
                raw_os_error: Option<i32>,
                message: String,
            },
            Unsupported {
                path: String,
                detail: String,
            },
            Conflict {
                path: String,
                detail: String,
            },
            Backend {
                message: String,
            },
        }

        Ok(match VfsErrorWire::deserialize(deserializer)? {
            VfsErrorWire::NotFound { path } => Self::NotFound { path },
            VfsErrorWire::AlreadyExists { path } => Self::AlreadyExists { path },
            VfsErrorWire::NotADirectory { path } => Self::NotADirectory { path },
            VfsErrorWire::IsADirectory { path } => Self::IsADirectory { path },
            VfsErrorWire::DirectoryNotEmpty { path } => Self::DirectoryNotEmpty { path },
            VfsErrorWire::NotUtf8 { path, valid_up_to } => Self::NotUtf8 { path, valid_up_to },
            VfsErrorWire::InvalidPath { path, reason } => Self::InvalidPath { path, reason },
            VfsErrorWire::InvalidRange { path, reason } => Self::InvalidRange {
                path,
                reason: crate::handle::canonical_range_reason(&reason)
                    .ok_or_else(|| serde::de::Error::custom("unknown VFS range rule"))?,
            },
            VfsErrorWire::Anchor {
                path,
                anchor,
                count,
            } => Self::Anchor {
                path,
                anchor,
                count,
            },
            VfsErrorWire::PermissionDenied { path, reason } => {
                Self::PermissionDenied { path, reason }
            }
            VfsErrorWire::ApprovalRequired { path, reason } => {
                Self::ApprovalRequired { path, reason }
            }
            VfsErrorWire::ScopeEnded { path } => Self::ScopeEnded { path },
            VfsErrorWire::ReadOnly { path } => Self::ReadOnly { path },
            VfsErrorWire::OutsideRoot { path, detail } => Self::OutsideRoot { path, detail },
            VfsErrorWire::RootProtected { path } => Self::RootProtected { path },
            VfsErrorWire::CrossMount { path, detail } => Self::CrossMount { path, detail },
            VfsErrorWire::Io {
                path,
                kind,
                raw_os_error,
                message,
            } => Self::Io {
                path,
                kind,
                raw_os_error,
                message,
            },
            VfsErrorWire::Unsupported { path, detail } => Self::Unsupported { path, detail },
            VfsErrorWire::Conflict { path, detail } => Self::Conflict { path, detail },
            VfsErrorWire::Backend { message } => Self::Backend { message },
        })
    }
}

/// Maps `VfsError::InvalidRange::reason` only to the line reader's canonical
/// static messages so deserialization never leaks strings or accepts unknown
/// reasons.
mod range_reason {
    use serde::{Serializer, ser};

    use crate::handle::canonical_range_reason;

    pub(super) fn serialize<S: Serializer>(
        reason: &&'static str,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let canonical = canonical_range_reason(reason)
            .ok_or_else(|| ser::Error::custom("unknown VFS range rule"))?;
        serializer.serialize_str(canonical)
    }
}

/// Encodes `std::io::ErrorKind` by stable name independently of OS error codes.
mod io_kind {
    use std::io::ErrorKind;

    use serde::{Deserialize, Deserializer, Serializer, de, ser};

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

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        kind: &ErrorKind,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let name = IO_KINDS
            .iter()
            .find(|(_, value)| value == kind)
            .ok_or_else(|| ser::Error::custom("unsupported file I/O error kind"))?
            .0;
        serializer.serialize_str(name)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ErrorKind, D::Error> {
        let code = String::deserialize(deserializer)?;
        IO_KINDS
            .iter()
            .find(|(name, _)| *name == code)
            .map(|(_, kind)| *kind)
            .ok_or_else(|| de::Error::custom("unknown file I/O error kind"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{PathReason, VfsError};

    /// One of every variant, each with its tag and its display text.
    fn every_variant() -> Vec<(VfsError, &'static str, &'static str)> {
        let path = || "/x".to_owned();
        vec![
            (
                VfsError::NotFound { path: path() },
                "not_found",
                "not found: /x",
            ),
            (
                VfsError::AlreadyExists { path: path() },
                "already_exists",
                "already exists: /x",
            ),
            (
                VfsError::NotADirectory { path: path() },
                "not_a_directory",
                "not a directory: /x",
            ),
            (
                VfsError::IsADirectory { path: path() },
                "is_a_directory",
                "is a directory: /x",
            ),
            (
                VfsError::DirectoryNotEmpty { path: path() },
                "directory_not_empty",
                "directory not empty: /x",
            ),
            (
                VfsError::NotUtf8 {
                    path: path(),
                    valid_up_to: 3,
                },
                "not_utf8",
                "not UTF-8: /x, valid up to byte 3",
            ),
            (
                VfsError::InvalidPath {
                    path: String::new(),
                    reason: PathReason::Empty,
                },
                "invalid_path",
                "invalid path \"\": path is empty",
            ),
            (
                VfsError::InvalidRange {
                    path: path(),
                    reason: "start is below 1",
                },
                "invalid_range",
                "invalid line range for /x: start is below 1",
            ),
            (
                VfsError::Anchor {
                    path: path(),
                    anchor: "TODO".to_owned(),
                    count: 2,
                },
                "anchor",
                "anchor \"TODO\" occurs 2 times in /x, expected exactly one",
            ),
            (
                VfsError::PermissionDenied {
                    path: path(),
                    reason: "denied".to_owned(),
                },
                "permission_denied",
                "permission denied: denied",
            ),
            (
                VfsError::ApprovalRequired {
                    path: path(),
                    reason: "ask".to_owned(),
                },
                "approval_required",
                "approval required: ask",
            ),
            (
                VfsError::ScopeEnded { path: path() },
                "scope_ended",
                "access ended: the run or tool call that owned this access has ended, \
             so /x can no longer be touched through it",
            ),
            (
                VfsError::ReadOnly { path: path() },
                "read_only",
                "read-only: /x is served read-only and cannot change",
            ),
            (
                VfsError::OutsideRoot {
                    path: path(),
                    detail: "/x escapes the mounted root".to_owned(),
                },
                "outside_root",
                "outside the mounted root: /x escapes the mounted root",
            ),
            (
                VfsError::RootProtected {
                    path: "/".to_owned(),
                },
                "root_protected",
                "root protected: the mounted root / cannot be removed, renamed, or replaced",
            ),
            (
                VfsError::CrossMount {
                    path: path(),
                    detail: "rename of /x to /y".to_owned(),
                },
                "cross_mount",
                "across mounts: rename of /x to /y",
            ),
            (
                VfsError::Io {
                    path: path(),
                    kind: std::io::ErrorKind::PermissionDenied,
                    raw_os_error: Some(13),
                    message: "access denied".to_owned(),
                },
                "io",
                "I/O failure on /x: access denied",
            ),
            (
                VfsError::Unsupported {
                    path: path(),
                    detail: "no".to_owned(),
                },
                "unsupported",
                "unsupported operation: no",
            ),
            (
                VfsError::Conflict {
                    path: path(),
                    detail: "d".to_owned(),
                },
                "conflict",
                "conflicting claim: d",
            ),
            (
                VfsError::Backend {
                    message: "m".to_owned(),
                },
                "backend",
                "backend failure: m",
            ),
        ]
    }

    #[test]
    fn the_derives_hold_as_before() {
        // Clone, PartialEq, Eq, and Debug stay available on the struct
        // variants: backends compare and clone errors.
        let error = VfsError::NotFound {
            path: "/x".to_owned(),
        };
        let clone = error.clone();
        assert_eq!(error, clone);
        assert!(format!("{error:?}").contains("NotFound"));
        assert_eq!(
            VfsError::InvalidPath {
                path: String::new(),
                reason: PathReason::Empty,
            },
            VfsError::InvalidPath {
                path: String::new(),
                reason: PathReason::Empty,
            }
        );
    }

    #[test]
    fn every_variant_displays_with_its_own_prefix() {
        for (error, _, text) in every_variant() {
            assert_eq!(error.to_string(), text);
        }
    }

    #[test]
    fn every_variant_has_its_own_stable_tag() {
        let variants = every_variant();
        for (error, tag, _) in &variants {
            assert_eq!(error.tag(), *tag, "{error:?}");
        }
        let distinct: BTreeSet<&str> = variants.iter().map(|(error, ..)| error.tag()).collect();
        assert_eq!(
            distinct.len(),
            variants.len(),
            "no two variants share a tag"
        );
    }

    #[test]
    fn every_path_reason_has_its_own_stable_tag() {
        let reasons = [
            (PathReason::Empty, "empty"),
            (PathReason::Absolute, "absolute"),
            (PathReason::Traversal, "traversal"),
            (PathReason::Control, "control"),
            (PathReason::EmptySegment, "empty_segment"),
            (PathReason::Backslash, "backslash"),
            (PathReason::ReservedName, "reserved_name"),
            (PathReason::UnsafeSuffix, "unsafe_suffix"),
            (PathReason::TooLong, "too_long"),
            (PathReason::Wildcard, "wildcard"),
            (PathReason::IntoDescendant, "into_descendant"),
        ];
        for (reason, tag) in reasons {
            assert_eq!(reason.tag(), tag, "{reason:?}");
        }
        let distinct: BTreeSet<&str> = reasons.iter().map(|(reason, _)| reason.tag()).collect();
        assert_eq!(distinct.len(), reasons.len(), "no two reasons share a tag");
    }

    #[test]
    fn every_error_variant_and_reason_round_trips_and_rejects_unknown_range_reason() {
        for (error, tag, _) in every_variant() {
            let error = match error {
                VfsError::InvalidRange { path, .. } => VfsError::InvalidRange {
                    path,
                    reason: "start must be at least 1",
                },
                other => other,
            };
            let raw = serde_json::to_value(&error).unwrap();
            assert_eq!(raw["tag"], tag, "{error:?}");
            assert_eq!(serde_json::from_value::<VfsError>(raw).unwrap(), error);
        }
        let bad = VfsError::InvalidRange {
            path: "/x".to_owned(),
            reason: "not canonical",
        };
        assert!(serde_json::to_value(&bad).is_err());
        assert!(
            serde_json::from_value::<VfsError>(serde_json::json!({
                "tag": "invalid_range",
                "path": "/x",
                "reason": "not canonical"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<VfsError>(serde_json::json!({
                "tag": "not_found",
                "path": "/x",
                "extra": 1
            }))
            .is_err()
        );
    }
}
