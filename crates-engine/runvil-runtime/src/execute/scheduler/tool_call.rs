//! The `tool_call` arm: one dispatched tool call yielded by a section VM,
//! script-initiated (`tools.call`) or model-issued (the loop shim, with the
//! model's `call_id`), plus the `adhoc_tool_done` arm that closes an adhoc
//! tool call.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use regex::{Regex, RegexBuilder};
use runvil_engine_types::event_lifecycle;
use runvil_lua::{
    AdhocToolOutcome, Answer, DiscoveryTool, ModelCall, OfferMode, RenderedTools, ScriptReport,
    ToolBinding, ToolCallCounts, ToolCallOutcome, ToolCallRecord, ToolSet, prepare_dispatch,
    prepare_model_dispatch,
};
use runvil_prompt::Section;
use runvil_types::{
    Error, ErrorCode, ToolCallOrigin, ToolCaller, ToolId, ToolOutput, ToolOutputTrust,
};
use serde::Serialize;
use serde_json::{Map, Value};

use super::chain::{Chain, Parked};
use super::{CallSite, ChainIndex, Continuation, Scheduler, ToolCallContinuation, prompt_origin};
use crate::execute::run::Effect;
use crate::execute::scope::PATTERN_LIMIT;
use crate::execute::section_context::AdhocCall;
use crate::schema::{REGEX_SIZE_LIMIT, json_kind, validate_arguments};
use crate::{Result, error};

/// The error for a name that resolves to no tool in the run: the name and
/// the id of every catalog tool, in id order.
fn make_unbound_tool_call_error(tool_set: &ToolSet, name: &str) -> Error {
    let mut owned: Vec<String> = tool_set
        .catalog()
        .tools()
        .iter()
        .map(|(id, _)| id.to_string())
        .collect();
    owned.sort_unstable();
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    error::make_unbound_tool_error(name, &refs)
}

/// Where one tool call is answered, with the binding it resolved to, so a
/// lone call and a batched one route alike.
#[derive(Debug)]
pub(super) enum ToolRoute {
    /// An adhoc tool of the chain's section VM, answered with its
    /// handler.
    Adhoc(ToolBinding),
    /// Any other tool, issued as an effect under its binding.
    Catalog(ToolBinding),
    /// A discovery tool, or a Dynamic Set tool the model named directly,
    /// answered by the discovery route.
    Discovery(ToolBinding),
}

impl ToolRoute {
    fn into_binding(self) -> ToolBinding {
        match self {
            ToolRoute::Adhoc(binding)
            | ToolRoute::Catalog(binding)
            | ToolRoute::Discovery(binding) => binding,
        }
    }
}

/// The longest description a search result keeps whole, in characters.
const DESCRIPTION_LIMIT: usize = 200;

/// What one discovery call comes to.
#[derive(Debug)]
enum Discovered {
    /// A listing, answered as untrusted text.
    Listing(String),
    /// A refusal, answered as trusted text.
    Refused(String),
    /// A `CallDynamicTool` call that reaches the Dynamic Set tool it names,
    /// with the inner arguments.
    Reached(ToolBinding, Value),
}

/// One Dynamic Set tool as a `GetDynamicTools` answer shows it.
#[derive(Debug, Serialize)]
struct Listed<'a> {
    tool: &'a str,
    description: Cow<'a, str>,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    input_schema: Option<&'a Value>,
}

impl Chain {
    /// Resolves the call at `site` naming `name` to its binding and route.
    pub(super) fn tool_route(&self, name: &str, site: &CallSite) -> Result<ToolRoute> {
        let vm = self.frame()?.vm();
        let tool_set = self.ctx.tool_set();
        if site.call_id().is_some() {
            let (binding, set) = vm
                .rendered_target(name)
                .ok_or_else(|| make_unbound_tool_call_error(tool_set, name))?;
            if set == OfferMode::Dynamic || DiscoveryTool::of(binding.id()).is_some() {
                return Ok(ToolRoute::Discovery(binding));
            }
            let adhoc = vm.adhoc_tools().by_id(binding.id())?;
            return Ok(adhoc.map_or(ToolRoute::Catalog(binding), ToolRoute::Adhoc));
        }
        let tool = ToolId::parse(name).ok();
        if let Some(tool) = &tool
            && let Some(binding) = vm.adhoc_tools().by_id(tool)?
        {
            return Ok(ToolRoute::Adhoc(binding));
        }
        let Some((tool, info)) = tool.and_then(|tool| {
            let info = tool_set.catalog().get(&tool)?;
            Some((tool, info))
        }) else {
            return Err(make_unbound_tool_call_error(tool_set, name));
        };
        let id_text = tool.to_string();
        if info.model_only_call {
            return Err(error::make_model_only_tool_error(name, &id_text));
        }
        Ok(ToolRoute::Catalog(ToolBinding::new(
            id_text,
            tool,
            Arc::clone(info),
        )))
    }

