//! Integration tests for `runvil-harness-journal`.

#![expect(
    clippy::unwrap_used,
    reason = "a broken fixture fails its test where it breaks"
)]

#[path = "../common/mod.rs"]
mod common;
mod debug;
mod fixture;
mod resume;
mod support;
