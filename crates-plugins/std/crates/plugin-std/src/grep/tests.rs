//! Unit tests for the `Grep` tool. This file holds the helpers the topic
//! files share: a tree of files held in memory, and the ways to drive
//! Grep, through its arguments and through lowered limits over any
//! [`Source`].

mod arguments;
mod filters;
mod paging;
mod patterns;
mod render;
mod search;
mod skips;
mod text;
mod window;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use runvil_plugin_sdk::testing::Files;
use runvil_plugin_sdk::{ToolError, ToolOutput};
use serde_json::Value;

use super::args;
use super::found::Limits;
use crate::fake::block_on;
use crate::source::Source;
use crate::spec::{self, Definition};

/// Drives a future to its output and counts how many times it returned
/// `Pending` on the way.
fn count_pendings<F: Future>(future: F) -> (F::Output, usize) {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    let mut pending = 0;
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return (output, pending);
        }
        pending += 1;
    }
}

/// A tree with one file at each of `files`, a path beside its text, and
/// every directory on the way to it.
fn seeded(files: &[(&str, &str)]) -> Files {
    files
        .iter()
        .fold(Files::new(), |tree, (path, text)| tree.file(path, text))
}

/// The `grep` definition the Pack builds the tool from.
fn definition() -> &'static Definition {
    spec::all()
        .iter()
        .find(|definition| definition.segment == "grep")
        .expect("the grep definition exists")
}

/// Calls Grep over `files` with `args` as the Pack does: the schema check
/// first, then the tool.
fn grep(files: &Files, args: &Value) -> Result<ToolOutput, ToolError> {
    let definition = definition();
    crate::check::check(&definition.wire_name, &definition.parameters, args)?;
    block_on(super::call(files, definition, args))
}

/// Calls Grep over `source` with `args`, under `limits`.
fn grep_over(source: &impl Source, args: &Value, limits: &Limits) -> Result<ToolOutput, ToolError> {
    let definition = definition();
    crate::check::check(&definition.wire_name, &definition.parameters, args)?;
    let request = args::parse(definition, args)?;
    block_on(super::search(source, "Grep", &request, limits))
}

/// The text of a successful search, which must be trusted output.
fn text_of(result: Result<ToolOutput, ToolError>) -> String {
    let output = result.expect("the search succeeds");
    assert!(output.is_trusted(), "{}", output.text());
    output.text().to_owned()
}

/// The message of a failed search.
fn failure_of(result: Result<ToolOutput, ToolError>) -> String {
    match result {
        Ok(output) => panic!("the search fails, but it answered {:?}", output.text()),
        Err(error) => error.to_string(),
    }
}