    /// Returns the `stop = true` binding `call` targets when `call` is a
    /// model-issued call to a `stop = true` adhoc tool (directly or via
    /// `CallDynamicTool`). Unbound names resolve to `Ok(None)` so batch
    /// ordering validation still runs across the rest of the turn.
    fn stop_target(&self, call: &ToolCallRecord) -> Result<Option<ToolBinding>> {
        let vm = self.frame()?.vm();
        let Some((binding, set)) = vm.rendered_target(&call.name) else {
            return Ok(None);
        };
        if set == OfferMode::Static && DiscoveryTool::of(binding.id()).is_none() {
            let adhoc = vm.adhoc_tools().by_id(binding.id())?;
            return Ok(adhoc.filter(ToolBinding::stop));
        }
        if DiscoveryTool::of(binding.id()) == Some(DiscoveryTool::Call) {
            let Some(name) = call.arguments.get("toolName").and_then(Value::as_str) else {
                return Ok(None);
            };
            let Some(frozen) = vm.messages().rendered_tools() else {
                return Ok(None);
            };
            if let Some((target, OfferMode::Dynamic)) = frozen.binding(name)
                && target.stop()
            {
                return Ok(Some(target.clone()));
            }
        }
        Ok(None)
    }

    /// The turn every report of a call at `site` carries.
    pub(super) fn call_turn(&self, site: &CallSite) -> u32 {
        site.turn()
            .unwrap_or_else(|| self.ctx.turns().load(Ordering::Relaxed))
    }

    /// The chain's section's tool-call counts, which the section's first
    /// call installs.
    pub(super) fn section_call_counts(&mut self) -> Result<&ToolCallCounts> {
        let frame = self.frame()?;
        if frame.frozen_counts().is_some() {
            return self.frame_mut()?.tool_call_counts([], true);
        }
        let vm = frame.vm();
        if let Some(frozen) = vm.messages().rendered_tools() {
            // Finish all fallible lookups before installing or updating counts.
            let mut ids = Vec::with_capacity(frozen.static_set.len() + frozen.dynamic_set.len());
            for binding in frozen.static_set.iter().chain(&frozen.dynamic_set) {
                let id = binding.id();
                if DiscoveryTool::of(id).is_some()
                    || self.ctx.tool_set().catalog().get(id).is_some()
                    || vm.adhoc_tools().contains_id(id)?
                {
                    ids.push(id);
                }
            }
            self.frame_mut()?.tool_call_counts(ids, true)
        } else {
            let static_tools = vm.current_static_set()?;
            let dynamic_tools = vm.current_dynamic_set(&static_tools)?;
            let ids = static_tools
                .iter()
                .chain(&dynamic_tools)
                .map(runvil_lua::OfferedTool::id);
            self.frame_mut()?.tool_call_counts(ids, false)
        }
    }
}

/// Local tools produce one text part. Trust has already been applied
/// before this point and is independent of a tool reporting an error.
fn model_result(call_id: String, text: String, is_error: bool) -> runvil_types::ToolReply {
    runvil_types::ToolReply {
        call_id,
        content: vec![runvil_types::ToolReplyPart::Text { text }],
        is_error,
    }
}

impl Scheduler {
    /// Dispatches a `tool_call` request.
    pub(super) fn dispatch_tool_call(
        &mut self,
        id: ChainIndex,
        alias: &str,
        args: serde_json::Value,
        model: Option<ModelCall>,
    ) -> Result<()> {
        let site = model.map_or(CallSite::Script, |ModelCall { call_id, turn }| {
            CallSite::Model { call_id, turn }
        });
        match self.prepare_tool_call(id, alias, args, site) {
            Ok(None) => Ok(()),
            Ok(Some(answer)) => self.answer_inline(id, Ok(answer)),
            Err(error) => self.answer_inline(id, Err(error)),
        }
    }

