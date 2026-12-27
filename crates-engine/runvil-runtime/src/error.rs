//! The crate's error: the universal [`Error`] every Engine failure is, and
//! the constructors that build each failure the Engine raises itself.
//!
//! A run a failure ends reports the error itself in the result of
//! [`Step::Done`](crate::Step::Done), with a caller code reported as an
//! internal one. A failure that reaches an author's Lua renders as the
//! error table the Lua crate builds from the same code and facts. A
//! parse, a model round, a tool, a `{{ }}` substitution, and the Lua crate
//! fail with this type already; the Lua crate owns the constructors of the
//! failures it shares with the Engine, which this module re-exports.
//!
//! Each constructor gives its failure the text it has always had as the
//! message, and the code's default prose unless the failure has
//! model-facing text of its own. A cause's text joins the message through
//! [`Error::with_cause`].

use std::fmt::{Display, Write as _};

use runvil_engine_types::ids::TaskId;
use runvil_lua::{DiscoveryTool, OfferMode};
pub(crate) use runvil_lua::{
    make_internal_error, make_lua_runtime_error, make_task_canceled_error,
    make_task_consumed_error, make_task_not_found_error, make_task_not_owned_error,
};
use runvil_types::{Error, ErrorCode, ErrorFact, ToolId, make_failure_error, with_fact};

#[cfg(test)]
#[path = "error-tests.rs"]
mod tests;

/// Crate-internal result alias over [`Error`].
pub(crate) type Result<T> = std::result::Result<T, Error>;

/// No new event or effect can be assigned a distinct replay key.
pub(crate) fn make_stamp_limit_error() -> Error {
    with_fact(
        make_failure_error(
            ErrorCode::StampLimitExceeded,
            "a task reached its limit of 4294967295 event and effect stamps",
        ),
        ErrorFact::Limit,
        u32::MAX,
    )
}

/// A prompt that declares the `runvil:` major `version`, which this build
/// does not support, so it is refused rather than run under mismatched
/// rules. Major 0 is the only supported major.
pub(crate) fn make_unsupported_version_error(version: u32) -> Error {
    make_failure_error(
        ErrorCode::UnsupportedVersion,
        format!("unsupported runvil version: {version} (this build supports major 0)"),
    )
}

/// A `models.infer` or `models.loop` round that found no current model,
/// because the caller supplied none. `section` is the section whose round
/// had no binding.
pub(crate) fn make_model_required_error(section: &str) -> Error {
    with_fact(
        make_failure_error(
            ErrorCode::ModelRequired,
            format!("model binding required for section {section}"),
        ),
        ErrorFact::Section,
        section,
    )
}

/// A `call`, `execute`, `tasks.spawn`, or `tasks.fanout` arm that would
/// run deeper than `cap`. The dispatch's answer, so an author `pcall`
/// catches it, and a quota when it ends the run.
pub(crate) fn make_call_depth_exceeded_error(cap: usize) -> Error {
    with_fact(
        make_failure_error(
            ErrorCode::CallDepthExceeded,
            format!("recursion exceeded cap of {cap}"),
        ),
        ErrorFact::Limit,
        cap,
    )
}

/// An `execute` of the prompt `name`, which the calling chain's prompt
/// does not list: `file` is that prompt's name and `listed` the names its
/// `prompts:` key holds. The dispatch's answer, so an author `pcall`
/// catches it.
pub(crate) fn make_prompt_not_listed_error(name: &str, file: &str, listed: &[String]) -> Error {
    let mut message = format!("prompt `{name}` is not listed: `{file}` lists ");
    if let Some((first, rest)) = listed.split_first() {
        let _ = write!(&mut message, "`{first}`");
        for item in rest {
            let _ = write!(&mut message, ", `{item}`");
        }
    } else {
        message.push_str("no prompt");
    }
    message.push_str(" under `prompts:`");
    make_lua_runtime_error(message)
}

/// An `execute` of the prompt `name`, which the calling chain's prompt
/// `file` lists and the run does not hold. A parse links every prompt its
/// lists reach to the prompt it returns, so only a run built over another
/// prompt, such as one read from [`Prompt::linked`](runvil_prompt::Prompt::linked),
/// lacks one: the caller's mistake, reported as an internal failure.
#[track_caller]
pub(crate) fn make_prompt_not_held_error(name: &str, file: &str) -> Error {
    make_internal_error(format!(
        "the run holds no prompt `{name}`, which `{file}` lists: a run is built over the \
         prompt a parse returned, which holds every prompt it links"
    ))
}

