//! Turns a bound tool call's finished answer into a [`ToolDispatch`] while
//! applying trust tracking, structured JSON parsing, lifecycle events, and
//! `ToolResult` reporting in one place.
//!
//! Reach for this module inside the executor once the Harness has finished a
//! bound tool call and returned a `Result<`[`ToolOutput`]`, `[`runvil_types::Error`]`>`.
//! Nothing here executes a tool or mutates scheduler state: the executor emits
//! the call as an effect, the Harness performs it, and one of these synchronous
//! functions processes the answer when it lands.
//!
//! Choose [`prepare_dispatch`] for script-initiated `tools.call` answers: it
//! emits `ToolResult` with an empty `tool_call_id`, parses JSON for
//! [`ToolOutputKind::Structured`] bindings, flags untrusted tool-listing
//! outputs, and returns errors to the caller. Choose [`prepare_model_dispatch`]
//! for model-issued calls: it emits `ToolResult` under the model's `call_id`,
//! skips structured JSON parsing and listing tracking, and turns tool-kind
//! errors into untrusted failure text so the model round can continue.
//!
//! To bind tools, inspect schemas, or freeze section tool sets, use
//! [`ToolBinding`], [`crate::ToolSet`], and [`crate::RenderedTools`]. To
//! issue or schedule tool calls, use the runtime executor instead.
//!
//! Guard-nonce envelope wrapping is currently disabled, so [`GuardNonce::wrap`]
//! and [`GuardNonce::wrap_owned`] return text unchanged. Trust is still carried
//! separately through [`ToolOutputTrust`] and recorded as `trusted` on every
//! emitted `ToolResult` event.

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::untrusted::GuardNonce;
use runvil_types::{ToolOutput, ToolOutputTrust};

use crate::bindings::{ToolBinding, ToolOutputKind};
use crate::error::{Result, tool};
use crate::error_value::{ErrorKind, error_kind};
use crate::protocol::{ModelCall, ToolCallOutcome};

/// Report metadata carried for a script-initiated tool call's `ToolResult`
/// event.
///
/// Pass an instance to [`prepare_dispatch`] when processing a script's
/// `tools.call` answer. It omits `tool_call_id` (since only model-issued calls
/// have one, [`prepare_dispatch`] reports an empty string), and
/// `Event::ToolResult` omits chain and depth and carries only the task
/// provenance (`task` and `seq`) that [`Emitter`] stamps onto every event.
#[derive(Debug, Clone, Copy)]
pub struct ScriptReport {
    /// Turn number recorded on the `ToolResult` event.
    ///
    /// Use the task's model-turn counter at dispatch for a script-initiated
    /// call, or the requesting chat round's turn when reusing this type to
    /// track a model-issued call record.
    pub turn: u32,
}

/// The resolved outcome of one dispatched bound tool call, pairing its final
/// text with its trust marking, optional parsed JSON, and listing flag.
///
/// Both [`prepare_dispatch`] and [`prepare_model_dispatch`] return this type
/// after emitting the call's lifecycle event and (except on unrecovered errors)
/// its `ToolResult` event.
///
/// What to do with it next depends on which function produced it:
///
/// - After [`prepare_dispatch`], read [`Self::listing`] if you track whether
///   untrusted tool descriptions entered the script, then consume the value
///   with [`Self::into_outcome`] to resume plain text or decoded JSON into Lua
///   (or [`Self::into_content`] if you only need the raw text).
/// - After [`prepare_model_dispatch`], consume the value with
///   [`Self::into_content`] to build the model-facing reply. Track whether the
///   original `call_result` was `Err` separately, because a tool failure
///   returns `Ok(ToolDispatch)` with untrusted failure prose and cannot be
///   distinguished from a successful untrusted output here.
///
/// Because guard-nonce wrapping is currently disabled, the returned text
/// contains no trust marker; rely on the emitted `ToolResult` event's
/// `trusted` flag or track [`ToolOutputTrust`] separately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDispatch {
    content: String,
    structured: Option<serde_json::Value>,
    trust: ToolOutputTrust,
    listing: bool,
}