    /// Dispatches a `tool_calls` request, the unanswered calls of one
    /// model round.
    pub(super) fn dispatch_tool_calls(
        &mut self,
        id: ChainIndex,
        calls: Vec<ToolCallRecord>,
        turn: u32,
    ) -> Result<()> {
        if let Some(rejected) = self.check_stop_batch(id, &calls, turn) {
            return self.answer_inline(id, rejected.map(Answer::ToolCallsResult));
        }
        let mut batch = Vec::with_capacity(calls.len());
        let mut pending = 0;
        for (slot, call) in calls.into_iter().enumerate() {
            let site = CallSite::Batch {
                call_id: call.id,
                turn,
                slot,
            };
            let issued = match self.chains[id].tool_route(&call.name, &site) {
                Ok(ToolRoute::Adhoc(_) | ToolRoute::Discovery(_)) => break,
                Ok(ToolRoute::Catalog(binding)) if binding.changes_files() => break,
                Ok(ToolRoute::Catalog(binding)) => {
                    self.prepare_catalog_call(id, binding, call.arguments, site)
                }
                Err(error) => Err(error),
            };
            match issued {
                Ok(()) => {
                    batch.push(None);
                    pending = batch.len();
                }
                Err(error) => {
                    batch.push(Some(Err(error)));
                    break;
                }
            }
        }
        self.chains[id].parked = Some(Parked::Batch {
            slots: batch.into_boxed_slice(),
            pending,
        });
        self.answer_full_batch(id)
    }

    /// Validates batch exclusivity and ordering for `stop = true` tools before
    /// any call in the turn executes: at most one `stop = true` call may appear
    /// in a turn, and it must be the final call. Returns `Some` when the turn
    /// violates that rule, rejecting the whole batch with per-call error texts
    /// (or aborting on the 4th consecutive invalid turn).
    fn check_stop_batch(
        &mut self,
        id: ChainIndex,
        calls: &[ToolCallRecord],
        turn: u32,
    ) -> Option<Result<Vec<runvil_types::ToolReply>>> {
        let mut stop_calls: Vec<(usize, ToolBinding)> = Vec::new();
        for (slot, call) in calls.iter().enumerate() {
            match self.chains[id].stop_target(call) {
                Ok(Some(binding)) => stop_calls.push((slot, binding)),
                Ok(None) => {}
                Err(error) => return Some(Err(error)),
            }
        }
        let valid =
            stop_calls.is_empty() || (stop_calls.len() == 1 && stop_calls[0].0 + 1 == calls.len());
        if valid {
            return None;
        }
        let detail = if stop_calls.len() >= 2 {
            let names: Vec<&str> = stop_calls
                .iter()
                .map(|(_, binding)| binding.alias())
                .collect();
            format!(
                "Conflicting stop tool calls in one turn ({}); \
                 call at most one stop tool as the final call of the turn.",
                names.join(", ")
            )
        } else {
            let stop_name = stop_calls[0].1.alias();
            format!(
                "Stop tool '{stop_name}' must be the final tool call of the turn; \
                 call at most one stop tool as the final call of the turn."
            )
        };
        Some((|| {
            let routed: Vec<ToolBinding> = calls
                .iter()
                .enumerate()
                .map(|(slot, call)| {
                    let site = CallSite::Batch {
                        call_id: call.id.clone(),
                        turn,
                        slot,
                    };
                    Ok(self.chains[id]
                        .tool_route(&call.name, &site)?
                        .into_binding())
                })
                .collect::<Result<Vec<_>>>()?;
            let chain = &mut self.chains[id];
            let section = chain.section_name().to_owned();
            chain
                .ctx
                .emitter()
                .report(&section, event_lifecycle::TOOL_CALL_FAILED);
            if let Some(generation) = chain.frame()?.vm().active_loop_generation() {
                for (_, stop_binding) in &stop_calls {
                    chain.frame_mut()?.record_invalid_arguments(
                        generation,
                        turn,
                        stop_binding.id(),
                        stop_binding.alias(),
                        &detail,
                    )?;
                }
            }
            let emitter = chain.ctx.emitter();
            let tool_set = chain.ctx.tool_set();
            for (call, binding) in calls.iter().zip(&routed) {
                emitter.tool_result(
                    &section,
                    turn,
                    &call.id,
                    binding.alias(),
                    binding.id(),
                    tool_set.vendor_for(binding.id()),
                    &detail,
                    ToolOutputTrust::Trusted,
                );
            }
            Ok(calls
                .iter()
                .map(|call| model_result(call.id.clone(), detail.clone(), true))
                .collect())
        })())
    }

