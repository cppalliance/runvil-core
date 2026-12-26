//! Tests for the file functions of a tool call's step: the operation each
//! takes as its step's request, what each is refused for as a misuse
//! across all nine C callbacks, what an answer lends the step after a
//! request, how a `VfsError` reads to a Plugin, and whole calls that ask
//! the files of a call.

use std::ffi::c_void;
use std::io;
use std::ptr;
use std::slice;
use std::sync::{Arc, Mutex};

use runvil_plugin::testing::TestCall;
use runvil_plugin::{Entry, FileType, PathReason, Stat, VfsError, VfsOp, VfsOutcome};
use runvil_plugin_sys::{
    RV_FILE_ERROR_ALREADY_EXISTS, RV_FILE_ERROR_DENIED, RV_FILE_ERROR_IO, RV_FILE_ERROR_NOT_EMPTY,
    RV_FILE_TYPE_OTHER, RV_FILE_TYPE_SYMLINK, RV_PACK_NEW, RV_PLUGIN_LOAD, RV_TOOL_CALL,
};
use runvil_types::ErrorCode;
use serde_json::json;

use super::{
    Answer, Wanted, describe, file_bytes, file_flag, file_pair, file_path, file_read, raw_stat,
};
use crate::fakes::*;
use crate::session;

/// The files every whole call below works on.
const FILES: &[(&str, &str)] = &[("/notes/a.md", "hello"), ("/notes/b.md", "")];

/// Runs `step` as one `RV_TOOL_CALL` step, returning `(output, request, misuse)`.
fn in_step<T>(step: impl FnOnce(*mut c_void) -> T) -> (T, Option<VfsOp>, Option<&'static str>) {
    let mut out = None;
    let (_status, session) = session::open(RV_TOOL_CALL, |ctx| {
        out = Some(step(ctx));
        RV_OK
    });
    (out.expect("the step ran"), session.request, session.misuse)
}

struct FileCallbackCase {
    name: &'static str,
    path_noun: &'static str,
    call_valid: fn(*mut c_void) -> RvStatus,
    call_path: fn(*mut c_void, RvStr) -> RvStatus,
    expected_op: VfsOp,
    expected_wanted: Wanted,
}

