//! What the tests of several modules share: the Plugin loaded through the
//! SDK's fake Host, and a `Shell` call on one run's instance of the Pack.

use runvil_plugin_sdk::testing::{self, Call, Files, Loaded, PackRun};
use runvil_plugin_sdk::{Caller, ToolError, ToolOutput};
use serde_json::Value;

use crate::Bashkit;

/// The name the Plugin inserts its Pack under.
pub(crate) const PACK: &str = "runvil/bash";

/// The Plugin, loaded as the Harness loads it.
pub(crate) fn loaded() -> Loaded {
    testing::load::<Bashkit>().expect("the Plugin loads")
}

/// One run's instance of the Pack, over `files` as the files of its run.
pub(crate) fn over(loaded: &Loaded, files: Files) -> PackRun<'_> {
    loaded
        .new_pack(PACK)
        .expect("the Pack instance is made")
        .with_files(files)
}

/// Runs one `Shell` call with `args` on `pack` to its end, as the Harness
/// does.
pub(crate) fn shell(pack: &PackRun<'_>, args: &Value) -> Result<ToolOutput, ToolError> {
    pack.call("shell", &args.to_string())
        .expect("the call follows the contract")
}

/// Runs one `Shell` call with `args` on `pack` as `caller` to its end,
/// as the Harness does.
pub(crate) fn shell_as(
    pack: &PackRun<'_>,
    caller: Caller,
    args: &Value,
) -> Result<ToolOutput, ToolError> {
    pack.start("shell", &args.to_string())
        .with_caller(caller)
        .run()
        .expect("the call follows the contract")
}

/// Steps `call`, which a test started, to its end, as the Harness does:
/// it sends a step only when the call is due one. So it waits with
/// [`Call::wait`] before each step. That wait is over at once for a call
/// that was sent no step yet, and after a step that left a file request.
/// After any other step that ended pending, it lasts until the Plugin
/// wakes the call, so a call that parks and is never woken fails its
/// test here. Returns how many of the steps sent here ended pending, and
/// how the call ended.
pub(crate) fn stepped(call: &mut Call<'_>) -> (usize, Result<ToolOutput, ToolError>) {
    let mut pending = 0;
    loop {
        call.wait();
        match call.step().expect("the step follows the contract") {
            Some(result) => return (pending, result),
            None => pending += 1,
        }
    }
}

/// Steps `call`, which a test started, to its end, and returns the output
/// of the command it ran.
pub(crate) fn finish(call: &mut Call<'_>) -> ToolOutput {
    stepped(call).1.expect("the command finishes")
}

/// The text a finished `command` answers on `pack`.
pub(crate) fn run(pack: &PackRun<'_>, command: &str) -> String {
    let output =
        shell(pack, &serde_json::json!({ "command": command })).expect("the command finishes");
    assert!(output.is_trusted(), "a command's output is trusted");
    output.text().to_owned()
}

/// The text `Shell` answers for a command that exited with `code` after
/// writing `output`.
pub(crate) fn answer(code: i32, output: &str) -> String {
    format!("Exit code: {code}\n\nCommand output:\n\n```\n{output}```")
}
