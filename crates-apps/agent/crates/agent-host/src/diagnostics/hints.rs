//! Fix-hint and diagnostic code classification for CLI, MCP, and Runvil errors.

use runvil_types::{Error, ErrorCode, ErrorFact};
use serde_json::Value;

use crate::diagnostics::ExitKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Parse,
    Plugin,
    Runtime,
}

pub(super) fn classify_runvil(
    error: &Error,
    stage: Stage,
    offline: bool,
    prompt_display: &str,
) -> (ExitKind, String, String) {
    let reason = error.facts.get(&ErrorFact::Reason).and_then(Value::as_str);
    if let Some(reason_tag) = reason
        && let Some(special) = classify_special_reason(error, reason_tag, stage)
    {
        return special;
    }

    let missing_include = is_missing_include(error, stage);
    let exit = base_exit_kind(error, stage, offline);
    let code = base_code(error, stage, offline, missing_include);
    let fix = build_fix_hint(error, offline, prompt_display, missing_include);
    (exit, code, fix)
}

pub(super) fn is_missing_include(error: &Error, stage: Stage) -> bool {
    stage == Stage::Parse
        && error.code == ErrorCode::NotFound
        && error.at.is_some()
        && error.facts.contains_key(&ErrorFact::Name)
        && !error.facts.contains_key(&ErrorFact::Reason)
}

fn classify_special_reason(
    error: &Error,
    reason: &str,
    stage: Stage,
) -> Option<(ExitKind, String, String)> {
    let path = error
        .facts
        .get(&ErrorFact::Path)
        .and_then(Value::as_str)
        .unwrap_or("<path>");
    let name = error
        .facts
        .get(&ErrorFact::Name)
        .and_then(Value::as_str)
        .unwrap_or("");

    match reason {
        "prompt_file" => Some(classify_file_io(error.code, path, true)),
        "prompt_path" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.invalid_path"),
            String::from("Pass a local UTF-8 `.md` file path as `<PROMPT_FILE>`."),
        )),
        "help_scope" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.unknown_help_scope"),
            String::from(
                "List topics with `runvil doc` or `runvil_doc({})`. Try `quickstart`, `manual`, `jobs` or `replay`. Use `agent/replay` if a Pack owns the name.",
            ),
        )),
        "workspace" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.workspace_invalid"),
            String::from(
                "Check runvil.toml and file grants. Use `workspace` for a directory or `workspace_id` for an open snapshot, with a listed prompt name. See `workspaces`.",
            ),
        )),
        "include_dir" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.include_dir_invalid"),
            format!("Verify the directory {path} exists and is readable, or update `{name}`."),
        )),
        "input_file" => Some(classify_file_io(error.code, path, false)),
        "stdin" => Some(classify_stdin_io(error.code)),
        "invalid_json" => Some(classify_invalid_json(error, path)),
        "not_an_object" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.invalid_args"),
            String::from(
                "Wrap the input in a JSON object matching the prompt's `args:` schema, such as `{\"text\": \"...\"}`.",
            ),
        )),
        "workdir_invalid" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.workdir_invalid"),
            String::from(
                "Pass an existing directory path to `--workdir` or omit `--workdir` to use the isolated memory filesystem.",
            ),
        )),
        "cli_search_rps" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.usage"),
            String::from(
                "Pass a positive finite number of requests per second via `--search-rps` or `RUNVIL_SEARCH_RPS`.",
            ),
        )),
        "env_search_rps" => Some((
            ExitKind::UsageOrCheck,
            String::from("cli.invalid_env"),
            String::from(
                "Set `RUNVIL_SEARCH_RPS` to a positive finite number such as `1` or `0.5`, pass `--search-rps <RPS>` to override it, or unset `RUNVIL_SEARCH_RPS`.",
            ),
        )),
        _ => classify_host_or_provider_reason(error, reason, path, name, stage),
    }
}