    /// Dispatches an `adhoc_tool_done` request: closes the chain's
    /// innermost open adhoc tool call and answers it.
    pub(in crate::execute::scheduler) fn dispatch_adhoc_tool_done(
        &mut self,
        id: ChainIndex,
        outcome: AdhocToolOutcome,
    ) -> Result<()> {
        let call = self.chains[id]
            .frame_mut()?
            .pop_adhoc_call()
            .ok_or_else(|| {
                error::make_internal_error(
                    "an adhoc tool's completion closes the call that opened it",
                )
            })?;
        let answer = {
            let chain = &self.chains[id];
            let emitter = chain.ctx.emitter();
            let section = chain.section_name();
            match outcome {
                AdhocToolOutcome::Returned(text) => {
                    emitter.report(section, event_lifecycle::TOOL_CALL_SUCCEEDED);
                    let (text, trust) = if call.listing {
                        (chain.ctx.nonce().wrap(&text), ToolOutputTrust::Untrusted)
                    } else {
                        (text, ToolOutputTrust::Trusted)
                    };
                    emitter.tool_result(
                        section,
                        call.report.turn,
                        call.call_id.as_deref().unwrap_or(""),
                        &call.alias,
                        &call.tool,
                        None,
                        &text,
                        trust,
                    );
                    Ok(ToolCallOutcome::Plain(text))
                }
                AdhocToolOutcome::BadReturn(failure) => {
                    emitter.report(section, event_lifecycle::TOOL_CALL_FAILED);
                    Err(failure)
                }
                AdhocToolOutcome::Raised => {
                    emitter.report(section, event_lifecycle::TOOL_CALL_FAILED);
                    Ok(ToolCallOutcome::Plain(String::new()))
                }
            }
        };
        self.answer_inline(id, answer.map(Answer::ToolCallResult))
    }

    /// Applies a bound tool call's own answer through the shared dispatch
    /// body.
    pub(super) fn accept_tool_call(
        &mut self,
        id: ChainIndex,
        call: ToolCallContinuation,
        result: std::result::Result<ToolOutput, runvil_types::Error>,
    ) -> Result<ToolCallOutcome> {
        let chain = &mut self.chains[id];
        let section = chain.section_name().to_owned();
        let vendor = chain
            .ctx
            .tool_set()
            .vendor_for(call.binding.id())
            .map(str::to_owned);
        match call.site {
            CallSite::Model { call_id, .. } | CallSite::Batch { call_id, .. } => {
                let generation = chain.frame()?.vm().active_loop_generation();
                if let Some(generation) = generation {
                    match &result {
                        Err(failure) if failure.code == ErrorCode::ToolInvalidArguments => {
                            let latest = if failure.prose.is_empty() {
                                failure.message.as_str()
                            } else {
                                failure.prose.as_str()
                            };
                            if let Err(exhausted) = chain.frame_mut()?.record_invalid_arguments(
                                generation,
                                call.report.turn,
                                call.binding.id(),
                                call.binding.alias(),
                                latest,
                            ) {
                                chain
                                    .ctx
                                    .emitter()
                                    .report(&section, event_lifecycle::TOOL_CALL_FAILED);
                                return Err(exhausted);
                            }
                        }
                        Err(failure)
                            if matches!(
                                failure.code,
                                ErrorCode::Canceled | ErrorCode::Internal
                            ) => {}
                        _ => {
                            chain.frame_mut()?.record_valid_arguments(
                                generation,
                                call.report.turn,
                                call.binding.id(),
                            );
                        }
                    }
                }
                let emitter = chain.ctx.emitter();
                let nonce = chain.ctx.nonce();
                let report = ModelCall {
                    call_id,
                    turn: call.report.turn,
                };
                let is_error = result.is_err();
                prepare_model_dispatch(
                    &call.binding,
                    vendor.as_deref(),
                    result,
                    nonce,
                    emitter,
                    &section,
                    &report,
                )
                .map(|outcome| {
                    ToolCallOutcome::Model(model_result(
                        report.call_id,
                        outcome.into_content(),
                        is_error,
                    ))
                })
            }
            CallSite::Script => {
                let emitter = chain.ctx.emitter();
                let nonce = chain.ctx.nonce();
                match prepare_dispatch(
                    &call.binding,
                    vendor.as_deref(),
                    result,
                    nonce,
                    emitter,
                    &section,
                    call.report,
                ) {
                    Ok(outcome) => {
                        if outcome.listing() {
                            chain.frame_mut()?.mark_listing();
                        }
                        Ok(outcome.into_outcome())
                    }
                    Err(failure) => Err(failure),
                }
            }
        }
    }

