//! Defines the same command contract for help, prompt calls and model offers.

use std::fmt::Write;

use runvil_plugin_sdk::{ToolError, ToolErrorKind, ToolInfo};
use serde::Deserialize;
use serde_json::json;

use crate::shell::{Identity, Shell};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exec {
    pub(crate) cmd: String,
    pub(crate) workdir: Option<String>,
    shell: Option<String>,
    #[serde(default)]
    pub(crate) login: bool,
    #[serde(default)]
    pub(crate) tty: bool,
    pub(crate) yield_time_ms: Option<u64>,
    pub(crate) max_output_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) session_id: u64,
    #[serde(default)]
    pub(crate) chars: String,
    pub(crate) yield_time_ms: Option<u64>,
    pub(crate) max_output_tokens: Option<usize>,
}

impl Input {
    pub(crate) fn parse(text: &str) -> Result<Self, ToolError> {
        let input: Self =
            serde_json::from_str(text).map_err(|_| invalid("Invalid write_stdin arguments."))?;
        if input.chars.len() > 8192
            || input.chars.contains('\0')
            || input.max_output_tokens == Some(0)
        {
            return Err(invalid(
                "Use at most 8 KiB of input without NUL and a positive output budget.",
            ));
        }
        Ok(input)
    }
}

pub(crate) fn invalid(message: &str) -> ToolError {
    ToolError::new(ToolErrorKind::InvalidArguments, message)
}

impl Exec {
    pub(crate) fn parse(text: &str, shell: &Shell) -> Result<Self, ToolError> {
        let args: Self =
            serde_json::from_str(text).map_err(|_| invalid("Invalid exec_command arguments."))?;
        if args.cmd.trim().is_empty() || args.cmd.len() > 16_384 || args.cmd.contains('\0') {
            return Err(invalid(
                "Expected a nonempty command up to 16 KiB without NUL bytes.",
            ));
        }
        if args.shell.as_ref().is_some_and(|s| !shell.matches(s)) {
            return Err(invalid("Use the advertised shell or omit shell."));
        }
        if args.max_output_tokens == Some(0) {
            return Err(invalid("Expected a positive output budget."));
        }
        Ok(args)
    }
}

pub(crate) fn catalog(identity: Option<&Identity>) -> Vec<ToolInfo> {
    let mut description =
        String::from("Run a command in the isolated workspace with networking disabled.");
    if let Some(id) = identity {
        let _ = write!(description, " Shell: {} {}.", id.name, id.version);
        if id.name == "powershell" {
            description.push_str(
                " Use Windows PowerShell syntax. Check $LASTEXITCODE instead of && or ||.",
            );
        }
    }
    description.push_str(" Returns an exit code or a session ID for write_stdin.");
    let output = json!({
        "type":"object","required":["wall_time_seconds","output"],"additionalProperties":false,
        "properties":{
            "exit_code":{"type":"integer","description":"Exit status of a finished command."},
            "session_id":{"type":"integer","description":"Use with write_stdin while running."},
            "output":{"type":"string","description":"Command output, possibly truncated."},
            "original_token_count":{"type":"integer","description":"Approximate size before truncation."},
            "wall_time_seconds":{"type":"number","description":"Elapsed wait in seconds."}
        }
    });
    let exec = ToolInfo::new("exec", description, json!({
        "type":"object","required":["cmd"],"additionalProperties":false,
        "properties":{
            "cmd":{"type":"string","description":"Command for the advertised shell."},
            "workdir":{"type":"string","description":"Workspace-relative directory, default /."},
            "shell":{"type":"string","description":"Optional check against the advertised executable."},
            "login":{"type":"boolean","description":"Load shell startup profiles. Default false."},
            "tty":{"type":"boolean","description":"Allocate an interactive PTY. Default false uses pipes."},
            "yield_time_ms":{"type":"integer","minimum":0,"description":"Wait up to 10 seconds by default for a model call. Range 250 to 30000 ms."},
            "max_output_tokens":{"type":"integer","minimum":1,"description":"Approximate token budget, capped by capture limits."}
        }
    })).with_wire_name("exec_command").with_structured_output(true).with_changes_files(true)
    .with_output_schema(output.clone());
    let stdin = ToolInfo::new("write_stdin","Send input to a PTY or poll any live command. Returns recent output.",json!({
        "type":"object","required":["session_id"],"additionalProperties":false,
        "properties":{
            "session_id":{"type":"integer","description":"Session identifier returned by exec_command."},
            "chars":{"type":"string","description":"Input text. Omit or use empty text to poll."},
            "yield_time_ms":{"type":"integer","minimum":0,"description":"Wait 250 ms after writing or 5000 ms for a poll by default."},
            "max_output_tokens":{"type":"integer","minimum":1,"description":"Approximate output token budget."}
        }
    })).with_wire_name("write_stdin").with_structured_output(true).with_changes_files(true).with_output_schema(output);
    let shell = ToolInfo::new(
        "shell",
        "Report the selected shell name and version to Lua.",
        json!({"type":"object","properties":{},"additionalProperties":false}),
    )
    .with_structured_output(true);
    vec![exec, stdin, shell]
}
