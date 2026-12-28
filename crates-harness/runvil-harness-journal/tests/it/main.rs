//! Integration tests for `runvil-harness-journal`.

#![expect(
    clippy::unwrap_used,
    reason = "a broken fixture fails its test where it breaks"
)]

mod debug;
mod resume;
mod support;