fn classify_host_or_provider_reason(
    error: &Error,
    reason: &str,
    path: &str,
    name: &str,
    stage: Stage,
) -> Option<(ExitKind, String, String)> {
    match reason {
        "credential_store" => Some((
            ExitKind::Provider,
            String::from("auth.store_error"),
            String::from(
                "Run `runvil auth status` to inspect the credential store or disable keyring access.",
            ),
        )),
        "replay_policy" => Some((
            ExitKind::UsageOrCheck,
            String::from("journal.policy_conflict"),
            String::from("Check the recording, workspace permissions and workdir."),
        )),
        "journal_in_use" if error.code == ErrorCode::RecorderFailed => Some((
            ExitKind::Runtime,
            String::from("journal.in_use"),
            String::from(
                "Wait for the active `runvil` session using this journal to finish, or pass a separate `--journal <PATH>`.",
            ),
        )),
        "ambiguous_route" => Some((
            ExitKind::Provider,
            String::from("provider.config"),
            String::from("Give each deployment a distinct endpoint name or model ID."),
        )),
        "provider_auth" => Some((
            ExitKind::Provider,
            String::from("provider.auth_failed"),
            format!(
                "Run `runvil auth` to save a key or set `{name}` in the environment to call `{path}`."
            ),
        )),
        "provider_rejected_key" => Some((
            ExitKind::Provider,
            String::from("provider.auth_failed"),
            format!(
                "The upstream provider for `{path}` rejected `{name}` (HTTP 401/403). Run `runvil auth` (or `runvil auth set {name} --verify`) to replace the expired or invalid key."
            ),
        )),
        "provider_empty_key" => Some((
            ExitKind::Provider,
            String::from("provider.auth_failed"),
            format!("Set `{name}` to a non-empty API key or run `runvil auth set {name}`."),
        )),
        "provider_config" => Some((
            ExitKind::Provider,
            String::from("provider.config"),
            String::from(
                "Choose an ID with `runvil models` or `runvil_models({})`. Supply `--model <endpoint>/<model>` (`model` over MCP) or bind a role. For model-free prompts use `--offline` or `offline: true`.",
            ),
        )),
        "brave_auth" => Some((
            ExitKind::Provider,
            String::from("provider.auth_failed"),
            String::from(
                "Pass a non-empty Brave Search API key after `--brave-key`, set `BRAVE_API_KEY`, or run `runvil auth set brave`.",
            ),
        )),
        "brave_base_url" => Some((
            ExitKind::Provider,
            String::from("provider.config"),
            format!(
                "Set `BRAVE_SEARCH_BASE_URL` to a valid http(s) URL such as `{name}`, or unset `BRAVE_SEARCH_BASE_URL`."
            ),
        )),
        _ => classify_io_or_stage_reason(error, reason, path, name, stage),
    }
}

fn classify_io_or_stage_reason(
    error: &Error,
    reason: &str,
    path: &str,
    name: &str,
    stage: Stage,
) -> Option<(ExitKind, String, String)> {
    match reason {
        "plugin_resources" => Some((
            ExitKind::Plugin,
            String::from("plugin.resources_failed"),
            String::from("Check web search configuration and plugin resource bindings."),
        )),
        "directory" if error.code == ErrorCode::PluginLoadFailed => {
            let fix = match name {
                "cli_dir" => {
                    String::from("Verify the `--plugins-dir <DIR>` path exists and is readable.")
                }
                "user_dir" => String::from(
                    "Fix permissions on `~/.runvil/plugins` or pass `--no-user-plugins` to skip it.",
                ),
                "system_dir" => String::from(
                    "Fix permissions on the system Runvil plugins directory or pass `--no-system-plugins` to skip it.",
                ),
                _ => format!("Verify directory {path} exists and is readable."),
            };
            Some((ExitKind::Plugin, String::from("plugin.load_failed"), fix))
        }
        "host_init" => Some((
            ExitKind::Runtime,
            String::from("host.init_failed"),
            String::from(
                "Check the Plugins selected at startup and validate the prompt with `runvil_check` or `runvil FILE --check`.",
            ),
        )),
        "host_parse" => Some((
            ExitKind::Runtime,
            String::from("host.parse_failed"),
            String::from("Re-run with `--check` to inspect prompt parse diagnostics."),
        )),
        "journal_dir" => Some((
            ExitKind::Runtime,
            String::from("journal.io_error"),
            format!("Verify write permissions for journal directory {path}."),
        )),
        "journal_bind" => Some((
            ExitKind::Runtime,
            String::from("journal.bind_failed"),
            String::from("Retry the command with a fresh journal session."),
        )),
        "trace_dir" => Some((
            ExitKind::Runtime,
            String::from("trace.io_error"),
            format!(
                "Verify write permissions for trace directory {path} or pass `--trace -` to stream to stderr."
            ),
        )),
        "trace_open" => Some((
            ExitKind::Runtime,
            String::from("trace.io_error"),
            format!(
                "Verify the `--trace` path {path} is writable or pass `--trace -` to stream to stderr."
            ),
        )),
        "trace_write" => Some((
            ExitKind::Runtime,
            String::from("trace.io_error"),
            String::from(
                "Verify available disk space and permissions for the `--trace` destination.",
            ),
        )),
        "output_dir" | "output_temp" | "output_write" | "output_rename" => {
            let fix = match reason {
                "output_dir" => format!("Verify write permissions for output directory {path}."),
                "output_temp" => format!("Verify write permissions and free space in {path}."),
                "output_rename" => format!(
                    "Verify {path} is not a directory and its parent directory is writable."
                ),
                _ => format!("Verify disk space and write permissions for {path}."),
            };
            Some((ExitKind::Runtime, String::from("output.io_error"), fix))
        }
        _ if stage == Stage::Parse && error.code == ErrorCode::ArgsInvalid => {
            let inline =
                error.facts.get(&ErrorFact::Rule).and_then(Value::as_str) == Some("inline_text");
            let fix = if inline {
                String::from(
                    "This prompt's `args:` schema does not match a single plain string; pass a JSON object via `--input '{...}'` or `--input-file <PATH>`.",
                )
            } else {
                String::from(
                    "Update the JSON arguments to match the prompt's `args:` schema (`--input '{...}'` or `--input-file <PATH>`).",
                )
            };
            Some((
                ExitKind::UsageOrCheck,
                String::from("cli.invalid_args"),
                fix,
            ))
        }
        _ => None,
    }
}