    /// Fills `slot` of the batch the chain is parked on with a landed
    /// call's answer.
    pub(super) fn fill_batch_slot(
        &mut self,
        id: ChainIndex,
        slot: usize,
        answer: Result<Answer>,
    ) -> Result<()> {
        let landed = match answer {
            Ok(Answer::ToolCallResult(ToolCallOutcome::Model(result))) => Ok(result),
            Err(error) => Err(error),
            Ok(_) => Err(error::make_internal_error(
                "a batched call lands as a tool result or a failure",
            )),
        };
        if let Some(Parked::Batch { slots, pending }) = &mut self.chains[id].parked
            && *pending > 0
            && let Some(open @ None) = slots.get_mut(slot)
        {
            *open = Some(landed);
            *pending -= 1;
            return self.answer_full_batch(id);
        }
        Err(error::make_internal_error(
            "a batched call's answer fills an open slot of its chain's batch",
        ))
    }

    /// Answers the chain parked on a batch once no slot is open.
    fn answer_full_batch(&mut self, id: ChainIndex) -> Result<()> {
        let Some(Parked::Batch { slots, pending }) = &mut self.chains[id].parked else {
            return Ok(());
        };
        if *pending != 0 {
            return Ok(());
        }
        let answer = std::mem::take(slots)
            .into_iter()
            .flatten()
            .collect::<Result<Vec<_>>>();
        self.answer_inline(id, answer.map(Answer::ToolCallsResult))
    }

    /// The fallible half of tool-call dispatch. Returns `Ok(None)` when
    /// an effect was issued and `Ok(Some(answer))` when answered inline.
    fn prepare_tool_call(
        &mut self,
        id: ChainIndex,
        alias: &str,
        args: serde_json::Value,
        site: CallSite,
    ) -> Result<Option<Answer>> {
        match self.chains[id].tool_route(alias, &site)? {
            ToolRoute::Adhoc(binding) => self.prepare_adhoc_call(id, &binding, args, site),
            ToolRoute::Discovery(binding) => self.prepare_discovery_call(id, &binding, args, site),
            ToolRoute::Catalog(binding) => {
                self.prepare_catalog_call(id, binding, args, site)?;
                Ok(None)
            }
        }
    }