fn all_file_callbacks() -> Vec<FileCallbackCase> {
    vec![
        FileCallbackCase {
            name: "file_stat",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_path` before reading the literal path.
                unsafe { file_path::<false>(ctx, rv_str("/notes/a.md")) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_path` validates `ctx` and `p` before reading.
                unsafe { file_path::<false>(ctx, p) }
            },
            expected_op: VfsOp::Stat {
                path: "/notes/a.md".to_owned(),
            },
            expected_wanted: Wanted::Stat,
        },
        FileCallbackCase {
            name: "file_list",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_path` before reading the literal path.
                unsafe { file_path::<true>(ctx, rv_str("notes")) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_path` validates `ctx` and `p` before reading.
                unsafe { file_path::<true>(ctx, p) }
            },
            expected_op: VfsOp::List {
                path: "notes".to_owned(),
            },
            expected_wanted: Wanted::Entries,
        },
        FileCallbackCase {
            name: "file_read",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_read` before reading the literal path.
                unsafe { file_read(ctx, rv_str("/notes/a.md"), 1, 3) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_read` validates `ctx` and `p` before reading.
                unsafe { file_read(ctx, p, 1, 3) }
            },
            expected_op: VfsOp::ReadRange {
                path: "/notes/a.md".to_owned(),
                offset: 1,
                len: 3,
            },
            expected_wanted: Wanted::Bytes(3),
        },
        FileCallbackCase {
            name: "file_write",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_bytes` before reading path/bytes.
                unsafe { file_bytes::<false>(ctx, rv_str("/a"), rv_bytes(b"text")) }
            },
            call_path: |ctx, p| {
                // SAFETY: path is validated before bytes are read.
                unsafe {
                    file_bytes::<false>(
                        ctx,
                        p,
                        RvBytes {
                            ptr: ptr::null(),
                            len: 2,
                        },
                    )
                }
            },
            expected_op: VfsOp::Write {
                path: "/a".to_owned(),
                contents: b"text".to_vec(),
            },
            expected_wanted: Wanted::Nothing,
        },
        FileCallbackCase {
            name: "file_append",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_bytes` before reading path/bytes.
                unsafe { file_bytes::<true>(ctx, rv_str("/a"), rv_bytes(b"text")) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_bytes` validates `ctx` and `p` before reading.
                unsafe { file_bytes::<true>(ctx, p, rv_bytes(b"text")) }
            },
            expected_op: VfsOp::Append {
                path: "/a".to_owned(),
                contents: b"text".to_vec(),
            },
            expected_wanted: Wanted::Nothing,
        },
        FileCallbackCase {
            name: "file_mkdir",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_flag` before reading the literal path.
                unsafe { file_flag::<false>(ctx, rv_str("/a"), 1) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_flag` validates `ctx` and `p` before reading.
                unsafe { file_flag::<false>(ctx, p, 1) }
            },
            expected_op: VfsOp::Mkdir {
                path: "/a".to_owned(),
                recursive: true,
            },
            expected_wanted: Wanted::Nothing,
        },
        FileCallbackCase {
            name: "file_remove",
            path_noun: "the path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_flag` before reading the literal path.
                unsafe { file_flag::<true>(ctx, rv_str("/a"), 0) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_flag` validates `ctx` and `p` before reading.
                unsafe { file_flag::<true>(ctx, p, 0) }
            },
            expected_op: VfsOp::Remove {
                path: "/a".to_owned(),
                recursive: false,
            },
            expected_wanted: Wanted::Nothing,
        },
        FileCallbackCase {
            name: "file_rename",
            path_noun: "the source path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_pair` before reading the literal paths.
                unsafe { file_pair::<false>(ctx, rv_str("/a"), rv_str("/b")) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_pair` validates `ctx` and `p` before reading.
                unsafe { file_pair::<false>(ctx, p, rv_str("/b")) }
            },
            expected_op: VfsOp::Rename {
                from: "/a".to_owned(),
                to: "/b".to_owned(),
            },
            expected_wanted: Wanted::Nothing,
        },
        FileCallbackCase {
            name: "file_copy",
            path_noun: "the source path",
            call_valid: |ctx| {
                // SAFETY: `ctx` is validated by `file_pair` before reading the literal paths.
                unsafe { file_pair::<true>(ctx, rv_str("/a"), rv_str("/b")) }
            },
            call_path: |ctx, p| {
                // SAFETY: `file_pair` validates `ctx` and `p` before reading.
                unsafe { file_pair::<true>(ctx, p, rv_str("/b")) }
            },
            expected_op: VfsOp::Copy {
                from: "/a".to_owned(),
                to: "/b".to_owned(),
            },
            expected_wanted: Wanted::Nothing,
        },
    ]
}

#[test]
fn every_file_function_takes_its_request_as_an_operation_and_maps_wanted() {
    for case in all_file_callbacks() {
        let got = in_step(case.call_valid);
        assert_eq!(
            got,
            (RV_OK, Some(case.expected_op.clone()), None),
            "{}",
            case.name
        );
        assert_eq!(
            Wanted::by(&case.expected_op),
            case.expected_wanted,
            "{}",
            case.name
        );
    }
}

#[test]
fn every_file_function_refuses_bad_paths_wrong_ctx_wrong_verb_and_step_ordering() {
    let long = "a".repeat(4097);
    let null_path = RvStr {
        ptr: ptr::null(),
        len: 2,
    };
    let bad_utf8 = rv_str_bytes(&[0xff, 0xfe]);
    let done = result(RV_RESULT_TRUSTED, rv_str("done"));

    for case in all_file_callbacks() {
        let name = case.name;
        let noun = case.path_noun;
        for (bad_path, suffix) in [
            (rv_str(&long), "is longer than 4096 bytes"),
            (null_path, "has a NULL pointer and a nonzero length"),
            (bad_utf8, "is not UTF-8"),
        ] {
            let (status, req, misuse) = in_step(|ctx| (case.call_path)(ctx, bad_path));
            assert_eq!(status, RV_ERR_MISUSE, "{name}: {suffix}");
            assert_eq!(req, None, "{name}: {suffix}");
            assert_eq!(
                misuse,
                Some(format!("{noun} {suffix}")).as_deref(),
                "{name}: {suffix}"
            );
        }

        let wrong_ctx = in_step(|_ctx| (case.call_valid)(ptr::null_mut()));
        assert_eq!(
            wrong_ctx,
            (
                RV_ERR_MISUSE,
                None,
                Some(
                    "a tool call function was handed a ctx other than the open RV_TOOL_CALL step's"
                )
            ),
            "{name}: wrong ctx"
        );

        for verb in [RV_PACK_NEW, RV_PLUGIN_LOAD] {
            let (status, session) = session::open(verb, |ctx| (case.call_valid)(ctx));
            assert_eq!(
                (status, session.misuse, session.request),
                (
                    RV_ERR_MISUSE,
                    Some("a tool call function was called outside RV_TOOL_CALL"),
                    None,
                ),
                "{name}: verb {verb}"
            );
        }

        let closed = session::closed(|| (case.call_valid)(ptr::null_mut()));
        assert_eq!(closed, RV_ERR_MISUSE, "{name}: closed");

        // Request after finish (even with an invalid path, step state is checked first).
        let (statuses, req, misuse) = in_step(|ctx| {
            // SAFETY: `finish` reads live `done`, and `call_path` refuses step state first.
            unsafe {
                (
                    crate::call::finish(ctx, &raw const done),
                    (case.call_path)(ctx, null_path),
                )
            }
        });
        assert_eq!(statuses, (RV_OK, RV_ERR_MISUSE), "{name}: after finish");
        assert_eq!(req, None, "{name}: after finish");
        assert_eq!(
            misuse,
            Some("a step made a file request after it called finish"),
            "{name}: after finish"
        );

        // Finish after request.
        let (statuses, req, misuse) = in_step(|ctx| {
            // SAFETY: `call_valid` uses live literals and `finish` reads live `done`.
            unsafe {
                (
                    (case.call_valid)(ctx),
                    crate::call::finish(ctx, &raw const done),
                )
            }
        });
        assert_eq!(statuses, (RV_OK, RV_ERR_MISUSE), "{name}: finish after");
        assert_eq!(req, Some(case.expected_op.clone()), "{name}: finish after");
        assert_eq!(
            misuse,
            Some("a step called finish after it made a file request"),
            "{name}: finish after"
        );

        // Second request in one step (checked before reading the second request's path).
        let (statuses, req, misuse) =
            in_step(|ctx| ((case.call_valid)(ctx), (case.call_path)(ctx, null_path)));
        assert_eq!(statuses, (RV_OK, RV_ERR_MISUSE), "{name}: second request");
        assert_eq!(
            req,
            Some(case.expected_op.clone()),
            "{name}: second request"
        );
        assert_eq!(
            misuse,
            Some("a step made a second file request"),
            "{name}: second request"
        );
    }
}

#[test]
fn a_read_asks_for_no_offset_and_no_length_past_what_a_file_can_have() {
    // SAFETY: the open step's `ctx` and a live path.
    let read = in_step(|ctx| unsafe { file_read(ctx, rv_str("/a"), u64::MAX, u64::MAX) });
    let asked = VfsOp::ReadRange {
        path: "/a".to_owned(),
        offset: i64::MAX.unsigned_abs(),
        len: u64::try_from(usize::MAX).unwrap_or(u64::MAX),
    };
    assert_eq!(read, (RV_OK, Some(asked), None));
}

#[test]
fn write_and_append_enforce_16_mib_bound_and_accept_exact_bound_and_empty_null() {
    let byte = 0_u8;
    for (bytes, misuse) in [
        (
            RvBytes {
                ptr: &raw const byte,
                len: 16_777_217,
            },
            "the run of bytes is longer than 16777216 bytes",
        ),
        (
            RvBytes {
                ptr: ptr::null(),
                len: 2,
            },
            "the run of bytes has a NULL pointer and a nonzero length",
        ),
    ] {
        // SAFETY: the function refuses the bytes before it reads through them.
        let write = in_step(|ctx| unsafe { file_bytes::<false>(ctx, rv_str("/a"), bytes) });
        assert_eq!(write, (RV_ERR_MISUSE, None, Some(misuse)));
        // SAFETY: as above.
        let append = in_step(|ctx| unsafe { file_bytes::<true>(ctx, rv_str("/a"), bytes) });
        assert_eq!(append, (RV_ERR_MISUSE, None, Some(misuse)));
    }

    let none = RvBytes {
        ptr: ptr::null(),
        len: 0,
    };
    // SAFETY: a zero length reads no byte.
    let empty_write = in_step(|ctx| unsafe { file_bytes::<false>(ctx, rv_str("/a"), none) });
    assert_eq!(
        empty_write,
        (
            RV_OK,
            Some(VfsOp::Write {
                path: "/a".to_owned(),
                contents: Vec::new()
            }),
            None
        )
    );
    // SAFETY: a zero length reads no byte.
    let empty_append = in_step(|ctx| unsafe { file_bytes::<true>(ctx, rv_str("/a"), none) });
    assert_eq!(
        empty_append,
        (
            RV_OK,
            Some(VfsOp::Append {
                path: "/a".to_owned(),
                contents: Vec::new()
            }),
            None
        )
    );

    let exact_limit = vec![b'x'; 16_777_216];
    let exact_bytes = rv_bytes(&exact_limit);
    // SAFETY: `exact_bytes` points to a live 16 MiB buffer.
    let (w_status, _, w_misuse) =
        in_step(|ctx| unsafe { file_bytes::<false>(ctx, rv_str("/a"), exact_bytes) });
    assert_eq!((w_status, w_misuse), (RV_OK, None));
    // SAFETY: as above.
    let (a_status, _, a_misuse) =
        in_step(|ctx| unsafe { file_bytes::<true>(ctx, rv_str("/a"), exact_bytes) });
    assert_eq!((a_status, a_misuse), (RV_OK, None));
}

#[test]
fn recursive_flag_and_destination_path_breaches_are_recorded_misuses() {
    let misuse = Some("recursive is neither 0 nor 1");
    let bad_mkdir = in_step(|ctx| {
        // SAFETY: the open step's `ctx` and a live path.
        unsafe { file_flag::<false>(ctx, rv_str("/a"), 2) }
    });
    assert_eq!(bad_mkdir, (RV_ERR_MISUSE, None, misuse));
    let bad_remove = in_step(|ctx| {
        // SAFETY: as above.
        unsafe { file_flag::<true>(ctx, rv_str("/a"), u32::MAX) }
    });
    assert_eq!(bad_remove, (RV_ERR_MISUSE, None, misuse));

    let long = "a".repeat(4097);
    let bad = rv_str_bytes(&[0xff, 0xfe]);
    let null = RvStr {
        ptr: ptr::null(),
        len: 2,
    };
    for (from, to, expected) in [
        (
            rv_str("/a"),
            rv_str(&long),
            "the destination path is longer than 4096 bytes",
        ),
        (
            rv_str("/a"),
            null,
            "the destination path has a NULL pointer and a nonzero length",
        ),
        (rv_str("/a"), bad, "the destination path is not UTF-8"),
        // Source is checked before destination.
        (bad, rv_str(&long), "the source path is not UTF-8"),
    ] {
        // SAFETY: the open step's `ctx` and paths valid for their lengths or refused first.
        let rename = in_step(|ctx| unsafe { file_pair::<false>(ctx, from, to) });
        assert_eq!(rename, (RV_ERR_MISUSE, None, Some(expected)));
        // SAFETY: as above.
        let copy = in_step(|ctx| unsafe { file_pair::<true>(ctx, from, to) });
        assert_eq!(copy, (RV_ERR_MISUSE, None, Some(expected)));
    }
}

fn holds_nothing(answer: &RvFileAnswer) -> bool {
    (answer.stat.file_type, answer.stat.reserved, answer.stat.len) == (0, 0, 0)
        && answer.entries.ptr.is_null()
        && answer.entries.len == 0
        && answer.bytes.ptr.is_null()
        && answer.bytes.len == 0
}

fn holds_no_error(answer: &RvFileAnswer) -> bool {
    (answer.error.kind, answer.error.reserved) == (0, 0)
        && answer.error.text.ptr.is_null()
        && answer.error.text.len == 0
}

#[test]
fn answer_to_populates_only_the_requested_field_or_the_error() {
    // 1. Stat
    let answer = Answer::to(
        Wanted::Stat,
        Ok(VfsOutcome::Stat(Stat::new(FileType::File, 5))),
    );
    let raw = answer.raw();
    assert_eq!((raw.size, raw.status), (size_u32::<RvFileAnswer>(), RV_OK));
    assert_eq!(
        (raw.stat.file_type, raw.stat.reserved, raw.stat.len),
        (RV_FILE_TYPE_FILE, 0, 5)
    );
    assert!(raw.entries.ptr.is_null() && raw.entries.len == 0);
    assert!(raw.bytes.ptr.is_null() && raw.bytes.len == 0);
    assert!(holds_no_error(&raw));

    // 2. Listing (non-empty and empty)
    let listed = VfsOutcome::Entries(vec![
        Entry::new("a.md", Stat::new(FileType::File, 5)),
        Entry::new("sub", Stat::new(FileType::Directory, 0)),
    ]);
    let answer = Answer::to(Wanted::Entries, Ok(listed));
    let raw = answer.raw();
    assert_eq!(raw.status, RV_OK);
    // SAFETY: entries and names are valid while `answer` lives.
    let entries: Vec<(String, u32, u64)> =
        unsafe { slice::from_raw_parts(raw.entries.ptr, raw.entries.len) }
            .iter()
            .map(|entry| (text(entry.name), entry.stat.file_type, entry.stat.len))
            .collect();
    assert_eq!(
        entries,
        [
            ("a.md".to_owned(), RV_FILE_TYPE_FILE, 5),
            ("sub".to_owned(), RV_FILE_TYPE_DIRECTORY, 0),
        ]
    );
    assert_eq!(
        (raw.stat.file_type, raw.stat.reserved, raw.stat.len),
        (0, 0, 0)
    );
    assert!(raw.bytes.ptr.is_null() && raw.bytes.len == 0 && holds_no_error(&raw));

    // 3. Bounded reads
    for (most, held) in [(u64::MAX, &b"hello"[..]), (5, b"hello"), (3, b"hel")] {
        let answer = Answer::to(
            Wanted::Bytes(most),
            Ok(VfsOutcome::Bytes(b"hello".to_vec())),
        );
        let raw = answer.raw();
        assert_eq!(raw.status, RV_OK);
        // SAFETY: bytes are valid while `answer` lives.
        let bytes = unsafe { slice::from_raw_parts(raw.bytes.ptr, raw.bytes.len) };
        assert_eq!(bytes, held, "at most {most} bytes");
        assert!(raw.entries.ptr.is_null() && raw.entries.len == 0 && holds_no_error(&raw));
    }

    // 4. Empty listing, zero-byte reads, and Unit change hold nothing and no error
    for answer in [
        Answer::to(Wanted::Entries, Ok(VfsOutcome::Entries(Vec::new()))),
        Answer::to(Wanted::Bytes(9), Ok(VfsOutcome::Bytes(Vec::new()))),
        Answer::to(Wanted::Bytes(0), Ok(VfsOutcome::Bytes(b"hello".to_vec()))),
        Answer::to(Wanted::Nothing, Ok(VfsOutcome::Unit)),
    ] {
        let raw = answer.raw();
        assert_eq!((raw.size, raw.status), (size_u32::<RvFileAnswer>(), RV_OK));
        assert!(holds_nothing(&raw) && holds_no_error(&raw));
    }

    // 5. Failed operations and mismatched outcomes hold error and nothing else
    let absent = VfsError::NotFound {
        path: "/absent".to_owned(),
    };
    for wanted in [
        Wanted::Stat,
        Wanted::Entries,
        Wanted::Bytes(9),
        Wanted::Nothing,
    ] {
        let answer = Answer::to(wanted, Err(absent.clone()));
        let raw = answer.raw();
        assert_eq!(raw.status, RV_ERR_FILE, "{wanted:?}");
        assert_eq!(
            (raw.error.kind, raw.error.reserved, text(raw.error.text)),
            (RV_FILE_ERROR_NOT_FOUND, 0, "not found: /absent".to_owned()),
            "{wanted:?}"
        );
        assert!(holds_nothing(&raw), "{wanted:?}");
    }

    let stat = || VfsOutcome::Stat(Stat::new(FileType::File, 5));
    for (wanted, outcome) in [
        (Wanted::Stat, VfsOutcome::Unit),
        (Wanted::Entries, stat()),
        (Wanted::Bytes(9), VfsOutcome::Text("hello".to_owned())),
        (Wanted::Nothing, stat()),
    ] {
        let answer = Answer::to(wanted, Ok(outcome));
        let raw = answer.raw();
        assert_eq!(raw.status, RV_ERR_FILE, "{wanted:?}");
        assert_eq!(
            (raw.error.kind, text(raw.error.text)),
            (
                RV_FILE_ERROR_OTHER,
                "the file operation returned something other than what was asked for".to_owned()
            ),
            "{wanted:?}"
        );
        assert!(holds_nothing(&raw), "{wanted:?}");
    }
}

#[test]
fn each_kind_of_node_and_each_vfs_error_maps_to_its_contract_representation() {
    for (file_type, raw) in [
        (FileType::File, RV_FILE_TYPE_FILE),
        (FileType::Directory, RV_FILE_TYPE_DIRECTORY),
        (FileType::Symlink, RV_FILE_TYPE_SYMLINK),
        (FileType::Fifo, RV_FILE_TYPE_OTHER),
        (FileType::Socket, RV_FILE_TYPE_OTHER),
        (FileType::CharDevice, RV_FILE_TYPE_OTHER),
        (FileType::BlockDevice, RV_FILE_TYPE_OTHER),
    ] {
        let stat = raw_stat(&Stat::new(file_type, 7));
        assert_eq!(
            (stat.file_type, stat.reserved, stat.len),
            (raw, 0, 7),
            "{file_type:?}"
        );
    }

    let path = || "/x".to_owned();
    for (error, kind, expected_text) in [
        (
            VfsError::NotFound { path: path() },
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /x",
        ),
        (
            VfsError::AlreadyExists { path: path() },
            RV_FILE_ERROR_ALREADY_EXISTS,
            "already exists: /x",
        ),
        (
            VfsError::NotADirectory { path: path() },
            RV_FILE_ERROR_NOT_A_DIRECTORY,
            "not a directory: /x",
        ),
        (
            VfsError::IsADirectory { path: path() },
            RV_FILE_ERROR_IS_A_DIRECTORY,
            "is a directory: /x",
        ),
        (
            VfsError::DirectoryNotEmpty { path: path() },
            RV_FILE_ERROR_NOT_EMPTY,
            "directory not empty: /x",
        ),
        (
            VfsError::PermissionDenied {
                path: path(),
                reason: "the mode allows only markdown".to_owned(),
            },
            RV_FILE_ERROR_DENIED,
            "the mode allows only markdown",
        ),
        (
            VfsError::ApprovalRequired {
                path: path(),
                reason: "writing /x needs approval".to_owned(),
            },
            RV_FILE_ERROR_DENIED,
            "writing /x needs approval",
        ),
        (
            VfsError::Io {
                path: path(),
                kind: io::ErrorKind::PermissionDenied,
                raw_os_error: Some(13),
                message: "access denied".to_owned(),
            },
            RV_FILE_ERROR_IO,
            "permission denied: access denied",
        ),
        (
            VfsError::Conflict {
                path: path(),
                detail: "a write by another call".to_owned(),
            },
            RV_FILE_ERROR_OTHER,
            "a write by another call",
        ),
        (
            VfsError::InvalidPath {
                path: String::new(),
                reason: PathReason::Empty,
            },
            RV_FILE_ERROR_OTHER,
            "path is empty",
        ),
        (
            VfsError::InvalidPath {
                path: "a: b/../..".to_owned(),
                reason: PathReason::Traversal,
            },
            RV_FILE_ERROR_OTHER,
            "path contains a traversal segment",
        ),
        (
            VfsError::NotUtf8 {
                path: path(),
                valid_up_to: 3,
            },
            RV_FILE_ERROR_OTHER,
            "/x holds a name or contents that are not UTF-8",
        ),
        (
            VfsError::ScopeEnded { path: path() },
            RV_FILE_ERROR_OTHER,
            "the run or tool call that owned this access has ended, so /x can no longer be \
             touched through it",
        ),
        (
            VfsError::ReadOnly { path: path() },
            RV_FILE_ERROR_OTHER,
            "/x is served read-only and cannot change",
        ),
        (
            VfsError::Backend {
                message: "the backend is gone".to_owned(),
            },
            RV_FILE_ERROR_OTHER,
            "the backend is gone",
        ),
    ] {
        assert_eq!(
            describe(&error),
            (kind, expected_text.to_owned()),
            "{error:?}"
        );
    }
}

#[derive(Clone)]
enum OwnedReq {
    Stat(String),
    List(String),
    Read(String, u64, u64),
    Write(String, Vec<u8>),
    Append(String, Vec<u8>),
    Mkdir(String, u32),
    Remove(String, u32),
    Rename(String, String),
    Copy(String, String),
}

impl OwnedReq {
    fn from_req(req: FileReq<'_>) -> Self {
        match req {
            FileReq::Stat(p) => Self::Stat(p.to_owned()),
            FileReq::List(p) => Self::List(p.to_owned()),
            FileReq::Read(p, off, len) => Self::Read(p.to_owned(), off, len),
            FileReq::Write(p, b) => Self::Write(p.to_owned(), b.to_vec()),
            FileReq::Append(p, b) => Self::Append(p.to_owned(), b.to_vec()),
            FileReq::Mkdir(p, r) => Self::Mkdir(p.to_owned(), r),
            FileReq::Remove(p, r) => Self::Remove(p.to_owned(), r),
            FileReq::Rename(f, t) => Self::Rename(f.to_owned(), t.to_owned()),
            FileReq::Copy(f, t) => Self::Copy(f.to_owned(), t.to_owned()),
        }
    }

    fn as_req(&self) -> FileReq<'_> {
        match self {
            Self::Stat(p) => FileReq::Stat(p),
            Self::List(p) => FileReq::List(p),
            Self::Read(p, off, len) => FileReq::Read(p, *off, *len),
            Self::Write(p, b) => FileReq::Write(p, b),
            Self::Append(p, b) => FileReq::Append(p, b),
            Self::Mkdir(p, r) => FileReq::Mkdir(p, *r),
            Self::Remove(p, r) => FileReq::Remove(p, *r),
            Self::Rename(f, t) => FileReq::Rename(f, t),
            Self::Copy(f, t) => FileReq::Copy(f, t),
        }
    }
}

/// Runs a sequence of 1..N `FileReq` steps inside a single tool call on `call`,
/// returning the parsed answer lent to each subsequent step.
fn run_file_script(call: &TestCall, reqs: &[FileReq<'_>]) -> Vec<Result<FileReply, (u32, String)>> {
    let owned: Vec<OwnedReq> = reqs.iter().copied().map(OwnedReq::from_req).collect();
    let answers = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&answers);
    let entry = script_step(move |raw_call| {
        let step_idx = tool_call(raw_call).addr();
        set_tool_call(raw_call, ptr::without_provenance_mut(step_idx + 1));
        if step_idx > 0 {
            let prev = owned[step_idx - 1].as_req();
            let ans = file_answer(raw_call, prev).expect("step after request is lent an answer");
            captured.lock().expect("lock").push(ans);
        }
        if step_idx < owned.len() {
            let status = ask_file(raw_call, owned[step_idx].as_req());
            if status == RV_OK {
                RV_PENDING
            } else {
                ODD_STATUS
            }
        } else {
            finish(raw_call, RV_RESULT_TRUSTED, "done")
        }
    });
    let pack = made(entry);
    let out = block_on(pack.call(call.context(), json!({}))).expect("the scripted call succeeds");
    assert_eq!(out.text(), "done");
    drop(pack);
    let (_, _, cancels, well_formed) = scripted_counts();
    assert_eq!(cancels, 0);
    assert!(well_formed);
    let mut guard = answers.lock().expect("lock");
    std::mem::take(&mut *guard)
}

fn run_file_op(call: &TestCall, req: FileReq<'_>) -> Result<FileReply, (u32, String)> {
    run_file_script(call, &[req])
        .pop()
        .expect("one request produces one answer")
}

#[test]
fn reads_stats_and_listings_are_answered_over_call_files() {
    let call = seeded_call("tool", FILES);
    assert_eq!(
        run_file_op(&call, FileReq::Stat("/notes/a.md")),
        Ok(FileReply::Stat(RV_FILE_TYPE_FILE, 5))
    );
    assert!(matches!(
        run_file_op(&call, FileReq::Stat("/notes")),
        Ok(FileReply::Stat(RV_FILE_TYPE_DIRECTORY, _))
    ));
    assert_eq!(
        run_file_op(&call, FileReq::List("/notes")),
        Ok(FileReply::List(vec![
            ("a.md".to_owned(), RV_FILE_TYPE_FILE, 5),
            ("b.md".to_owned(), RV_FILE_TYPE_FILE, 0),
        ]))
    );
    assert_eq!(
        run_file_op(&call, FileReq::Read("/notes/a.md", 0, u64::MAX)),
        Ok(FileReply::Bytes(b"hello".to_vec()))
    );
    assert_eq!(
        run_file_op(&call, FileReq::Read("notes/a.md", 0, u64::MAX)),
        Ok(FileReply::Bytes(b"hello".to_vec())),
        "a path without a leading slash is taken from the root"
    );
    assert_eq!(
        run_file_op(&call, FileReq::Read("/notes/b.md", 0, u64::MAX)),
        Ok(FileReply::Bytes(Vec::new()))
    );
    assert_eq!(
        run_file_op(&call, FileReq::Read("/notes/a.md", 3, 100)),
        Ok(FileReply::Bytes(b"lo".to_vec()))
    );
    assert_eq!(
        run_file_op(&call, FileReq::Read("/notes/a.md", u64::MAX, u64::MAX)),
        Ok(FileReply::Bytes(Vec::new())),
        "the largest offset is past the end, not a failure"
    );

    let longest = format!("/{}", "a".repeat(4095));
    let longest_err = format!("not found: {longest}");
    for (req, kind, msg) in [
        (
            FileReq::Stat("/absent"),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /absent",
        ),
        (
            FileReq::List("/notes/a.md"),
            RV_FILE_ERROR_NOT_A_DIRECTORY,
            "not a directory: /notes/a.md",
        ),
        (
            FileReq::Read("/notes", 0, u64::MAX),
            RV_FILE_ERROR_IS_A_DIRECTORY,
            "is a directory: /notes",
        ),
        (FileReq::Stat(""), RV_FILE_ERROR_OTHER, "path is empty"),
        (
            FileReq::Stat(&longest),
            RV_FILE_ERROR_NOT_FOUND,
            &longest_err,
        ),
    ] {
        assert_eq!(
            run_file_op(&call, req),
            Err((kind, msg.to_owned())),
            "{req:?}"
        );
    }
}

#[test]
fn each_change_is_performed_on_the_files_of_the_call_and_refused_changes_leave_files_intact() {
    let call = seeded_call("tool", FILES);
    assert_eq!(
        run_file_op(&call, FileReq::Write("/out/new.md", b"one")),
        Ok(FileReply::Unit)
    );
    assert_eq!(text_at(&call, "/out/new.md"), Ok("one".to_owned()));
    assert_eq!(
        run_file_op(&call, FileReq::Append("/out/new.md", b" two")),
        Ok(FileReply::Unit)
    );
    assert_eq!(text_at(&call, "/out/new.md"), Ok("one two".to_owned()));
    assert_eq!(
        run_file_op(&call, FileReq::Append("/out/added.md", b"made")),
        Ok(FileReply::Unit)
    );
    assert_eq!(text_at(&call, "/out/added.md"), Ok("made".to_owned()));
    assert_eq!(
        run_file_op(&call, FileReq::Copy("/out/new.md", "/deep/er/copy.md")),
        Ok(FileReply::Unit)
    );
    assert_eq!(text_at(&call, "/deep/er/copy.md"), Ok("one two".to_owned()));
    assert_eq!(
        run_file_op(&call, FileReq::Rename("/out/new.md", "/moved/new.md")),
        Ok(FileReply::Unit)
    );
    assert_eq!(text_at(&call, "/moved/new.md"), Ok("one two".to_owned()));
    assert_eq!(
        text_at(&call, "/out/new.md"),
        Err(VfsError::NotFound {
            path: "/out/new.md".to_owned()
        })
    );
    assert_eq!(
        run_file_op(&call, FileReq::Mkdir("/made/in/depth", 1)),
        Ok(FileReply::Unit)
    );
    assert_eq!(
        run_file_op(&call, FileReq::Mkdir("/made/in/depth/more", 0)),
        Ok(FileReply::Unit)
    );
    assert_eq!(
        run_file_op(&call, FileReq::Remove("/made/in/depth/more", 0)),
        Ok(FileReply::Unit)
    );
    assert_eq!(
        run_file_op(&call, FileReq::Remove("/notes", 1)),
        Ok(FileReply::Unit)
    );
    assert_eq!(
        text_at(&call, "/notes/a.md"),
        Err(VfsError::NotFound {
            path: "/notes/a.md".to_owned()
        })
    );

    let call = seeded_call("tool", FILES);
    for (req, kind, msg) in [
        (
            FileReq::Mkdir("/notes", 0),
            RV_FILE_ERROR_ALREADY_EXISTS,
            "already exists: /notes",
        ),
        (
            FileReq::Mkdir("/notes", 1),
            RV_FILE_ERROR_ALREADY_EXISTS,
            "already exists: /notes",
        ),
        (
            FileReq::Mkdir("/notes/a.md", 1),
            RV_FILE_ERROR_ALREADY_EXISTS,
            "already exists: /notes/a.md",
        ),
        (
            FileReq::Mkdir("/no/such", 0),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /no/such",
        ),
        (
            FileReq::Remove("/absent", 0),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /absent",
        ),
        (
            FileReq::Remove("/absent", 1),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /absent",
        ),
        (
            FileReq::Remove("/notes", 0),
            RV_FILE_ERROR_NOT_EMPTY,
            "directory not empty: /notes",
        ),
        (
            FileReq::Write("/notes", b"/other"),
            RV_FILE_ERROR_IS_A_DIRECTORY,
            "is a directory: /notes",
        ),
        (
            FileReq::Rename("/absent", "/other"),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /absent",
        ),
        (
            FileReq::Copy("/absent", "/other"),
            RV_FILE_ERROR_NOT_FOUND,
            "not found: /absent",
        ),
    ] {
        assert_eq!(
            run_file_op(&call, req),
            Err((kind, msg.to_owned())),
            "{req:?}"
        );
    }
    assert_eq!(
        text_at(&call, "/notes/a.md"),
        Ok("hello".to_owned()),
        "a refused change left the files as they were"
    );
}

#[test]
fn a_call_asks_in_one_step_after_another_and_recovers_after_a_failed_step() {
    let call = seeded_call("tool", FILES);
    let answers = run_file_script(
        &call,
        &[
            FileReq::Read("/notes/a.md", 0, u64::MAX),
            FileReq::Stat("/notes/b.md"),
        ],
    );
    assert_eq!(
        answers,
        [
            Ok(FileReply::Bytes(b"hello".to_vec())),
            Ok(FileReply::Stat(RV_FILE_TYPE_FILE, 0)),
        ]
    );

    // 3-step chain: read succeeds -> read missing fails -> write recovery succeeds.
    let recovery = run_file_script(
        &call,
        &[
            FileReq::Read("/notes/a.md", 0, u64::MAX),
            FileReq::Read("/notes/missing.md", 0, u64::MAX),
            FileReq::Write("/notes/recovered.md", b"hello"),
        ],
    );
    assert_eq!(
        recovery,
        [
            Ok(FileReply::Bytes(b"hello".to_vec())),
            Err((
                RV_FILE_ERROR_NOT_FOUND,
                "not found: /notes/missing.md".to_owned()
            )),
            Ok(FileReply::Unit),
        ]
    );
    assert_eq!(
        text_at(&call, "/notes/recovered.md"),
        Ok("hello".to_owned())
    );
}

#[test]
fn file_misuses_in_tool_calls_and_other_verbs_fail_and_perform_no_operation() {
    type MisuseStep = fn(*mut RvCall) -> RvStatus;
    let cases: &[(&str, &str, MisuseStep)] = &[
        (
            "path over 4096 bytes",
            "the path is longer than 4096 bytes",
            |call| {
                let long = RvStr {
                    ptr: "x".as_ptr().cast(),
                    len: 4097,
                };
                // SAFETY: refused before reading bytes.
                unsafe { (step_args(call).file_stat)(ctx(call), long) }
            },
        ),
        (
            "wrong ctx",
            "a tool call function was handed a ctx other than the open RV_TOOL_CALL step's",
            |call| {
                // SAFETY: refused before reading `ctx`.
                unsafe { (step_args(call).file_stat)(ptr::null_mut(), rv_str("/notes/a.md")) }
            },
        ),
        (
            "write over 16 MiB",
            "the run of bytes is longer than 16777216 bytes",
            |call| {
                let long = RvBytes {
                    ptr: "x".as_ptr(),
                    len: 16_777_217,
                };
                // SAFETY: refused before reading bytes.
                unsafe { (step_args(call).file_write)(ctx(call), rv_str("/notes/a.md"), long) }
            },
        ),
        ("recursive of 2", "recursive is neither 0 nor 1", |call| {
            ask_file(call, FileReq::Remove("/notes", 2))
        }),
        (
            "second request in step discards first",
            "a step made a second file request",
            |call| {
                ask_file(call, FileReq::Write("/notes/a.md", b"other"));
                ask_file(call, FileReq::Stat("/notes/a.md"));
                RV_PENDING
            },
        ),
    ];

    for &(label, detail, step_fn) in cases {
        let pack = made(script_step(step_fn));
        let call = seeded_call("tool", FILES);
        let failure = block_on(pack.call(call.context(), json!({}))).expect_err(label);
        assert_eq!(failure.code, ErrorCode::ToolOther, "{label}");
        assert_eq!(
            failure.message,
            format!("the tool's Plugin misused the tool call: {detail}"),
            "{label}"
        );
        assert_eq!(
            text_at(&call, "/notes/a.md"),
            Ok("hello".to_owned()),
            "{label}: the request of a step that failed its call is not performed"
        );
    }

    // Calling a file function during RV_PACK_NEW fails the Pack instance.
    let entry = script_pack_new(|call| {
        // SAFETY: refused as wrong verb before reading path.
        unsafe { file_path::<false>(ctx(call), rv_str("/notes/a.md")) }
    });
    let failure = new_pack(entry).err().expect("the instance is not made");
    assert_eq!(
        failure.message,
        "the Plugin fake misused the Pack functions: a tool call function was called outside \
         RV_TOOL_CALL"
    );

    // Calling a file function through a stashed step `ctx` after the step ended answers misuse.
    let stashed_addr = Arc::new(Mutex::new(0_usize));
    let seen = Arc::clone(&stashed_addr);
    let pack = made(script_step(move |call| {
        *seen.lock().expect("lock") = ctx(call).addr();
        finish(call, RV_RESULT_TRUSTED, "done")
    }));
    let call = seeded_call("tool", FILES);
    block_on(pack.call(call.context(), json!({}))).expect("the call succeeds");
    let stashed = ptr::without_provenance_mut::<c_void>(*stashed_addr.lock().expect("lock"));
    // SAFETY: `file_path` checks the open session before reading `stashed`.
    let status = unsafe { file_path::<false>(stashed, rv_str("/notes/a.md")) };
    assert_eq!(status, RV_ERR_MISUSE);
}