fn classify_file_io(code: ErrorCode, path: &str, is_prompt: bool) -> (ExitKind, String, String) {
    let (diag_code, fix) = match (code, is_prompt) {
        (ErrorCode::NotFound, true) => (
            "cli.file_not_found",
            format!("Verify the prompt file path {path} exists and retry."),
        ),
        (ErrorCode::NotFound, false) => (
            "cli.file_not_found",
            format!(
                "Verify the `--input-file` path {path} exists, or pass `--input-file -` to read JSON from stdin."
            ),
        ),
        (ErrorCode::NotUtf8, true) => (
            "cli.invalid_utf8",
            format!("Save prompt file {path} as valid UTF-8 text."),
        ),
        (ErrorCode::NotUtf8, false) => (
            "cli.invalid_utf8",
            format!("Convert {path} to valid UTF-8 encoded JSON."),
        ),
        (_, true) => (
            "cli.io_error",
            format!("Verify read permissions on prompt file {path}."),
        ),
        (_, false) => (
            "cli.io_error",
            format!("Verify read permissions on input file {path}."),
        ),
    };
    (ExitKind::UsageOrCheck, String::from(diag_code), fix)
}

fn classify_stdin_io(code: ErrorCode) -> (ExitKind, String, String) {
    if code == ErrorCode::NotUtf8 {
        (
            ExitKind::UsageOrCheck,
            String::from("cli.invalid_utf8"),
            String::from("Encode the JSON piped to `--input-file -` as valid UTF-8."),
        )
    } else {
        (
            ExitKind::UsageOrCheck,
            String::from("cli.io_error"),
            String::from("Pipe UTF-8 JSON to stdin when using `--input-file -`."),
        )
    }
}

fn classify_invalid_json(error: &Error, path: &str) -> (ExitKind, String, String) {
    let (line, col) = error
        .at
        .as_ref()
        .map_or((1, 1), |loc| (loc.start_line.get(), loc.start_column.get()));
    (
        ExitKind::UsageOrCheck,
        String::from("cli.invalid_json"),
        format!("Fix the JSON syntax error in {path} at line {line}, column {col} and re-run."),
    )
}

