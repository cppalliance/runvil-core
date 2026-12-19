//! Tests for the error value's kind vocabulary: its tags parse back, and a
//! rejected tag's error names every accepted one. Also the universal error a
//! store failure becomes: its code, its facts, and its texts; and the
//! message a table rendered from a universal error holds.

use std::num::NonZeroU32;

use runvil_engine_types::error::{Error, ErrorCode, ErrorFact, place};
use runvil_vfs::{PathReason, VfsError};
use serde_json::Value;

use super::{
    CONCAT_CHUNK_NAME, CONCAT_SOURCE, METATABLE_REGISTRY, error_table, install_metatable,
    make_store_error, store_error_value_fields,
};
use crate::error::{make_internal_error, make_lua_runtime_error};
use crate::tests::assert_engine_chunk_name;

#[path = "error_value-tests-raised.rs"]
mod raised;

#[path = "error_value-tests-universal.rs"]
mod universal;

#[test]
fn a_tables_message_puts_a_prompt_location_and_never_a_rust_one_before_the_prose() {
    let lua = mlua::Lua::new();
    let message = |error: &Error| -> String {
        error_table(&lua, error)
            .expect("the table builds")
            .raw_get("message")
            .expect("the message reads")
    };
    let unlocated = make_lua_runtime_error("boom");
    assert_eq!(message(&unlocated), unlocated.prose);
    let located = place(unlocated.clone(), "agents/a.md", NonZeroU32::new(7));
    assert_eq!(
        message(&located),
        format!("agents/a.md:7: {}", located.prose)
    );
    let fault = make_internal_error("a test invariant broke");
    assert!(fault.at.is_some(), "an internal failure is located in Rust");
    assert_eq!(
        message(&fault),
        fault.prose,
        "an internal failure's text shows no coordinates"
    );
}

#[test]
fn the_concat_chunk_name_is_that_of_an_engine_chunk() {
    assert_engine_chunk_name("CONCAT_CHUNK_NAME", CONCAT_CHUNK_NAME);
}

#[test]
fn the_concat_chunk_is_loaded_once() {
    let built = mlua::Lua::new();
    built.gc_stop();
    let before = built.used_memory();
    install_metatable(&built).expect("the metatable builds");
    let built_bytes = built.used_memory() - before;

    let lua = mlua::Lua::new();
    lua.gc_stop();
    let before = lua.used_memory();
    let metatable = lua.create_table().expect("a table is made");
    let tostring = lua
        .create_function(|_lua, table: mlua::Table| table.raw_get::<mlua::Value>("message"))
        .expect("a function is made");
    metatable
        .raw_set("__tostring", tostring)
        .expect("the field is set");
    let concat = lua
        .load(CONCAT_SOURCE)
        .set_name(CONCAT_CHUNK_NAME)
        .into_function()
        .and_then(|chunk| chunk.call::<mlua::Function>(()))
        .expect("the chunk loads");
    metatable
        .raw_set("__concat", concat)
        .expect("the field is set");
    lua.set_named_registry_value(METATABLE_REGISTRY, &metatable)
        .expect("the registry takes the metatable");
    assert_eq!(built_bytes, lua.used_memory() - before);
}

