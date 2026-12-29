//! `build-xtask` - automation for this repository.
//!
//! - `cargo xtask header` writes `runvil_plugin.h` from `runvil-plugin-sys`,
//!   and `--check` fails when the committed header differs from what it would
//!   write.
//! - `cargo xtask sync-tool-info` copies `tool.rs` from a sibling
//!   `gateway-client` checkout into `crates/runvil-plugin-sdk/src/tool_info.rs`,
//!   and `--check` fails when the two files differ.
//!
//! ## Invariants
//!
//! - The header's only source is `crates/runvil-plugin-sys/src/lib.rs`;
//!   `cargo test -p build-xtask` fails when the committed header is stale.
//! - When a sibling `gateway-client` checkout is present on disk,
//!   `cargo test -p build-xtask` fails if `tool_info.rs` drifts from
//!   `gateway-client/crates/gateway-types/src/tool.rs`.

mod header;
mod sync_tool_info;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2) else {
        eprintln!("error: cannot locate the workspace root from CARGO_MANIFEST_DIR");
        return ExitCode::FAILURE;
    };
    match args.get(1).map(String::as_str) {
        Some("header") => header::run(root, &args[2..]),
        Some("sync-tool-info") => sync_tool_info::run(root, &args[2..]),
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: cargo xtask <header|sync-tool-info> [--check]");
    ExitCode::from(2)
}