fn base_exit_kind(error: &Error, stage: Stage, offline: bool) -> ExitKind {
    match error.code {
        ErrorCode::PluginLoadFailed => ExitKind::Plugin,
        ErrorCode::Canceled => ExitKind::Canceled,
        ErrorCode::FrontmatterInvalid
        | ErrorCode::StructureInvalid
        | ErrorCode::FenceInvalid
        | ErrorCode::UnsupportedVersion
        | ErrorCode::LuaCompile
        | ErrorCode::ArgsInvalid => ExitKind::UsageOrCheck,
        ErrorCode::RequirementsUnmet | ErrorCode::NotFound | ErrorCode::NotUtf8 | ErrorCode::Io
            if stage == Stage::Parse =>
        {
            ExitKind::UsageOrCheck
        }
        ErrorCode::Unavailable | ErrorCode::Transport if !offline => ExitKind::Provider,
        _ if stage == Stage::Plugin => ExitKind::Plugin,
        _ => ExitKind::Runtime,
    }
}

fn base_code(error: &Error, stage: Stage, offline: bool, missing_include: bool) -> String {
    if missing_include {
        return String::from("prompt.missing_include");
    }
    match error.code {
        ErrorCode::FrontmatterInvalid => String::from("prompt.frontmatter_invalid"),
        ErrorCode::StructureInvalid => String::from("prompt.structure_invalid"),
        ErrorCode::FenceInvalid => String::from("prompt.fence_invalid"),
        ErrorCode::UnsupportedVersion => String::from("prompt.unsupported_version"),
        ErrorCode::LuaCompile => String::from("lua.compile"),
        ErrorCode::LuaRuntime => String::from("lua.runtime"),
        ErrorCode::ArgsInvalid => String::from("prompt.args_invalid"),
        ErrorCode::PluginLoadFailed => String::from("plugin.load_failed"),
        ErrorCode::Canceled => String::from("run.canceled"),
        ErrorCode::RequirementsUnmet if stage == Stage::Parse => {
            String::from("prompt.requirements_unmet")
        }
        ErrorCode::Unavailable if !offline => String::from("provider.unavailable"),
        ErrorCode::Transport if !offline => String::from("provider.transport"),
        other => String::from(other.tag()),
    }
}

fn build_fix_hint(error: &Error, offline: bool, prompt_cmd: &str, missing_include: bool) -> String {
    // The Engine's missing-version error names the prompt but has no source
    // span. Heading errors point at the offending heading.
    if error.code == ErrorCode::StructureInvalid
        && error.at.is_none()
        && let Some(name) = error.facts.get(&ErrorFact::Name).and_then(Value::as_str)
    {
        return format!("Add `runvil: 0` to the YAML front matter of the prompt named {name:?}.");
    }
    if missing_include {
        let missing = error
            .facts
            .get(&ErrorFact::Name)
            .and_then(Value::as_str)
            .unwrap_or("<prompt.md>");
        return format!(
            "Create {missing:?} in one of the searched directories, fix the filename in `prompts:`, or pass `--include-dir <DIR>` / `--prompts-dir <DIR>` pointing to its folder."
        );
    }

    match error.code {
        ErrorCode::FrontmatterInvalid => format!(
            "Ensure the file declares valid YAML front matter in an opening `---` header, a trailing column-0 ```yaml fence, or both, declares required `name` and `description` keys, and uses only supported front-matter keys (`name`, `title`, `description`, `runvil`, `max_tool_iterations`, `uses`, `args`, `models`, `prompts`, `annotations`), then re-run `runvil {prompt_cmd} --check`."
        ),
        ErrorCode::StructureInvalid => format!(
            "Fix the markdown heading hierarchy so every section has a non-empty name unique among its siblings, no heading is shallower than the first heading, and child headings step down by one level at a time, then re-run `runvil {prompt_cmd} --check`."
        ),
        ErrorCode::FenceInvalid => format!(
            "Open each Lua block with three backticks immediately followed by lowercase lua. Close it with three backticks. Use no indentation or other text on either line. Re-run `runvil {prompt_cmd} --check`."
        ),
        ErrorCode::UnsupportedVersion => {
            String::from("Set `runvil: 0` in the prompt front matter to match this Engine build.")
        }
        ErrorCode::LuaCompile => {
            let line_hint = error
                .at
                .as_ref()
                .map_or_else(String::new, |at| format!(" around line {}", at.start_line));
            format!(
                "Check the Lua code{line_hint} for an unclosed string, missing `end`, or invalid syntax, then re-run `runvil {prompt_cmd} --check`."
            )
        }
        ErrorCode::LuaRuntime => String::from(
            "Check the Lua code at the reported location. Inspect the recording before repeating writes. For an edit, supply the replacement `prompt` and a cutoff before the changed section. See `replay`.",
        ),
        ErrorCode::Substitution => substitution_fix_hint(error),
        _ => build_runtime_fix_hint(error, offline),
    }
}

