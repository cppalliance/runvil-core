//! End-to-end integration test suite for the `runvil` CLI binary.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a broken fixture fails its test where it breaks"
)]

#[path = "../common/mod.rs"]
mod common;

mod archive_replay;
mod auth_and_credentials;
mod check_and_run;
mod journal_and_inspect;
mod mcp_and_service;
mod providers;
mod rag;