impl ToolDispatch {
    /// The final content passed to the caller.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn content(&self) -> &str {
        &self.content
    }

    /// The content's trust marking: [`ToolOutputTrust::Trusted`] for trusted
    /// output, [`ToolOutputTrust::Untrusted`] for external output.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn trust(&self) -> ToolOutputTrust {
        self.trust
    }

    /// Returns `true` when a script-initiated call read untrusted output from a
    /// tool that describes tools.
    ///
    /// This flag is set only by [`prepare_dispatch`] when
    /// [`ToolBinding::describes_tools`] is `true` and the tool answered with
    /// [`ToolOutputTrust::Untrusted`]. It is always `false` for trusted output
    /// (even from a tool that describes tools), for bindings that do not
    /// describe tools, for any future non-exhaustive [`ToolOutputTrust`]
    /// variant, and for every call processed by [`prepare_model_dispatch`].
    ///
    /// Check this after [`prepare_dispatch`] when propagating taint for
    /// untrusted tool listings.
    #[must_use]
    pub fn listing(&self) -> bool {
        self.listing
    }

    /// Consumes this dispatch and returns its final text content without
    /// copying.
    ///
    /// Use this when you need the text directly, such as when building a
    /// model-facing reply after [`prepare_model_dispatch`]. If you called
    /// [`prepare_dispatch`] for a [`ToolOutputKind::Structured`] binding and
    /// want the parsed JSON value, call [`Self::into_outcome`] instead; this
    /// method drops any parsed JSON.
    #[must_use]
    pub fn into_content(self) -> String {
        self.content
    }

    /// Consumes this dispatch and classifies it as [`ToolCallOutcome::Structured`]
    /// or [`ToolCallOutcome::Plain`].
    ///
    /// Returns [`ToolCallOutcome::Structured`] only when [`prepare_dispatch`]
    /// parsed JSON for a [`ToolOutputKind::Structured`] binding; otherwise
    /// returns [`ToolCallOutcome::Plain`] holding the final text (this method
    /// never produces [`ToolCallOutcome::Model`] or [`ToolCallOutcome::Adhoc`]).
    ///
    /// Use this after [`prepare_dispatch`] when resuming a script's
    /// `tools.call` answer so plain text resumes as a Lua string and structured
    /// JSON resumes as its decoded value. Call [`Self::into_content`] instead
    /// when you only need the raw text.
    #[must_use]
    pub fn into_outcome(self) -> ToolCallOutcome {
        match self.structured {
            Some(json) => ToolCallOutcome::Structured(json),
            None => ToolCallOutcome::Plain(self.content),
        }
    }
}

/// Applies the script-initiated dispatch rules to one finished bound tool call,
/// emits its lifecycle and `ToolResult` events, and returns the resolved
/// [`ToolDispatch`].
///
/// Choose this function for script-initiated `tools.call` answers. Choose
/// [`prepare_model_dispatch`] for model-issued calls, which report under the
/// model's `call_id`, skip structured JSON parsing and listing tracking, and
/// convert tool-kind failures into untrusted result text so the model round
/// continues.
///
/// # What Happens Automatically
///
/// - On `Err(error)` from `call_result`, emits `TOOL_CALL_FAILED` and returns
///   the normalized error without emitting `ToolResult`. `Canceled` and
///   `Internal` pass through untouched (no `"tool call failure: "` prefix).
///   Every other error becomes `ToolOther` if its code is not already a tool
///   code, and its `message` is replaced with `"tool call failure: "` plus
///   `error.message` (or `error.prose` when `error.message` is empty),
///   preserving `prose`, `at`, and `facts`.
/// - On `Ok(output)`:
///   - [`ToolOutputTrust::Trusted`] keeps the text buffer as-is, retains
///     `Trusted`, and sets `listing` to `false`.
///   - [`ToolOutputTrust::Untrusted`] for a binding with
///     [`ToolBinding::describes_tools`] equal to `true` keeps the text
///     verbatim (skipping [`GuardNonce::wrap_owned`]), retains `Untrusted`, and
///     sets `listing` to `true`.
///   - Any other trust case (including future non-exhaustive
///     [`ToolOutputTrust`] variants) passes the text through
///     [`GuardNonce::wrap_owned`] (currently a no-op while guard wrapping is
///     disabled), marks it `Untrusted`, and sets `listing` to `false`.
/// - If [`ToolBinding::output_kind`] is [`ToolOutputKind::Structured`], parses
///   the final text as JSON before emitting `TOOL_CALL_SUCCEEDED` so invalid
///   JSON reports `TOOL_CALL_FAILED` instead of succeeding first.
/// - Emits `TOOL_CALL_SUCCEEDED`, then emits `ToolResult` with `script.turn`,
///   an empty `tool_call_id`, `binding.alias()`, `binding.id()`, `vendor`,
///   the final content, and `trust`.
///
/// # Caller Duties
///
/// Execute the tool call outside this module and pass its answer as
/// `call_result`, along with the run's [`GuardNonce`], active [`Emitter`],
/// `section` name, optional `vendor` (for example `Some("runvil")` for
/// discovery tools or the Pack's roster vendor when known), and `script`.
/// After `Ok(dispatch)`, check [`ToolDispatch::listing`] if you track untrusted
/// tool-listing exposure, then consume the value with
/// [`ToolDispatch::into_outcome`] (or [`ToolDispatch::into_content`] if you do
/// not need parsed JSON). Event emission is silently ignored once the
/// emitter's sink is exhausted.
///
/// # Errors
///
/// Returns `Err` when `call_result` is `Err` (`Canceled` and `Internal` pass
/// through untouched with no `"tool call failure: "` prefix; every other error
/// becomes `ToolOther` if non-tool and has `message` replaced with
/// `"tool call failure: "` plus `error.message`, or `error.prose` when
/// `error.message` is empty, preserving `prose`, `at`, and `facts`) or when a
/// [`ToolOutputKind::Structured`] binding returns invalid JSON (`ToolOther`,
/// naming the binding alias and parse error). On either failure, `TOOL_CALL_FAILED` has already been
/// emitted once, and neither `TOOL_CALL_SUCCEEDED` nor `ToolResult` is
/// emitted. This function holds no mutable state outside `emitter`, so
/// calling it again with the same inputs emits duplicate events.
pub fn prepare_dispatch(
    binding: &ToolBinding,
    vendor: Option<&str>,
    call_result: std::result::Result<ToolOutput, runvil_types::Error>,
    nonce: &GuardNonce,
    emitter: &Emitter,
    section: &str,
    script: ScriptReport,
) -> Result<ToolDispatch> {
    dispatch_body(
        binding,
        vendor,
        call_result,
        nonce,
        emitter,
        section,
        Some(script),
    )
}