fn substitution_fix_hint(error: &Error) -> String {
    match error.facts.get(&ErrorFact::Reason).and_then(Value::as_str) {
        Some("null_value") => String::from(
            "Supply a non-null value, or set a fallback in `var` before the first read of `prose` and use it in the placeholder.",
        ),
        Some("missing_key") => String::from(
            "Check the placeholder path or supply the missing field before the first read of `prose`.",
        ),
        _ => String::from(
            "Fix the `{{ ... }}` placeholder syntax in the section prose or initialize the variable it reads before the prose block runs.",
        ),
    }
}

fn build_runtime_fix_hint(error: &Error, offline: bool) -> String {
    match error.code {
        ErrorCode::RequirementsUnmet => {
            let reason = error.facts.get(&ErrorFact::Reason).and_then(Value::as_str);
            if reason == Some("model_requirements") {
                String::from(
                    r#"Check the role's shape, bounds and context window with `runvil describe`. For a list use --role '<role>=["<slug>"]' even for one model, or repeat --role <role>=... for several. In workspace [models] use an array."#,
                )
            } else if reason == Some("model_absent") {
                String::from(
                    "Use `runvil models` to find an available model and pass `--model <endpoint>/<model>` or bind the required role with `--role`.",
                )
            } else if reason == Some("packs_unavailable") {
                String::from(
                    "Check `plugins.enable` in the workspace and the application Plugin list. Install missing Plugins at startup with `--plugins-dir <DIR>` or `--plugin <PATH>`, or remove unused entries from `uses:`.",
                )
            } else if reason == Some("user_required") {
                String::from(
                    "Run with an interactive user or remove `user` from `uses:` and check `tools.packs.get('user')` before waiting for input.",
                )
            } else {
                String::from("Check the reported requirements against the current run settings.")
            }
        }
        ErrorCode::ArgsInvalid => String::from(
            "Pass a JSON object matching the prompt's `args:` schema via `--input '{...}'` or `--input-file <PATH>`.",
        ),
        ErrorCode::PluginLoadFailed => plugin_load_fix_hint(error),
        ErrorCode::ModelRequired if offline => String::from(
            "This prompt invokes a model. Replace `--offline` with `--model <endpoint>/<model>`.",
        ),
        ErrorCode::ModelRequired => String::from(
            "Select a model with `--model <endpoint>/<model>` or save a binding with `runvil models default <endpoint>/<model>`.",
        ),
        ErrorCode::Unavailable => String::from(
            "Verify the configured endpoint and credentials with `runvil auth test <provider>`, or pass `--offline` for model-free prompts.",
        ),
        ErrorCode::Transport => String::from(
            "Check the provider's base URL and network connectivity. Inspect prior work before sending another request.",
        ),
        ErrorCode::RateLimited | ErrorCode::Overloaded | ErrorCode::ServerError => String::from(
            "Check the recording and earlier writes first. Wait for the service to recover or select another model for new calls.",
        ),
        ErrorCode::Timeout => String::from(
            "Check the recording and any side effects. For a pending daemon job use `runvil_get_job` or `runvil daemon get-job`. See `jobs` for wait and execution limits.",
        ),
        ErrorCode::ContextOverflow | ErrorCode::ContextExhausted => String::from(
            "Reduce the prompt or input size, or select a model with a larger context window using `--model <NAME>`.",
        ),
        ErrorCode::ToolInvalidArguments => String::from(
            "Check the tool's parameter schema and fix the argument table passed to `tools.call`.",
        ),
        ErrorCode::UnboundTool => String::from(
            "Verify the tool ID (`pack/tool`) and ensure its plugin is in `--plugins-dir <DIR>`, `~/.runvil/plugins`, the system Runvil plugins directory, or `--plugin <PATH>`.",
        ),
        ErrorCode::OutOfScopeTool => String::from(
            "Offer the tool in the section with `tools.offer` before the model attempts to call it.",
        ),
        ErrorCode::ModelOnlyTool => String::from(
            "Offer this tool to the model with `tools.offer` instead of calling it directly from Lua via `tools.call`.",
        ),
        ErrorCode::ToolLoopExhausted => String::from(
            "Raise `max_tool_iterations` in the prompt front matter or simplify the section's tool loop.",
        ),
        ErrorCode::EmptyReply => {
            let reason = error
                .facts
                .get(&ErrorFact::FinishReason)
                .and_then(Value::as_str);
            if reason == Some("length") && error.message.contains("reasoning") {
                String::from(
                    "The reply hit `max_tokens` during reasoning. Raise `max_tokens`, lower the reasoning effort or budget, or disable thinking for this call.",
                )
            } else {
                String::from(ErrorCode::EmptyReply.prose())
            }
        }
        ErrorCode::Canceled => String::from(
            "Inspect the `--trace` log for partial progress, and increase `--timeout <SECONDS>` if the run timed out.",
        ),
        other => String::from(other.prose()),
    }
}