    /// Answers a call routed to the adhoc tool `binding` binds.
    fn prepare_adhoc_call(
        &mut self,
        id: ChainIndex,
        binding: &ToolBinding,
        args: serde_json::Value,
        site: CallSite,
    ) -> Result<Option<Answer>> {
        let chain = &mut self.chains[id];
        let turn = chain.call_turn(&site);
        let counted = binding.id().to_string();
        chain.section_call_counts()?.increment(&counted)?;
        if let Err(errors) = validate_arguments(binding.schema(), &args) {
            let section = chain.section_name().to_owned();
            let detail = format!(
                "Invalid arguments for '{}': {errors}. Fix the arguments and call the tool again.",
                binding.alias()
            );
            match site {
                CallSite::Script => {
                    chain
                        .ctx
                        .emitter()
                        .report(&section, event_lifecycle::TOOL_CALL_FAILED);
                    return Err(error::make_adhoc_invalid_arguments_error(
                        binding.alias(),
                        detail,
                    ));
                }
                CallSite::Model { call_id, .. } | CallSite::Batch { call_id, .. } => {
                    chain
                        .ctx
                        .emitter()
                        .report(&section, event_lifecycle::TOOL_CALL_FAILED);
                    if let Some(generation) = chain.frame()?.vm().active_loop_generation() {
                        chain.frame_mut()?.record_invalid_arguments(
                            generation,
                            turn,
                            binding.id(),
                            binding.alias(),
                            &errors,
                        )?;
                    }
                    chain.ctx.emitter().tool_result(
                        &section,
                        turn,
                        &call_id,
                        binding.alias(),
                        binding.id(),
                        None,
                        &detail,
                        ToolOutputTrust::Trusted,
                    );
                    return Ok(Some(Answer::ToolCallResult(ToolCallOutcome::Model(
                        model_result(call_id, detail, true),
                    ))));
                }
            }
        }
        if binding.stop()
            && let CallSite::Model { call_id, .. } | CallSite::Batch { call_id, .. } = &site
            && let Some(generation) = chain.frame()?.vm().active_loop_generation()
            && chain.frame()?.turn_has_invalid_arguments(generation, turn)
        {
            let section = chain.section_name().to_owned();
            let detail = format!(
                "Skipped '{}' because an earlier tool call in this turn failed argument \
                 validation; fix the failed call and call '{}' again.",
                binding.alias(),
                binding.alias(),
            );
            chain.ctx.emitter().tool_result(
                &section,
                turn,
                call_id,
                binding.alias(),
                binding.id(),
                None,
                &detail,
                ToolOutputTrust::Trusted,
            );
            return Ok(Some(Answer::ToolCallResult(ToolCallOutcome::Model(
                model_result(call_id.clone(), detail, true),
            ))));
        }
        let report = ScriptReport { turn };
        let call_id = match site {
            CallSite::Script => None,
            CallSite::Model { call_id, .. } | CallSite::Batch { call_id, .. } => {
                if let Some(generation) = chain.frame()?.vm().active_loop_generation() {
                    chain
                        .frame_mut()?
                        .record_valid_arguments(generation, turn, binding.id());
                }
                Some(call_id)
            }
        };
        chain.frame_mut()?.push_adhoc_call(AdhocCall {
            tool: binding.id().clone(),
            alias: binding.alias().to_owned(),
            call_id,
            report,
            listing: false,
        });
        Ok(Some(Answer::ToolCallResult(ToolCallOutcome::Adhoc {
            alias: binding.alias().to_owned(),
            args,
            stop: binding.stop(),
        })))
    }

    /// Answers a model call routed to `binding`, a discovery tool or a
    /// Dynamic Set tool the model named directly.
    fn prepare_discovery_call(
        &mut self,
        id: ChainIndex,
        binding: &ToolBinding,
        args: Value,
        site: CallSite,
    ) -> Result<Option<Answer>> {
        let tool = DiscoveryTool::of(binding.id());
        let frozen = self.chains[id]
            .frame()?
            .vm()
            .messages()
            .rendered_tools()
            .ok_or_else(|| {
                error::make_internal_error("a model call's section holds its frozen sets")
            })?;
        let discovered = match tool {
            Some(DiscoveryTool::Search) => search(&frozen, &args)?,
            Some(DiscoveryTool::Call) => reach(&frozen, args),
            None => Discovered::Refused(format!(
                "{name:?} is a dynamic tool; call it through {call} with toolName {name:?}",
                name = binding.alias(),
                call = DiscoveryTool::Call.wire_name(),
            )),
        };
        let is_error = matches!(discovered, Discovered::Refused(_));
        let (text, trust, boundary) = match discovered {
            Discovered::Reached(target, args) => {
                if let Some(adhoc) = self.chains[id]
                    .frame()?
                    .vm()
                    .adhoc_tools()
                    .by_id(target.id())?
                {
                    return self.prepare_adhoc_call(id, &adhoc, args, site);
                }
                self.prepare_catalog_call(id, target, args, site)?;
                return Ok(None);
            }
            Discovered::Listing(listing) => (
                listing,
                ToolOutputTrust::Untrusted,
                event_lifecycle::TOOL_CALL_SUCCEEDED,
            ),
            Discovered::Refused(refusal) => (
                refusal,
                ToolOutputTrust::Trusted,
                event_lifecycle::TOOL_CALL_FAILED,
            ),
        };
        let chain = &mut self.chains[id];
        let counted = tool.unwrap_or(DiscoveryTool::Call).id();
        chain.section_call_counts()?.increment(counted)?;
        let turn = chain.call_turn(&site);
        let text = match trust {
            ToolOutputTrust::Trusted => text,
            _ => chain.ctx.nonce().wrap(&text),
        };
        let emitter = chain.ctx.emitter();
        let section = chain.section_name();
        emitter.report(section, boundary);
        emitter.tool_result(
            section,
            turn,
            site.call_id().unwrap_or_default(),
            binding.alias(),
            binding.id(),
            chain.ctx.tool_set().vendor_for(binding.id()),
            &text,
            trust,
        );
        let outcome = match site.call_id() {
            Some(id) => ToolCallOutcome::Model(model_result(id.to_owned(), text, is_error)),
            None => ToolCallOutcome::Plain(text),
        };
        Ok(Some(Answer::ToolCallResult(outcome)))
    }