/// The body of [`prepare_dispatch`], with `script` optional. A model-issued
/// call passes `None`, and [`prepare_model_dispatch`] reports the returned
/// [`ToolDispatch`] under the model's call id.
///
/// # Errors
/// Returns the tool's failure when `call_result` is one, as
/// [`prepare_dispatch`] does.
pub(crate) fn dispatch_body(
    binding: &ToolBinding,
    vendor: Option<&str>,
    call_result: std::result::Result<ToolOutput, runvil_types::Error>,
    nonce: &GuardNonce,
    emitter: &Emitter,
    section: &str,
    script: Option<ScriptReport>,
) -> Result<ToolDispatch> {
    let output = match call_result {
        Ok(output) => output,
        Err(error) => {
            emitter.report(section, event_lifecycle::TOOL_CALL_FAILED);
            return Err(tool(error));
        }
    };
    // Trust still travels with the result while wrapping is disabled.
    // The listing flag propagates through the innermost adhoc call.
    let (content, trust, listing) = match output.trust() {
        ToolOutputTrust::Trusted => (output.into_text(), ToolOutputTrust::Trusted, false),
        ToolOutputTrust::Untrusted if script.is_some() && binding.describes_tools() => {
            (output.into_text(), ToolOutputTrust::Untrusted, true)
        }
        // `ToolOutputTrust` is non-exhaustive. Treat future variants as untrusted.
        _ => (
            nonce.wrap_owned(output.into_text()),
            ToolOutputTrust::Untrusted,
            false,
        ),
    };
    // For script calls to structured tools, validate and parse the output as
    // JSON before emitting `TOOL_CALL_SUCCEEDED` so invalid
    // output reports `TOOL_CALL_FAILED` instead of succeeding first.
    let structured = if script.is_some() && binding.output_kind() == ToolOutputKind::Structured {
        match ToolCallOutcome::parse_structured(binding.alias(), &content) {
            Ok(json) => Some(json),
            Err(error) => {
                emitter.report(section, event_lifecycle::TOOL_CALL_FAILED);
                return Err(error);
            }
        }
    } else {
        None
    };
    emitter.report(section, event_lifecycle::TOOL_CALL_SUCCEEDED);
    if let Some(report) = script {
        emitter.tool_result(
            section,
            report.turn,
            "",
            binding.alias(),
            binding.id(),
            vendor,
            &content,
            trust,
        );
    }
    Ok(ToolDispatch {
        content,
        structured,
        trust,
        listing,
    })
}