fn plugin_load_fix_hint(error: &Error) -> String {
    match error.facts.get(&ErrorFact::Reason).and_then(Value::as_str) {
        Some("directory") => String::from(
            "Verify the plugin directory exists and is readable, or disable optional directories with `--no-user-plugins` / `--no-system-plugins`.",
        ),
        Some("open") => String::from(
            "Verify the plugin file exists, is a valid shared library for this platform, and its dynamic dependencies are available (or disable user/system scanning with `--no-user-plugins` / `--no-system-plugins`).",
        ),
        Some("missing_entry") => String::from(
            "Ensure every shared library in the searched plugin directories (or `--plugin <PATH>`) exports `runvil_plugin`, and remove unrelated shared libraries from those directories.",
        ),
        Some("duplicate" | "pack") => String::from(
            "Remove duplicate plugins or conflicting Pack providers across the searched plugin directories or `--plugin` arguments.",
        ),
        _ => String::from(
            "Verify the plugin path and confirm the plugin was built against the matching `runvil-plugin-api` ABI commit.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_offer_the_matching_remedy_only() {
        for (reason, expected) in [
            ("packs_unavailable", "plugins.enable"),
            ("user_required", "interactive user"),
            ("model_absent", "runvil models"),
            ("model_requirements", "context window"),
            ("other", "reported requirements"),
        ] {
            let mut error = Error::specific(ErrorCode::RequirementsUnmet, "refused");
            error.facts.insert(ErrorFact::Reason, reason.into());
            let (_, _, fix) = classify_runvil(&error, Stage::Runtime, false, "test.md");
            assert!(fix.contains(expected), "{reason}: {fix}");
            assert_eq!(
                fix.contains("plugins.enable"),
                reason == "packs_unavailable"
            );
        }
    }

    #[test]
    fn empty_reply_length_during_reasoning_suggests_token_and_effort_controls() {
        let error = Error::empty_reply_for(true, Some("length"));
        let (_, _, fix) = classify_runvil(&error, Stage::Runtime, false, "test.md");
        assert!(fix.contains("max_tokens"), "{fix}");
        assert!(fix.contains("reasoning"), "{fix}");

        let plain = Error::empty_reply_for(false, Some("stop"));
        let (_, _, plain_fix) = classify_runvil(&plain, Stage::Runtime, false, "test.md");
        assert_eq!(plain_fix, ErrorCode::EmptyReply.prose());
    }

    #[test]
    fn journal_in_use_reason_maps_only_recorder_failures() {
        let mut contended = Error::specific(ErrorCode::RecorderFailed, "busy");
        contended
            .facts
            .insert(ErrorFact::Reason, "journal_in_use".into());
        let (exit, code, fix) = classify_runvil(&contended, Stage::Runtime, false, "test.md");
        assert_eq!(exit, ExitKind::Runtime);
        assert_eq!(code, "journal.in_use");
        assert!(fix.contains("active `runvil` session"), "{fix}");

        let changed = Error::specific(ErrorCode::RecorderFailed, "changed after selection");
        let (_, changed_code, _) = classify_runvil(&changed, Stage::Runtime, false, "test.md");
        assert_eq!(changed_code, "recorder_failed");

        let mut non_recorder = Error::specific(ErrorCode::LuaRuntime, "spoofed");
        non_recorder
            .facts
            .insert(ErrorFact::Reason, "journal_in_use".into());
        let (_, lua_code, _) = classify_runvil(&non_recorder, Stage::Runtime, false, "test.md");
        assert_eq!(lua_code, "lua.runtime");
    }
}
