//! `build-xtask` - workspace automation for the Runvil repository.
//!
//! ## Invariants
//!
//! - The live architecture test and `cargo xtask tidy` run the same report.
//! - `cargo xtask api` reads rustdoc JSON, so it runs only on the nightly
//!   pinned in `api/toolchain.rs`; its fixtures that build rustdoc JSON are
//!   `#[ignore]`d on stable.

mod api;
mod cargo_graph;
mod debug_spelling;
mod doc_hidden;
mod docs_claims;
mod engine_clippy;
mod engine_deps;
mod engine_guards;
mod facade_shape;
mod feature_check;
mod harness_bans;
mod install_service;
mod inventory;
mod lock_check;
mod manifest;
mod no_doctests;
mod plugin_isolation;
mod product;
mod test_support_leak;
mod tidy;
mod tool_info_sync;
mod unsafe_allowlist;
mod verify;

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2) else {
        eprintln!("error: cannot locate workspace root from CARGO_MANIFEST_DIR");
        return ExitCode::FAILURE;
    };
    match args.get(1).map(String::as_str) {
        Some("api") => api::run(root, &args[2..]),
        Some("feature-check") => feature_check::run(root, &args[2..]),
        Some("install-service") => install_service::run(root, &args[2..]),
        Some("lock-check") => lock_check::run(root, &args[2..]),
        Some("verify") => verify::run(root, &args[2..]),
        Some("tidy") => {
            let violations = tidy::all_violations(root);
            if violations.is_empty() {
                println!("tidy: no violations");
                ExitCode::SUCCESS
            } else {
                for violation in &violations {
                    eprintln!("tidy: {violation}");
                }
                ExitCode::FAILURE
            }
        }
        _ => usage(),
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: cargo xtask tidy | cargo xtask feature-check | cargo xtask lock-check | cargo xtask verify | cargo xtask install-service [options] | cargo +<pinned nightly> xtask api [--check | --bless]"
    );
    ExitCode::from(2)
}
