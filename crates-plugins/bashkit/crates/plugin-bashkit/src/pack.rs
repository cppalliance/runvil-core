//! The `bash` Pack: its [`INFO`], and [`BashPack`], one run's instance,
//! which lists the Pack's one tool and performs its calls.

use std::sync::Arc;

use runvil_plugin_sdk::{
    BoxFuture, Caller, Pack, PackInfo, ToolCall, ToolError, ToolErrorKind, ToolInfo, ToolOutput,
};
use tokio::runtime::Handle;

use crate::spec::Definition;

/// The Pack's name and description. Its name is `runvil/bash`, so its
/// Pack id is `bash`, and a prompt reaches its tool as `bash/shell`.
pub(crate) const INFO: PackInfo = PackInfo::new("runvil/bash")
    .description(include_str!(concat!(env!("OUT_DIR"), "/index.summary")))
    .help(include_str!(concat!(env!("OUT_DIR"), "/index.md")));

/// The tool's name within the Pack, the last segment of its Lua id.
pub(crate) const SHELL: &str = "shell";

/// One run's instance of the Pack. It holds only what every run shares:
/// the tool's definition and the handle of the Plugin's runtime. It holds
/// no shell, because each call builds its own, so no call leaves anything
/// here for another.
pub(crate) struct BashPack {
    definition: Arc<Definition>,
    /// The Plugin's runtime, which runs every shell's timers.
    timers: Handle,
}

impl BashPack {
    /// Makes one run's instance over `definition` and `timers`, the
    /// handle of the Plugin's runtime.
    pub(crate) fn new(definition: Arc<Definition>, timers: Handle) -> BashPack {
        BashPack { definition, timers }
    }
}

/// The catalog for both Plugin help and execution.
pub(crate) fn tools(definition: &Definition) -> Vec<ToolInfo> {
    vec![
        ToolInfo::new(
            SHELL,
            definition.description.clone(),
            definition.parameters.clone(),
        )
        .with_wire_name(definition.wire_name.clone())
        // A script may change the run's files. With the flag, the
        // Host runs the calls of the tool that one reply asks for one
        // after another, in the order the reply lists them.
        .with_changes_files(true),
    ]
}

impl Pack for BashPack {
    fn tools(&self) -> Vec<ToolInfo> {
        tools(&self.definition)
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            let caller = call.caller();
            let result = if call.tool() == SHELL {
                crate::shell::call(&self.timers, call).await
            } else {
                Err(ToolError::new(
                    ToolErrorKind::Other,
                    format!("bash has no tool named {}", call.tool()),
                ))
            };
            match result {
                // Review failures must reach both callers as errors.
                Err(error)
                    if caller == Caller::Model
                        && (call.tool() != SHELL
                            || matches!(
                                error.kind(),
                                ToolErrorKind::InvalidArguments | ToolErrorKind::Backend
                            )) =>
                {
                    Ok(ToolOutput::trusted(error.message().to_owned()))
                }
                other => other,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use runvil_plugin_sdk::{Caller, ToolErrorKind, ToolOutput};

    use crate::fixture::{PACK, loaded};

    #[test]
    fn the_plugin_inserts_the_one_pack_runvil_bash() {
        let loaded = loaded();
        let packs = loaded.packs();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].name, PACK);
        let summary = &packs[0].description;
        assert!(!summary.trim().is_empty());
        assert!(!summary.contains(['\r', '\n']));
    }

    #[test]
    fn an_instance_adds_the_one_tool_shell_under_its_wire_name() {
        let loaded = loaded();
        let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
        let names: Vec<(&str, Option<&str>)> = pack
            .tools()
            .iter()
            .map(|tool| (tool.name.as_str(), tool.wire_name.as_deref()))
            .collect();
        assert_eq!(names, [("shell", Some("Shell"))]);
    }

    #[test]
    fn the_tool_says_that_its_calls_change_files() {
        let loaded = loaded();
        let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
        assert!(pack.tools().iter().all(|tool| tool.changes_files));
    }

    #[test]
    fn each_run_gets_an_instance_of_its_own_with_the_same_tool() {
        let loaded = loaded();
        let first = loaded.new_pack(PACK).expect("the Pack instance is made");
        let second = loaded.new_pack(PACK).expect("the Pack instance is made");
        assert_eq!(first.tools(), second.tools());
    }

    #[test]
    fn a_failing_call_is_an_error_for_a_script_and_trusted_output_for_a_model() {
        let loaded = loaded();
        let pack = loaded.new_pack(PACK).expect("the Pack instance is made");
        let script_result = pack
            .start("shell", "{}")
            .with_caller(Caller::Script)
            .run()
            .expect("the call follows the contract");
        let error = script_result.expect_err("a script call receives a ToolError");
        assert_eq!(error.kind(), ToolErrorKind::InvalidArguments);

        let model_result = pack
            .start("shell", "{}")
            .with_caller(Caller::Model)
            .run()
            .expect("the call follows the contract");
        assert_eq!(
            model_result,
            Ok(ToolOutput::trusted(error.message().to_owned()))
        );
    }
}