    /// Issues a call under the `binding` its route resolved.
    fn prepare_catalog_call(
        &mut self,
        id: ChainIndex,
        binding: ToolBinding,
        args: serde_json::Value,
        site: CallSite,
    ) -> Result<()> {
        let counted = binding.id().to_string();
        let (report, origin, model, spawner_access, origin_tag) = {
            let chain = &mut self.chains[id];
            let report = ScriptReport {
                turn: chain.call_turn(&site),
            };
            chain.section_call_counts()?.increment(&counted)?;
            let frame = chain.frame()?;
            let (caller, model) = match &site {
                CallSite::Script => (ToolCaller::Script, None),
                CallSite::Model { .. } | CallSite::Batch { .. } => {
                    (ToolCaller::Model, frame.vm().messages().last_model())
                }
            };
            let mut origin =
                ToolCallOrigin::new(chain.section_name(), caller).with_entry(frame.entry_id());
            if let Some(info) = &model {
                origin = origin.with_model(info.id().name())?;
            }
            let spawner_access = Arc::clone(chain.access()?);
            let prompt = chain.ctx.prompt();
            let blocks = chain
                .walk
                .current()
                .section(prompt)
                .map_or(&[][..], Section::blocks);
            let origin_tag = prompt_origin(prompt, &counted, blocks);
            (report, origin, model, spawner_access, origin_tag)
        };
        let access = self
            .run_scope()?
            .spawn(&spawner_access, origin_tag)
            .map_err(|cause| error::make_files_error(&cause))?;
        let effect = Effect::ToolCall {
            tool: binding.id().clone(),
            alias: binding.alias().to_owned(),
            args,
            origin,
            model,
            survives_stop: binding.survives_stop(),
        };
        let changes_files = binding.changes_files();
        let resume = Continuation::ToolCall(ToolCallContinuation {
            binding,
            report,
            site,
            access: Arc::new(access),
            changes_files,
        });
        self.issue(id, effect, resume)
            .ok_or_else(error::make_stamp_limit_error)?;
        Ok(())
    }
}

/// What a `GetDynamicTools` call with `args` comes to.
fn search(frozen: &RenderedTools, args: &Value) -> Result<Discovered> {
    let tool = DiscoveryTool::Search.wire_name();
    let refused = |refusal| Ok(Discovered::Refused(refusal));
    match text_arg(tool, args, "toolName") {
        Err(refusal) => return refused(refusal),
        Ok(Some(name)) => {
            return match dynamic_target(tool, frozen, name) {
                Ok(binding) => listing(&Listed {
                    tool: binding.alias(),
                    description: Cow::Borrowed(binding.description()),
                    input_schema: Some(binding.schema()),
                }),
                Err(refusal) => refused(refusal),
            };
        }
        Ok(None) => {}
    }
    let pattern = match text_arg(tool, args, "pattern") {
        Err(refusal) => return refused(refusal),
        Ok(None) => None,
        Ok(Some(pattern)) => match compiled(pattern) {
            Ok(regex) => Some(regex),
            Err(refusal) => return refused(refusal),
        },
    };
    let found: Vec<Listed<'_>> = frozen
        .dynamic_set
        .iter()
        .filter(|binding| {
            pattern
                .as_ref()
                .is_none_or(|pattern| pattern.is_match(binding.alias()))
        })
        .map(|binding| Listed {
            tool: binding.alias(),
            description: cut(binding.description()),
            input_schema: None,
        })
        .collect();
    listing(&found)
}