/// Applies the model-issued dispatch rules to one finished bound tool call,
/// emits its lifecycle and `ToolResult` events under the model's call id, and
/// returns a [`ToolDispatch`] whose text the model round reads.
///
/// Choose this function for calls requested by a model (single or batched),
/// where the result feeds back into the conversation under `report.call_id`.
/// Choose [`prepare_dispatch`] for script-initiated calls that return errors
/// directly to Lua, parse [`ToolOutputKind::Structured`] JSON, and track
/// [`ToolDispatch::listing`].
///
/// # What Happens Automatically
///
/// - On `Ok(output)`, [`ToolOutputTrust::Trusted`] keeps the text as-is with
///   `Trusted`; every other trust variant (including
///   [`ToolOutputTrust::Untrusted`] on a tool with
///   [`ToolBinding::describes_tools`] equal to `true`) passes the text through
///   [`GuardNonce::wrap_owned`] (currently a no-op while guard wrapping is
///   disabled) and marks it `Untrusted`. Structured JSON parsing is skipped,
///   `listing` is always `false`, and `TOOL_CALL_SUCCEEDED` is emitted.
/// - On `Err(error)`, `TOOL_CALL_FAILED` is emitted and the error is
///   normalized so non-tool codes other than `Canceled` and `Internal` become
///   `ToolOther`.
/// - When the normalized error classifies as [`ErrorKind::Tool`] (every tool
///   error, including any non-tool code remapped to `ToolOther`), it is
///   converted into `Ok(ToolDispatch)` holding [`GuardNonce::wrap`] over the
///   error's prose (currently unchanged while guard wrapping is disabled),
///   marked [`ToolOutputTrust::Untrusted`] with `listing` set to `false` and
///   no parsed JSON, so the model reads the failure and the round continues.
/// - Unless an error outside [`ErrorKind::Tool`] stops the call, emits
///   `ToolResult` with `report.turn`, `&report.call_id`, `binding.alias()`,
///   `binding.id()`, `vendor`, the final content (output or failure prose),
///   and `trust`.
///
/// # Caller Duties
///
/// Execute the tool call outside this module and pass its answer as
/// `call_result`, along with the run's [`GuardNonce`], active [`Emitter`],
/// `section` name, optional `vendor`, and the model's [`ModelCall`] `report`.
/// Record `call_result.is_err()` before calling this function if you need to
/// distinguish a tool failure from a successful untrusted output, because both
/// return `Ok(ToolDispatch)`. Consume the returned value with
/// [`ToolDispatch::into_content`] when constructing the model-facing reply.
/// Event emission is silently ignored once the emitter's sink is exhausted.
///
/// # Errors
///
/// Returns `Err` only for errors whose [`error_kind`] is not
/// [`ErrorKind::Tool`], namely `Canceled` and `Internal` (passed through with
/// their original code and fields). Every other `call_result` error becomes
/// `Ok(ToolDispatch)` with untrusted failure prose. On an `Err` return,
/// `TOOL_CALL_FAILED` has already been emitted once and `ToolResult` is not
/// emitted. This function holds no mutable state outside `emitter`, so calling
/// it again with the same inputs emits duplicate events.
pub fn prepare_model_dispatch(
    binding: &ToolBinding,
    vendor: Option<&str>,
    call_result: std::result::Result<ToolOutput, runvil_types::Error>,
    nonce: &GuardNonce,
    emitter: &Emitter,
    section: &str,
    report: &ModelCall,
) -> Result<ToolDispatch> {
    let outcome = match dispatch_body(binding, vendor, call_result, nonce, emitter, section, None) {
        Ok(outcome) => outcome,
        Err(failure) if error_kind(&failure) == ErrorKind::Tool => ToolDispatch {
            content: nonce.wrap(&failure.prose),
            structured: None,
            trust: ToolOutputTrust::Untrusted,
            listing: false,
        },
        Err(error) => return Err(error),
    };
    emitter.tool_result(
        section,
        report.turn,
        &report.call_id,
        binding.alias(),
        binding.id(),
        vendor,
        &outcome.content,
        outcome.trust,
    );
    Ok(outcome)
}

#[cfg(test)]
#[path = "dispatch-tests.rs"]
mod tests;