fn make_tasks_fact_error(
    code: ErrorCode,
    tasks: &[impl Display],
    prefix: &str,
    suffix: &str,
) -> Error {
    // Budget for short child paths and their separators. Longer IDs grow as needed.
    let mut message =
        String::with_capacity(prefix.len() + suffix.len() + tasks.len() * "0.0, ".len());
    message.push_str(prefix);
    let mut ids = Vec::with_capacity(tasks.len());
    for task in tasks {
        if !ids.is_empty() {
            message.push_str(", ");
        }
        let id = task.to_string();
        message.push_str(&id);
        ids.push(serde_json::Value::String(id));
    }
    // This is the last write. Avoid doubling the buffer just for the suffix.
    message.reserve_exact(suffix.len());
    message.push_str(suffix);
    with_fact(
        make_failure_error(code, message),
        ErrorFact::Tasks,
        serde_json::Value::Array(ids),
    )
}

/// A chain that ended while the tasks it owned were still live, which it
/// names in spawn order. The `Tasks` fact holds their ids.
pub(crate) fn make_tasks_live_error(tasks: &[TaskId]) -> Error {
    make_tasks_fact_error(
        ErrorCode::TasksLive,
        tasks,
        "chain ended with tasks still live: ",
        "; wait on or cancel every task a chain spawns before it ends",
    )
}

/// A run that stalled: no chain can move, the main chain does not wait on
/// its inbox, the one wait a caller's message can end, and `waiting` names,
/// in id order, the tasks that wait on their inboxes, which only their
/// owners could have filled. The `Tasks` fact holds their ids. A stall with
/// no such task is the scheduler's own fault and ends the run with an
/// internal error instead.
pub(crate) fn make_stalled_error(waiting: &[&TaskId]) -> Error {
    make_tasks_fact_error(
        ErrorCode::Stalled,
        waiting,
        "the run stalled: no chain can move, and these tasks wait on their inboxes: ",
        "",
    )
}

/// A store failure with no operation to render: a store view the run's
/// scope refuses. The failure's code and facts, under one fixed text.
pub(crate) fn make_store_error(cause: &runvil_vfs::VfsError) -> Error {
    runvil_lua::make_store_failure_error(cause, format!("store operation failed: {cause}"))
}

/// A failure of the filesystem the caller gave the run, with no operation
/// to render: an access it refuses to acquire for the run, or to fork for
/// a task or a tool call. No store is involved. The failure's code and
/// facts, under one fixed text.
pub(crate) fn make_files_error(cause: &runvil_vfs::VfsError) -> Error {
    runvil_lua::make_store_failure_error(cause, format!("file access failed: {cause}"))
}

/// One store operation's failure: the store's code and facts, and the
/// model-facing message rendered with the operation's wording.
pub(crate) fn make_store_op_kind_error(is_glob: bool, cause: &runvil_vfs::VfsError) -> Error {
    runvil_lua::make_store_failure_error(
        cause,
        runvil_lua::store_error_message_for_glob(is_glob, cause),
    )
}

/// One store operation's failure, taking the full [`VfsOp`](runvil_vfs::VfsOp).
#[cfg(test)]
pub(crate) fn make_store_op_error(op: &runvil_vfs::VfsOp, cause: &runvil_vfs::VfsError) -> Error {
    make_store_op_kind_error(matches!(op, runvil_vfs::VfsOp::Glob { .. }), cause)
}

/// Two execution identities that claimed one store path: `detail` is the
/// claims model's whole diagnosis, naming the canonical path, both
/// identities, and both claim kinds. Fatal to the run on the spot and
/// never resumed into Lua, so no author `pcall` can catch it.
pub(crate) fn make_determinism_error(detail: &str) -> Error {
    make_failure_error(
        ErrorCode::Determinism,
        format!("store determinism violation: {detail}"),
    )
}

/// A failure with `code` whose text, `text`, is written for the model, so
/// it is both the message and the prose, about the tool name `name`.
fn make_refusal_error(code: ErrorCode, text: String, name: &str) -> Error {
    with_fact(Error::from_text(code, text), ErrorFact::Name, name)
}

/// A model-facing schema that did not build for the bound tool `alias`:
/// the `Name` fact is the alias, the `Reason` fact is the schema refusal's
/// own, and the message ends with the refusal's text. Constructed only by
/// the tool-scope preparation.
pub(crate) fn make_bind_schema_error(alias: &str, cause: &Error) -> Error {
    let mut error = with_fact(
        make_failure_error(
            ErrorCode::ToolSchemaInvalid,
            format!("model-facing schema build failure for tool alias {alias:?}"),
        ),
        ErrorFact::Name,
        alias,
    );
    if let Some(reason) = cause.facts.get(&ErrorFact::Reason) {
        error.facts.insert(ErrorFact::Reason, reason.clone());
    }
    error.with_cause(cause)
}