/// What a `CallDynamicTool` call with `args` comes to.
fn reach(frozen: &RenderedTools, mut args: Value) -> Discovered {
    let tool = DiscoveryTool::Call.wire_name();
    let target = match text_arg(tool, &args, "toolName") {
        Ok(Some(name)) => dynamic_target(tool, frozen, name).cloned(),
        Ok(None) => Err(format!(
            "{tool}: toolName is required; pass a name from {search}",
            search = DiscoveryTool::Search.wire_name(),
        )),
        Err(refusal) => Err(refusal),
    };
    let target = match target {
        Ok(target) => target,
        Err(refusal) => return Discovered::Refused(refusal),
    };
    match args.get_mut("arguments").map(Value::take) {
        None => Discovered::Reached(target, Value::Object(Map::new())),
        Some(inner @ Value::Object(_)) => Discovered::Reached(target, inner),
        Some(other) => Discovered::Refused(format!(
            "{tool}: arguments must be an object of the tool's arguments, got {}",
            json_kind(&other)
        )),
    }
}

/// Reads the string `key` of `args`, a call to `tool`: `None` when absent,
/// and the refusal when present as anything but a string.
fn text_arg<'a>(
    tool: &str,
    args: &'a Value,
    key: &str,
) -> std::result::Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(format!(
            "{tool}: {key} must be a string, got {}",
            json_kind(other)
        )),
    }
}

/// Resolves `name`, the `toolName` of a call to `tool`, in the Dynamic
/// Set, or the refusal for a Static Set name or a name neither set holds.
fn dynamic_target<'a>(
    tool: &str,
    frozen: &'a RenderedTools,
    name: &str,
) -> std::result::Result<&'a ToolBinding, String> {
    match frozen.binding(name) {
        Some((binding, OfferMode::Dynamic)) => Ok(binding),
        Some((_, OfferMode::Static)) => Err(format!(
            "{tool}: {name:?} is in your tool list, not a dynamic tool; call it directly"
        )),
        None => Err(format!(
            "{tool}: no dynamic tool is named {name:?}; call {search} with a pattern or \
             no arguments to find the names",
            search = DiscoveryTool::Search.wire_name(),
        )),
    }
}

/// Compiles a search's `pattern`, or the refusal for one past
/// [`PATTERN_LIMIT`] characters, past [`REGEX_SIZE_LIMIT`], or that is no
/// regex.
fn compiled(pattern: &str) -> std::result::Result<Regex, String> {
    let tool = DiscoveryTool::Search.wire_name();
    let length = pattern.chars().count();
    if length > PATTERN_LIMIT {
        return Err(format!(
            "{tool}: pattern is {length} characters, over the limit of \
             {PATTERN_LIMIT}; shorten it"
        ));
    }
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        // lint-allow(flattened-error): formats a concise single-line regex error string for the model
        .map_err(|error| {
            let report = error.to_string();
            let reason = report.lines().next_back().unwrap_or_default().trim();
            let reason = reason
                .strip_prefix("error: ")
                .unwrap_or(reason)
                .trim_end_matches('.');
            format!(
                "{tool}: pattern {pattern:?} is not a valid regex: {reason}; fix it, or \
                 omit it to list every tool"
            )
        })
}

/// `description` whole, or its first [`DESCRIPTION_LIMIT`] characters and
/// `... [truncated]` when it is longer.
fn cut(description: &str) -> Cow<'_, str> {
    match description.char_indices().nth(DESCRIPTION_LIMIT) {
        Some((end, _)) => Cow::Owned(format!("{}... [truncated]", &description[..end])),
        None => Cow::Borrowed(description),
    }
}

/// A listing's text: `listed` as compact JSON.
fn listing(listed: &impl Serialize) -> Result<Discovered> {
    serde_json::to_string(listed)
        .map(Discovered::Listing)
        .map_err(|_| error::make_internal_error("a discovery listing serializes"))
}