/// Every store failure beside the code named after its variant.
fn every_store_failure() -> Vec<(VfsError, ErrorCode)> {
    let path = || "a.md".to_owned();
    let text = || "why".to_owned();
    vec![
        (VfsError::NotFound { path: path() }, ErrorCode::NotFound),
        (
            VfsError::AlreadyExists { path: path() },
            ErrorCode::AlreadyExists,
        ),
        (
            VfsError::NotADirectory { path: path() },
            ErrorCode::NotADirectory,
        ),
        (
            VfsError::IsADirectory { path: path() },
            ErrorCode::IsADirectory,
        ),
        (
            VfsError::DirectoryNotEmpty { path: path() },
            ErrorCode::DirectoryNotEmpty,
        ),
        (
            VfsError::NotUtf8 {
                path: path(),
                valid_up_to: 3,
            },
            ErrorCode::NotUtf8,
        ),
        (
            VfsError::InvalidPath {
                path: path(),
                reason: PathReason::Traversal,
            },
            ErrorCode::InvalidPath,
        ),
        (
            VfsError::InvalidRange {
                path: path(),
                reason: "backwards",
            },
            ErrorCode::InvalidRange,
        ),
        (
            VfsError::Anchor {
                path: path(),
                anchor: text(),
                count: 2,
            },
            ErrorCode::Anchor,
        ),
        (
            VfsError::PermissionDenied {
                path: path(),
                reason: text(),
            },
            ErrorCode::PermissionDenied,
        ),
        (
            VfsError::ApprovalRequired {
                path: path(),
                reason: text(),
            },
            ErrorCode::ApprovalRequired,
        ),
        (VfsError::ScopeEnded { path: path() }, ErrorCode::ScopeEnded),
        (VfsError::ReadOnly { path: path() }, ErrorCode::ReadOnly),
        (
            VfsError::OutsideRoot {
                path: path(),
                detail: text(),
            },
            ErrorCode::OutsideRoot,
        ),
        (
            VfsError::RootProtected { path: path() },
            ErrorCode::RootProtected,
        ),
        (
            VfsError::CrossMount {
                path: path(),
                detail: text(),
            },
            ErrorCode::CrossMount,
        ),
        (
            VfsError::Io {
                path: path(),
                kind: std::io::ErrorKind::Other,
                raw_os_error: None,
                message: text(),
            },
            ErrorCode::Io,
        ),
        (
            VfsError::Unsupported {
                path: path(),
                detail: text(),
            },
            ErrorCode::Unsupported,
        ),
        (
            VfsError::Conflict {
                path: path(),
                detail: text(),
            },
            ErrorCode::Conflict,
        ),
        (VfsError::Backend { message: text() }, ErrorCode::Backend),
    ]
}

#[test]
fn a_store_failure_takes_the_code_named_after_its_variant() {
    for (error, code) in every_store_failure() {
        let converted = make_store_error(&error);
        assert_eq!(converted.code, code, "{error:?}");
        assert_eq!(converted.message, error.to_string(), "{error:?}");
        assert_eq!(converted.prose, code.prose(), "{error:?}");
        assert_eq!(converted.at, None, "{error:?}");
    }
}

#[test]
fn a_store_failure_keeps_the_lua_table_fields_as_facts() {
    let anchor = make_store_error(&VfsError::Anchor {
        path: "a.md".to_owned(),
        anchor: "x".to_owned(),
        count: 2,
    });
    assert_eq!(
        anchor.facts.get(&ErrorFact::Path),
        Some(&Value::from("a.md"))
    );
    assert_eq!(
        anchor.facts.get(&ErrorFact::Anchor),
        Some(&Value::from("x"))
    );
    assert_eq!(anchor.facts.get(&ErrorFact::Count), Some(&Value::from(2)));
    let invalid = make_store_error(&VfsError::InvalidPath {
        path: "../a".to_owned(),
        reason: PathReason::Traversal,
    });
    assert_eq!(
        invalid.facts.get(&ErrorFact::Rule),
        Some(&Value::from("traversal"))
    );
    let not_utf8 = make_store_error(&VfsError::NotUtf8 {
        path: "a.bin".to_owned(),
        valid_up_to: 3,
    });
    assert_eq!(
        not_utf8.facts.get(&ErrorFact::ValidUpTo),
        Some(&Value::from(3))
    );
    for error in [
        VfsError::Anchor {
            path: "a.md".to_owned(),
            anchor: "x".to_owned(),
            count: 2,
        },
        VfsError::Backend {
            message: "down".to_owned(),
        },
    ] {
        // Every Lua table field but `reason`, which the code names.
        let fields = store_error_value_fields(&error).len() - 1;
        assert_eq!(make_store_error(&error).facts.len(), fields, "{error:?}");
    }
}