/// A section entry's frozen sets, or the render answer they are merged
/// from, that broke a rule of the merge that builds them, which fails the
/// entry's first loop round. `message` names what broke the rule and what
/// the rule requires.
pub(crate) fn make_tool_sets_error(message: String) -> Error {
    make_failure_error(ErrorCode::ToolSetsInvalid, message)
}

/// The tool `id` in `set`, as a broken merge rule's message names it, such
/// as `web/fetch of the web Pack in the Static Set`.
pub(crate) fn tool_in_set(id: &ToolId, set: OfferMode) -> String {
    format!("{id} of the {} Pack in the {set}", id.pack())
}

/// The model called `name`, outside both of the section entry's frozen
/// sets. The text names the Static Set's wire names, `static_aliases`, as
/// what they are; the offered-but-unscoped hint when `global_exists` says
/// the name is a catalog tool's wire name; and where a Dynamic Set tool is
/// reached from when `has_dynamic_set` says the section's Dynamic Set holds
/// a tool, which the caller reads from the frozen sets rather than from
/// `static_aliases`, since a catalog tool may take a discovery tool's wire
/// name while no Dynamic Set holds a tool.
///
/// This is the model tool loop's refusal alone: a script `tools.call`
/// resolves against the run's whole catalog and fails with
/// [`make_unbound_tool_error`] instead.
pub(crate) fn make_out_of_scope_tool_error(
    name: &str,
    global_exists: bool,
    static_aliases: &[&str],
    has_dynamic_set: bool,
) -> Error {
    let hint = if global_exists {
        " (a catalog tool that was not offered in this section)"
    } else {
        ""
    };
    // A section whose Dynamic Set holds nothing freezes no discovery tool,
    // so naming one would point the model at a tool it cannot call.
    let dynamic_set = if has_dynamic_set {
        format!(
            "; a Dynamic Set tool is reached through {} and {}",
            DiscoveryTool::Search.wire_name(),
            DiscoveryTool::Call.wire_name()
        )
    } else {
        String::new()
    };
    make_refusal_error(
        ErrorCode::OutOfScopeTool,
        format!(
            "tool {name:?} is not in this section's scope; aliases this section offers: \
             {static_aliases:?}{hint}{dynamic_set}"
        ),
        name,
    )
}

/// A `tools.call` that named `name`, which is no adhoc tool and no tool in
/// the run's catalog, whose tool ids, in id order, are `ids`.
///
/// Script-initiated dispatch resolves a canonical id against the run's
/// whole catalog, not the section's frozen sets - the sets shape what the
/// model is offered, and the author's own code is not the model - so this
/// means the name is no catalog tool's id at all; a wire name is the
/// model's, never a script's.
pub(crate) fn make_unbound_tool_error(name: &str, ids: &[&str]) -> Error {
    make_refusal_error(
        ErrorCode::UnboundTool,
        format!("tool {name:?} is not a tool in this run; catalog tools: {ids:?}"),
        name,
    )
}

/// A `tools.call` that named `name`, the catalog tool `id`, which only a
/// model may call: a Pack marks a tool model-only when a script has no
/// business making its calls.
pub(crate) fn make_model_only_tool_error(name: &str, id: &str) -> Error {
    make_refusal_error(
        ErrorCode::ModelOnlyTool,
        format!(
            "tool {name:?} ({id}) is model-only: only a model may call it, so a script cannot; \
             offer it with tools.offer and let the model call it"
        ),
        name,
    )
}

/// A script `tools.call` to an adhoc tool whose arguments failed schema
/// validation.
pub(crate) fn make_adhoc_invalid_arguments_error(alias: &str, detail: String) -> Error {
    with_fact(
        Error::new(
            ErrorCode::ToolInvalidArguments,
            format!("tool call failure: {detail}"),
            detail,
        ),
        ErrorFact::Name,
        alias,
    )
}

/// A `models.loop` call aborted because `alias` failed argument validation
/// past `limit` consecutive retries.
pub(crate) fn make_tool_invalid_arguments_exhausted_error(
    alias: &str,
    limit: usize,
    latest: &str,
) -> Error {
    let text = format!(
        "tool {alias:?} failed argument validation past the retry limit of {limit} \
         consecutive retries; latest error: {latest}"
    );
    with_fact(
        with_fact(
            Error::from_text(ErrorCode::ToolInvalidArguments, text),
            ErrorFact::Name,
            alias,
        ),
        ErrorFact::Limit,
        limit,
    )
}
